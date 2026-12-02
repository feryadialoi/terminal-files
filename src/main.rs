mod app;
mod diacritics;
mod fs;
mod graphics;
mod hifi;
mod preview;
mod ui;

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, DisableMouseCapture, EnableMouseCapture};
use ratatui::crossterm::execute;

use app::{Action, App};
use graphics::GfxMode;

/// The release version (set by the release workflow), or the crate's for local builds.
const VERSION: &str = match option_env!("TFX_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};

const REPO: &str = "https://github.com/feryadialoi/terminal-files";
const INSTALL_SH: &str = "https://raw.githubusercontent.com/feryadialoi/terminal-files/main/install.sh";

const USAGE: &str = "\
terminal-files (short name: tfx): terminal file explorer

usage: terminal-files [options] [path]
       terminal-files update  install the latest release in place of this one
       tfx works anywhere terminal-files does

options:
  --mode auto|kitty|tui   image previews through kitty graphics, or text only (default auto)
  --hidden                show hidden files
  --choosedir FILE        on quit, write the last folder to FILE (for cd on exit)
  -h, --help              show this help
  -V, --version           show the version

environment:
  TFX_KITTY_TRANSFER=file   send images through temporary files (local terminals only)
  TFX_CELL_SIZE=WxH         cell size in pixels, when the terminal reports a wrong one
  TFX_FONT, TFX_MONO_FONT   font files for KITTY mode
  TFX_ZOOM=1.5              starting zoom in KITTY mode, 0.8 to 2.5 (keys + - 0)
";

struct Args {
    path: Option<PathBuf>,
    mode: Option<GfxMode>,
    hidden: bool,
    choosedir: Option<PathBuf>,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args { path: None, mode: None, hidden: false, choosedir: None };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("terminal-files {VERSION}");
                std::process::exit(0);
            }
            "--hidden" => args.hidden = true,
            "--mode" => {
                args.mode = match it.next().as_deref() {
                    Some("auto") => None,
                    Some("kitty") => Some(GfxMode::Kitty),
                    Some("tui") => Some(GfxMode::Tui),
                    other => return Err(format!("--mode takes auto, kitty or tui, got {}", other.unwrap_or("nothing"))),
                }
            }
            "--choosedir" => args.choosedir = Some(it.next().ok_or("--choosedir takes a file")?.into()),
            s if s.starts_with('-') => return Err(format!("unknown option {s}")),
            s => args.path = Some(s.into()),
        }
    }
    Ok(args)
}

/// `terminal-files update` (or `tfx update`): runs install.sh for the folder the real binary is in, so the download and its
/// checksum check live in one place.
fn update() -> ! {
    let dir = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .ok()
        .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from(format!("{}/.local/bin", std::env::var("HOME").unwrap_or_default())));
    // The latest release's tag, from where /releases/latest redirects.
    let latest = Command::new("curl")
        .args(["-fsSI", "-o", "/dev/null", "-w", "%{redirect_url}", &format!("{REPO}/releases/latest")])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .and_then(|url| url.rsplit('/').next().map(str::to_string))
        .filter(|tag| tag.starts_with('v'));
    let Some(latest) = latest else {
        eprintln!("terminal-files update: could not find the latest release at {REPO}/releases");
        std::process::exit(1);
    };
    if latest.trim_start_matches('v') == VERSION {
        println!("terminal-files {VERSION} is the latest release");
        std::process::exit(0);
    }
    println!("updating terminal-files {VERSION} to {} in {}", latest.trim_start_matches('v'), dir.display());
    let status = Command::new("sh")
        .args(["-c", &format!("curl -fsSL {INSTALL_SH} | sh -s -- --dir \"$1\""), "sh"])
        .arg(&dir)
        .status();
    std::process::exit(match status {
        Ok(s) => s.code().unwrap_or(1),
        Err(e) => {
            eprintln!("terminal-files update: {e}");
            1
        }
    });
}

