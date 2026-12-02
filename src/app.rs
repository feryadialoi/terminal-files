//! Explorer state and input handling.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};
use ratatui::widgets::ListState;

use crate::fs::{self as xfs, Entry, SortBy};
use crate::graphics::{self, Caps, GfxMode, Transfer};
use crate::preview::{self, Content, ImageData, Key};

pub enum PromptKind {
    Filter,
    Rename(PathBuf),
    Create,
    Delete(Vec<PathBuf>),
}

pub struct Prompt {
    pub kind: PromptKind,
    pub input: String,
}

impl Prompt {
    pub fn label(&self) -> String {
        match &self.kind {
            PromptKind::Filter => "filter".into(),
            PromptKind::Rename(_) => "rename".into(),
            PromptKind::Create => "new (end with / for a folder)".into(),
            PromptKind::Delete(items) => format!("delete {} item(s) permanently? y/N", items.len()),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ClipOp {
    Copy,
    Cut,
}

pub struct Msg {
    pub text: String,
    pub error: bool,
}

/// Work main() must do outside the TUI.
pub enum Action {
    Edit(PathBuf),
}

#[derive(Default, Clone, Copy)]
pub struct Areas {
    pub parent: Rect,
    pub current: Rect,
    /// The preview card's inner area.
    pub preview: Rect,
}

/// The list layout KITTY mode drew, in pixels: rows are not cells there.
#[derive(Default, Clone, Copy, Debug)]
pub struct PixelList {
    pub top: f32,
    pub row_h: f32,
    pub rows: usize,
    pub offset: usize,
    pub cell_h: f32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ViewMode {
    /// Parent, current and preview side by side, like the macOS column view.
    Columns,
    /// One expandable tree beside the preview.
    Tree,
}

/// Where a tree row sits: its depth, whether it is its parent's last child, and which
/// ancestors still have siblings below (bit d: the ancestor at depth d is not last).
#[derive(Clone, Copy, Debug)]
pub struct TreeInfo {
    pub depth: u16,
    pub last: bool,
    pub rails: u64,
    pub expanded: bool,
}

pub const ZOOM_DEFAULT: f32 = 1.25;
const ZOOM_MIN: f32 = 0.8;
const ZOOM_MAX: f32 = 2.5;
const TREE_DEPTH: u16 = 40;

const PREVIEW_CACHE: usize = 64;
const KITTY_IMAGES: usize = 16;

pub struct App {
    pub cwd: PathBuf,
    all: Vec<Entry>,
    /// Indices into `all` that pass the filter.
    view: Vec<usize>,
    /// Tree view: one entry per row of `all`; empty in the columns view.
    tree: Vec<TreeInfo>,
    expanded: HashSet<PathBuf>,
    pub view_mode: ViewMode,
    /// KITTY mode text and row size, 1.0 = the terminal's own text size.
    pub zoom: f32,
    /// Height in cells of the path bar and the status bar.
    pub bar: u16,
    /// The pixel layout of the current and parent lists in KITTY mode.
    pub hifi_list: Option<PixelList>,
    pub hifi_parent: Option<PixelList>,
    pub list_state: ListState,
    pub parent: Vec<Entry>,
    pub parent_state: ListState,
    pub hidden: bool,
    pub sort: SortBy,
    pub filter: String,
    pub prompt: Option<Prompt>,
    pub marks: BTreeSet<PathBuf>,
    pub clip: Option<(Vec<PathBuf>, ClipOp)>,
    pub msg: Option<Msg>,
    remembered: HashMap<PathBuf, String>,
    pub gfx: GfxMode,
    pub caps: Caps,
    transfer: Transfer,
    pub preview: Option<(Key, Arc<Content>)>,
    pending: Option<Key>,
    cache: HashMap<Key, Arc<Content>>,
    cache_order: VecDeque<Key>,
    pub preview_scroll: u16,
    pub areas: Areas,
    kitty_ids: HashMap<Key, u32>,
    kitty_order: VecDeque<Key>,
    /// The pixel renderer for KITTY mode; None when no usable font was found.
    pub hifi: Option<crate::hifi::Renderer>,
    /// Graphics escapes to write before the next frame.
    out: Vec<u8>,
    pub help: bool,
    pub quit: bool,
    action: Option<Action>,
    last_click: Option<(Instant, usize)>,
    req_tx: Sender<Key>,
    pub res_rx: Receiver<preview::Result>,
}

impl App {
    pub fn new(start: PathBuf, caps: Caps, gfx: GfxMode, hidden: bool) -> App {
        let (req_tx, res_rx) = preview::spawn();
        let transfer = Transfer::detect();
        let (cwd, select) = if start.is_dir() {
            (start, None)
        } else {
            (start.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("/")), Some(start))
        };
        let mut app = App {
            cwd,
            all: Vec::new(),
            view: Vec::new(),
            tree: Vec::new(),
            expanded: HashSet::new(),
            view_mode: ViewMode::Columns,
            zoom: std::env::var("TFX_ZOOM").ok().and_then(|v| v.parse::<f32>().ok()).unwrap_or(ZOOM_DEFAULT).clamp(ZOOM_MIN, ZOOM_MAX),
            bar: 1,
            hifi_list: None,
            hifi_parent: None,
            list_state: ListState::default(),
            parent: Vec::new(),
            parent_state: ListState::default(),
            hidden,
            sort: SortBy::Name,
            filter: String::new(),
            prompt: None,
            marks: BTreeSet::new(),
            clip: None,
            msg: None,
            remembered: HashMap::new(),
            gfx,
            caps,
            transfer,
            preview: None,
            pending: None,
            cache: HashMap::new(),
            cache_order: VecDeque::new(),
            preview_scroll: 0,
            areas: Areas::default(),
            kitty_ids: HashMap::new(),
            kitty_order: VecDeque::new(),
            hifi: crate::hifi::Renderer::new(transfer),
            out: Vec::new(),
            help: false,
            quit: false,
            action: None,
            last_click: None,
            req_tx,
            res_rx,
        };
        app.load(select);
        app
    }

    // ---- listing -------------------------------------------------------------------

    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.view.iter().map(|&i| &self.all[i])
    }

    pub fn len(&self) -> usize {
        self.view.len()
    }

    pub fn selected(&self) -> usize {
        self.list_state.selected().unwrap_or(0)
    }

    pub fn current(&self) -> Option<&Entry> {
        self.view.get(self.selected()).map(|&i| &self.all[i])
    }

    /// Tree view details of the row at view index `i`.
    pub fn tree_info(&self, i: usize) -> Option<TreeInfo> {
        self.view.get(i).and_then(|&j| self.tree.get(j)).copied()
    }

    fn current_path(&self) -> Option<PathBuf> {
        self.current().map(|e| e.path.clone())
    }

    /// The folder the selection is in: the working directory in the columns view, the
    /// selected row's folder in the tree view.
    pub fn location(&self) -> PathBuf {
        match (self.view_mode, self.current()) {
            (ViewMode::Tree, Some(e)) => e.path.parent().map(Path::to_path_buf).unwrap_or_else(|| self.cwd.clone()),
            _ => self.cwd.clone(),
        }
    }

    /// Where new and pasted files go: the selected folder when it is open in the tree,
    /// else the folder the selection is in.
    fn target_dir(&self) -> PathBuf {
        if self.view_mode == ViewMode::Tree
            && let Some(e) = self.current()
            && e.is_dir
            && self.expanded.contains(&e.path)
        {
            return e.path.clone();
        }
        self.location()
    }

    /// Reads the working directory again, keeping the selection on `select` when given,
    /// otherwise on the entry selected now.
    fn load(&mut self, select: Option<PathBuf>) {
        let select = select.or_else(|| self.current_path());
        self.all.clear();
        self.tree.clear();
        match self.view_mode {
            ViewMode::Columns => match xfs::list(&self.cwd, self.hidden, self.sort) {
                Ok(entries) => self.all = entries,
                Err(e) => self.error(format!("{}: {e}", self.cwd.display())),
            },
            ViewMode::Tree => {
                let (mut all, mut tree) = (Vec::new(), Vec::new());
                if let Err(e) = self.build_tree(&self.cwd.clone(), 0, 0, &mut all, &mut tree) {
                    self.error(format!("{}: {e}", self.cwd.display()));
                }
                self.all = all;
                self.tree = tree;
            }
        }
        self.marks.retain(|p| p.exists());
        self.apply_filter(select);
        self.load_parent();
    }

    fn build_tree(&self, dir: &Path, depth: u16, rails: u64, all: &mut Vec<Entry>, tree: &mut Vec<TreeInfo>) -> std::io::Result<()> {
        let entries = xfs::list(dir, self.hidden, self.sort)?;
        let n = entries.len();
        for (i, e) in entries.into_iter().enumerate() {
            let last = i + 1 == n;
            let expanded = e.is_dir && depth < TREE_DEPTH && self.expanded.contains(&e.path);
            let path = e.path.clone();
            all.push(e);
            tree.push(TreeInfo { depth, last, rails, expanded });
            if expanded {
                let child_rails = if last { rails } else { rails | (1 << depth) };
                // An unreadable folder just shows no children.
                let _ = self.build_tree(&path, depth + 1, child_rails, all, tree);
            }
        }
        Ok(())
    }

    fn apply_filter(&mut self, select: Option<PathBuf>) {
        let needle = self.filter.to_lowercase();
        self.view = (0..self.all.len()).filter(|&i| needle.is_empty() || self.all[i].name.to_lowercase().contains(&needle)).collect();
        let idx = select.and_then(|p| self.entries().position(|e| e.path == p)).unwrap_or(0);
        self.list_state.select(if self.view.is_empty() { None } else { Some(idx.min(self.view.len() - 1)) });
    }

    fn load_parent(&mut self) {
        self.parent.clear();
        self.parent_state.select(None);
        if let Some(parent) = self.cwd.parent() {
            self.parent = xfs::list(parent, self.hidden, self.sort).unwrap_or_default();
            let name = self.cwd.file_name().map(|n| n.to_string_lossy().into_owned());
            self.parent_state.select(name.and_then(|n| self.parent.iter().position(|e| e.name == n)));
        }
    }

    pub fn reload(&mut self) {
        self.load(None);
    }

    fn remember(&mut self) {
        if let Some(e) = self.current() {
            let name = e.name.clone();
            self.remembered.insert(self.cwd.clone(), name);
        }
    }

    fn change_dir(&mut self, dir: PathBuf, select: Option<PathBuf>) {
        if let Err(e) = std::fs::read_dir(&dir) {
            self.error(format!("{}: {e}", dir.display()));
            return;
        }
        self.remember();
        self.cwd = dir;
        self.filter.clear();
        let select = select.or_else(|| self.remembered.get(&self.cwd).map(|n| self.cwd.join(n)));
        self.load(select);
    }

    fn go_parent(&mut self) {
        if let Some(parent) = self.cwd.parent().map(Path::to_path_buf) {
            let here = self.cwd.clone();
            self.change_dir(parent, Some(here));
        }
    }

    // ---- tree ----------------------------------------------------------------------

    fn toggle_view(&mut self) {
        self.view_mode = match self.view_mode {
            ViewMode::Columns => ViewMode::Tree,
            ViewMode::Tree => ViewMode::Columns,
        };
        let select = self.current_path();
        // Leaving the tree for a row deep inside it: the columns view opens its folder.
        if self.view_mode == ViewMode::Columns
            && let Some(dir) = select.as_ref().and_then(|p| p.parent())
            && dir != self.cwd
        {
            self.cwd = dir.to_path_buf();
        }
        self.filter.clear();
        self.hifi_list = None;
        self.load(select);
        self.info(match self.view_mode {
            ViewMode::Columns => "columns view".into(),
            ViewMode::Tree => "tree view: l opens a folder, h closes it".into(),
        });
    }

    fn set_expanded(&mut self, path: &Path, open: bool) {
        if open {
            self.expanded.insert(path.to_path_buf());
        } else {
            self.expanded.remove(path);
        }
        self.load(Some(path.to_path_buf()));
    }

    /// l and →: open a folder, or step into an open one.
    fn tree_right(&mut self) {
        let Some(e) = self.current().cloned() else { return };
        if !e.is_dir {
            return;
        }
        if self.expanded.contains(&e.path) {
            if self.tree_info(self.selected() + 1).is_some_and(|t| self.tree_info(self.selected()).is_some_and(|me| t.depth > me.depth)) {
                self.move_by(1);
            }
        } else {
            self.set_expanded(&e.path, true);
        }
    }

    /// h and ←: close an open folder, else go to the parent row, else move the root up.
    fn tree_left(&mut self) {
        let Some(e) = self.current().cloned() else { return self.go_parent() };
        if e.is_dir && self.expanded.contains(&e.path) {
            return self.set_expanded(&e.path, false);
        }
        match e.path.parent() {
            Some(parent) if parent != self.cwd => {
                let parent = parent.to_path_buf();
                self.apply_filter(Some(parent));
            }
            _ => {
                let here = self.cwd.clone();
                self.go_parent();
                // The old root stays open under the new one.
                self.expanded.insert(here.clone());
                self.load(Some(here));
            }
        }
    }

    fn open_current(&mut self) {
        let Some(e) = self.current().cloned() else { return };
        if e.is_dir && self.view_mode == ViewMode::Tree {
            let open = !self.expanded.contains(&e.path);
            self.set_expanded(&e.path, open);
        } else if e.is_dir {
            self.change_dir(e.path, None);
        } else if xfs::is_image(&e) || xfs::looks_binary(&e.path) {
            self.system_open(&e.path);
        } else {
            self.action = Some(Action::Edit(e.path));
        }
    }

    fn system_open(&mut self, path: &Path) {
        let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        let spawned = Command::new(opener).arg(path).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
        match spawned {
            Ok(_) => self.info(format!("opened {}", path.display())),
            Err(e) => self.error(format!("{opener}: {e}")),
        }
    }

    fn move_to(&mut self, idx: isize) {
        if self.view.is_empty() {
            return;
        }
        let max = self.view.len() as isize - 1;
        self.list_state.select(Some(idx.clamp(0, max) as usize));
        self.preview_scroll = 0;
    }

    fn move_by(&mut self, delta: isize) {
        self.move_to(self.selected() as isize + delta);
    }

    fn page(&self) -> isize {
        let rows = match self.hifi_list {
            Some(g) if self.gfx == GfxMode::Kitty => g.rows as isize,
            _ => self.areas.current.height.saturating_sub(2) as isize,
        };
        (rows / 2).max(1)
    }

    fn zoom_by(&mut self, delta: f32) {
        if self.gfx != GfxMode::Kitty || self.hifi.is_none() {
            return self.info("zoom works in KITTY mode (press m)".into());
        }
        self.zoom = if delta == 0.0 { ZOOM_DEFAULT } else { ((self.zoom + delta) * 20.0).round() / 20.0 }.clamp(ZOOM_MIN, ZOOM_MAX);
        self.info(format!("zoom {:.0}%", self.zoom * 100.0));
    }

    // ---- messages ------------------------------------------------------------------

    fn info(&mut self, text: String) {
        self.msg = Some(Msg { text, error: false });
    }

    fn error(&mut self, text: String) {
        self.msg = Some(Msg { text, error: true });
    }

    pub fn take_action(&mut self) -> Option<Action> {
        self.action.take()
    }

    // ---- file operations -----------------------------------------------------------

    /// The marked paths, or the selected one when nothing is marked.
    fn targets(&self) -> Vec<PathBuf> {
        if self.marks.is_empty() { self.current().map(|e| vec![e.path.clone()]).unwrap_or_default() } else { self.marks.iter().cloned().collect() }
    }

    fn yank(&mut self, op: ClipOp) {
        let items = self.targets();
        if items.is_empty() {
            return;
        }
        let verb = if op == ClipOp::Copy { "copy" } else { "move" };
        self.info(format!("{} item(s) ready to {verb}, press p to paste", items.len()));
        self.clip = Some((items, op));
        self.marks.clear();
    }

    fn paste(&mut self) {
        let Some((items, op)) = self.clip.clone() else {
            self.error("nothing yanked".into());
            return;
        };
        let mut done = 0;
        let mut last = None;
        for src in &items {
            let Some(name) = src.file_name().map(|n| n.to_string_lossy().into_owned()) else { continue };
            let dst = xfs::unique_dest(&self.target_dir(), &name);
            let res = match op {
                ClipOp::Copy => xfs::copy_recursive(src, &dst),
                ClipOp::Cut => xfs::move_path(src, &dst),
            };
            match res {
                Ok(()) => {
                    done += 1;
                    last = Some(dst);
                }
                Err(e) => {
                    self.error(format!("{}: {e}", src.display()));
                    self.load(last);
                    return;
                }
            }
        }
        if op == ClipOp::Cut {
            self.clip = None;
        }
        self.info(format!("pasted {done} item(s)"));
        self.load(last);
    }

    fn finish_prompt(&mut self, prompt: Prompt) {
        let input = prompt.input.trim().to_string();
        match prompt.kind {
            PromptKind::Filter => {}
            PromptKind::Rename(path) => {
                if input.is_empty() || input.contains('/') {
                    return self.error("invalid name".into());
                }
                let dst = path.with_file_name(&input);
                if dst.exists() {
                    return self.error(format!("{input} already exists"));
                }
                match std::fs::rename(&path, &dst) {
                    Ok(()) => {
                        self.marks.remove(&path);
                        self.load(Some(dst));
                    }
                    Err(e) => self.error(format!("rename: {e}")),
                }
            }
            PromptKind::Create => {
                if input.is_empty() {
                    return;
                }
                let dir = input.ends_with('/');
                let name = input.trim_end_matches('/').to_string();
                let base = self.target_dir();
                let path = base.join(&name);
                if path.exists() {
                    return self.error(format!("{name} already exists"));
                }
                let res = if dir {
                    std::fs::create_dir_all(&path)
                } else {
                    path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|_| std::fs::File::create_new(&path).map(|_| ()))
                };
                let first = base.join(name.split('/').next().unwrap_or(&name));
                match res {
                    Ok(()) => self.load(Some(first)),
                    Err(e) => self.error(format!("create: {e}")),
                }
            }
            PromptKind::Delete(items) => {
                if !input.eq_ignore_ascii_case("y") {
                    return self.info("delete cancelled".into());
                }
                let mut done = 0;
                for path in &items {
                    match xfs::remove(path) {
                        Ok(()) => done += 1,
                        Err(e) => {
                            self.error(format!("{}: {e}", path.display()));
                            break;
                        }
                    }
                }
                self.marks.clear();
                if self.msg.as_ref().is_none_or(|m| !m.error) {
                    self.info(format!("deleted {done} item(s)"));
                }
                let keep = self.selected();
                self.load(None);
                self.move_to(keep as isize);
            }
        }
    }

    // ---- input ---------------------------------------------------------------------

    pub fn on_event(&mut self, event: Event) {
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                if self.prompt.is_some() {
                    self.on_prompt_key(key);
                } else {
                    self.msg = None;
                    self.on_key(key);
                }
            }
            Event::Mouse(m) => self.on_mouse(m),
            Event::Resize(..) => self.on_resize(),
            _ => {}
        }
    }

    fn on_resize(&mut self) {
        if graphics::cell_size_override().is_some() {
            return;
        }
        if let Ok(ws) = ratatui::crossterm::terminal::window_size()
            && ws.width > 0
            && ws.columns > 0
            && ws.rows > 0
        {
            self.caps.cell_w = ws.width / ws.columns;
            self.caps.cell_h = ws.height / ws.rows;
        }
    }

    fn on_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if self.help {
            self.help = false;
            return;
        }
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('c') if ctrl => self.quit = true,
            KeyCode::Char('j') | KeyCode::Down => self.move_by(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_by(-1),
            KeyCode::Char('d') if ctrl => self.move_by(self.page()),
            KeyCode::Char('u') if ctrl => self.move_by(-self.page()),
            KeyCode::PageDown => self.move_by(self.page() * 2),
            KeyCode::PageUp => self.move_by(-self.page() * 2),
            KeyCode::Char('g') | KeyCode::Home => self.move_to(0),
            KeyCode::Char('G') | KeyCode::End => self.move_to(isize::MAX),
            KeyCode::Char('h') | KeyCode::Left if self.view_mode == ViewMode::Tree => self.tree_left(),
            KeyCode::Char('l') | KeyCode::Right if self.view_mode == ViewMode::Tree => self.tree_right(),
            KeyCode::Char('h') | KeyCode::Left | KeyCode::Backspace => self.go_parent(),
            KeyCode::Char('l') | KeyCode::Right => {
                if self.current().is_some_and(|e| e.is_dir) {
                    self.open_current();
                }
            }
            KeyCode::Char('t') => self.toggle_view(),
            KeyCode::Char('+') | KeyCode::Char('=') => self.zoom_by(0.1),
            KeyCode::Char('-') => self.zoom_by(-0.1),
            KeyCode::Char('0') => self.zoom_by(0.0),
            KeyCode::Enter => self.open_current(),
            KeyCode::Char('o') => {
                if let Some(p) = self.current().map(|e| e.path.clone()) {
                    self.system_open(&p);
                }
            }
            KeyCode::Char('e') => {
                if let Some(e) = self.current().filter(|e| !e.is_dir) {
                    self.action = Some(Action::Edit(e.path.clone()));
                }
            }
            KeyCode::Char('J') => self.preview_scroll = self.preview_scroll.saturating_add(3),
            KeyCode::Char('K') => self.preview_scroll = self.preview_scroll.saturating_sub(3),
            KeyCode::Char('~') => {
                if let Some(home) = std::env::var_os("HOME") {
                    self.change_dir(PathBuf::from(home), None);
                }
            }
            KeyCode::Char('.') => {
                self.hidden = !self.hidden;
                self.reload();
                self.info(format!("hidden files {}", if self.hidden { "shown" } else { "hidden" }));
            }
            KeyCode::Char('s') => {
                self.sort = self.sort.next();
                self.reload();
                self.info(format!("sorted by {}", self.sort.label()));
            }
            KeyCode::Char('/') => self.prompt = Some(Prompt { kind: PromptKind::Filter, input: self.filter.clone() }),
            KeyCode::Esc => {
                if !self.filter.is_empty() {
                    self.filter.clear();
                    self.apply_filter(self.current_path());
                } else {
                    self.marks.clear();
                }
            }
            KeyCode::Char(' ') => {
                if let Some(p) = self.current().map(|e| e.path.clone()) {
                    if !self.marks.remove(&p) {
                        self.marks.insert(p);
                    }
                    self.move_by(1);
                }
            }
            KeyCode::Char('v') => {
                let all: Vec<PathBuf> = self.entries().map(|e| e.path.clone()).collect();
                for p in all {
                    if !self.marks.remove(&p) {
                        self.marks.insert(p);
                    }
                }
            }
            KeyCode::Char('y') => self.yank(ClipOp::Copy),
            KeyCode::Char('x') => self.yank(ClipOp::Cut),
            KeyCode::Char('p') => self.paste(),
            KeyCode::Char('d') | KeyCode::Delete => {
                let items = self.targets();
                if !items.is_empty() {
                    self.prompt = Some(Prompt { kind: PromptKind::Delete(items), input: String::new() });
                }
            }
            KeyCode::Char('r') => {
                if let Some(e) = self.current() {
                    self.prompt = Some(Prompt { kind: PromptKind::Rename(e.path.clone()), input: e.name.clone() });
                }
            }
            KeyCode::Char('a') => self.prompt = Some(Prompt { kind: PromptKind::Create, input: String::new() }),
            KeyCode::Char('R') => {
                self.reload();
                self.cache.clear();
                self.cache_order.clear();
                self.info("reloaded".into());
            }
            KeyCode::Char('m') => self.toggle_gfx(),
            KeyCode::Char('?') => self.help = true,
            _ => {}
        }
    }

    fn on_prompt_key(&mut self, key: KeyEvent) {
        let Some(mut prompt) = self.prompt.take() else { return };
        let is_filter = matches!(prompt.kind, PromptKind::Filter);
        if let PromptKind::Delete(_) = prompt.kind {
            if let KeyCode::Char(c) = key.code {
                prompt.input = c.to_string();
            }
            return self.finish_prompt(prompt);
        }
        match key.code {
            KeyCode::Esc => {
                if is_filter {
                    self.filter.clear();
                    self.apply_filter(self.current_path());
                }
                return;
            }
            KeyCode::Enter => return self.finish_prompt(prompt),
            KeyCode::Backspace => {
                prompt.input.pop();
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => prompt.input.clear(),
            KeyCode::Char(c) => prompt.input.push(c),
            _ => {}
        }
        if is_filter {
            self.filter = prompt.input.clone();
            self.apply_filter(self.current_path());
        }
        self.prompt = Some(prompt);
    }

    fn on_mouse(&mut self, m: MouseEvent) {
        let pos = Position::new(m.column, m.row);
        let in_current = self.areas.current.contains(pos);
        let in_preview = self.areas.preview.contains(pos);
        match m.kind {
            MouseEventKind::ScrollDown if in_preview => self.preview_scroll = self.preview_scroll.saturating_add(3),
            MouseEventKind::ScrollUp if in_preview => self.preview_scroll = self.preview_scroll.saturating_sub(3),
            MouseEventKind::ScrollDown if in_current => self.move_by(3),
            MouseEventKind::ScrollUp if in_current => self.move_by(-3),
            MouseEventKind::Down(MouseButton::Left) if in_current => {
                let idx = match self.hifi_list {
                    Some(g) if self.gfx == GfxMode::Kitty => {
                        let y = (m.row as f32 + 0.5) * g.cell_h;
                        if y < g.top || g.row_h <= 0.0 {
                            return;
                        }
                        g.offset + ((y - g.top) / g.row_h) as usize
                    }
                    _ => {
                        let top = self.areas.current.y + 1;
                        if m.row < top {
                            return;
                        }
                        self.list_state.offset() + (m.row - top) as usize
                    }
                };
                if idx >= self.view.len() {
                    return;
                }
                let double = self.last_click.is_some_and(|(t, i)| i == idx && t.elapsed() < Duration::from_millis(400));
                self.move_to(idx as isize);
                if double {
                    self.last_click = None;
                    self.open_current();
                } else {
                    self.last_click = Some((Instant::now(), idx));
                }
            }
            MouseEventKind::Down(MouseButton::Left) if self.areas.parent.contains(pos) => {
                if self.view_mode == ViewMode::Tree { self.tree_left() } else { self.go_parent() }
            }
            _ => {}
        }
    }

    fn toggle_gfx(&mut self) {
        self.gfx = match self.gfx {
            GfxMode::Kitty => GfxMode::Tui,
            GfxMode::Tui => GfxMode::Kitty,
        };
        if self.gfx == GfxMode::Tui
            && let Some(hifi) = &mut self.hifi
        {
            let freed = hifi.release();
            self.out.extend(freed);
        }
        if self.gfx == GfxMode::Kitty && !self.caps.kitty {
            self.info("this terminal did not answer the kitty graphics query; images may not show".into());
        } else {
            self.info(format!("{} mode", self.gfx.label()));
        }
    }

    // ---- previews ------------------------------------------------------------------

    /// Requests a preview for the selected entry at the current preview size, after a draw
    /// has measured it.
    pub fn sync_preview(&mut self) {
        let area = self.areas.preview;
        let Some(e) = self.current() else {
            self.preview = None;
            return;
        };
        if area.width == 0 || area.height == 0 {
            return;
        }
        let key = Key {
            path: e.path.clone(),
            mtime: e.modified,
            size: e.size,
            cols: area.width,
            rows: area.height,
            mode: self.gfx,
            hidden: self.hidden,
            sort: self.sort,
            cell: (self.caps.cell_w, self.caps.cell_h),
        };
        if self.preview.as_ref().is_some_and(|(k, _)| *k == key) {
            return;
        }
        if let Some(content) = self.cache.get(&key).cloned() {
            self.show(key, content);
        } else if self.pending.as_ref() != Some(&key) {
            self.pending = Some(key.clone());
            let _ = self.req_tx.send(key);
        }
    }

    pub fn on_preview(&mut self, (key, content): preview::Result) {
        if self.cache.len() >= PREVIEW_CACHE
            && let Some(old) = self.cache_order.pop_front()
        {
            self.cache.remove(&old);
        }
        self.cache.insert(key.clone(), content.clone());
        self.cache_order.push_back(key.clone());
        if self.pending.as_ref() == Some(&key) {
            self.pending = None;
            self.show(key, content);
        }
    }

    fn show(&mut self, key: Key, content: Arc<Content>) {
        if self.preview.as_ref().is_none_or(|(k, _)| k.path != key.path) {
            self.preview_scroll = 0;
        }
        if let Content::Image { data: ImageData::Kitty { rgba, w, h, cols, rows }, .. } = &*content
            && !self.kitty_ids.contains_key(&key)
        {
            if self.kitty_order.len() >= KITTY_IMAGES
                && let Some(old) = self.kitty_order.pop_front()
                && let Some(id) = self.kitty_ids.remove(&old)
            {
                self.out.extend(graphics::kitty_delete(id));
            }
            let id = graphics::alloc_id();
            self.out.extend(graphics::kitty_upload(id, rgba, *w, *h, *cols, *rows, self.transfer));
            self.kitty_ids.insert(key.clone(), id);
            self.kitty_order.push_back(key.clone());
        }
        self.preview = Some((key, content));
    }

    pub fn preview_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub fn kitty_id(&self, key: &Key) -> Option<u32> {
        self.kitty_ids.get(key).copied()
    }

    /// Escapes to write before drawing the next frame.
    pub fn take_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.out)
    }

    /// Frees every uploaded image; the next preview uploads its image again. Used on exit
    /// and after an editor ran, when the terminal may have dropped them.
    pub fn release_images(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        for id in self.kitty_ids.values() {
            out.extend(graphics::kitty_delete(*id));
        }
        self.kitty_ids.clear();
        self.kitty_order.clear();
        self.preview = None;
        if let Some(hifi) = &mut self.hifi {
            out.extend(hifi.release());
        }
        out
    }

    /// Escapes to send before the next frame.
    pub fn queue(&mut self, bytes: Vec<u8>) {
        self.out.extend(bytes);
    }
}