fn main() -> io::Result<()> {
    if std::env::args().nth(1).as_deref() == Some("update") {
        update();
    }
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("terminal-files: {e}\n\n{USAGE}");
            std::process::exit(2);
        }
    };
    let start = match &args.path {
        Some(p) => std::fs::canonicalize(p).map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", p.display())))?,
        None => std::env::current_dir()?,
    };

    let mut terminal = ratatui::init();
    execute!(io::stdout(), EnableMouseCapture)?;
    let caps = graphics::probe();
    let mode = args.mode.unwrap_or(if caps.kitty { GfxMode::Kitty } else { GfxMode::Tui });
    let mut app = App::new(start, caps, mode, args.hidden);

    let result = run(&mut terminal, &mut app);

    let mut out = io::stdout();
    let _ = out.write_all(&app.release_images());
    let _ = out.flush();
    let _ = execute!(out, DisableMouseCapture);
    ratatui::restore();

    if let Some(file) = args.choosedir {
        std::fs::write(file, app.cwd.as_os_str().as_encoded_bytes())?;
    }
    result
}

fn run(terminal: &mut DefaultTerminal, app: &mut App) -> io::Result<()> {
    loop {
        // Upload images before the frame whose placeholder cells point at them.
        let out = app.take_output();
        if !out.is_empty() {
            let mut stdout = io::stdout();
            stdout.write_all(&out)?;
            stdout.flush()?;
        }
        // Ask for the selection's preview before drawing and give it a moment, so a move
        // draws one finished frame instead of a blank preview followed by the real one.
        app.sync_preview();
        if app.preview_pending()
            && let Ok(result) = app.res_rx.recv_timeout(Duration::from_millis(80))
        {
            app.on_preview(result);
            let out = app.take_output();
            if !out.is_empty() {
                let mut stdout = io::stdout();
                stdout.write_all(&out)?;
                stdout.flush()?;
            }
        }
        terminal.draw(|f| ui::draw(f, app))?;
        // The draw measured the preview area; asking for a preview may hit the cache
        // and need another frame straight away.
        let shown = app.preview.as_ref().map(|(k, _)| k.clone());
        app.sync_preview();
        if app.preview.as_ref().map(|(k, _)| k) != shown.as_ref() {
            continue;
        }
        if app.quit {
            return Ok(());
        }

        // Wait for input or a finished preview.
        loop {
            let mut dirty = false;
            if event::poll(Duration::from_millis(20))? {
                app.on_event(event::read()?);
                while event::poll(Duration::ZERO)? {
                    app.on_event(event::read()?);
                }
                dirty = true;
            }
            while let Ok(result) = app.res_rx.try_recv() {
                app.on_preview(result);
                dirty = true;
            }
            if let Some(Action::Edit(path)) = app.take_action() {
                edit(terminal, app, &path)?;
                dirty = true;
            }
            if dirty {
                break;
            }
        }
    }
}

/// Runs $VISUAL or $EDITOR (default vi) on `path` with the terminal handed over.
fn edit(terminal: &mut DefaultTerminal, app: &mut App, path: &std::path::Path) -> io::Result<()> {
    let editor = std::env::var("VISUAL").or_else(|_| std::env::var("EDITOR")).unwrap_or_else(|_| "vi".into());
    let mut parts = editor.split_whitespace();
    let program = parts.next().unwrap_or("vi");

    let mut out = io::stdout();
    out.write_all(&app.release_images())?;
    out.flush()?;
    execute!(out, DisableMouseCapture)?;
    ratatui::restore();

    let status = Command::new(program).args(parts).arg(path).status();

    *terminal = ratatui::init();
    execute!(io::stdout(), EnableMouseCapture)?;
    terminal.clear()?;
    app.reload();
    if let Err(e) = status {
        app.msg = Some(app::Msg { text: format!("{program}: {e}"), error: true });
    }
    Ok(())
}
