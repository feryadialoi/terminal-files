//! Preview generation on a background thread: directory listings, highlighted text, and
//! images scaled for either kitty graphics or half-block cells.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::SystemTime;

use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, RgbaImage};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use syntect::easy::HighlightLines;
use syntect::highlighting::{Theme, ThemeSet};
use syntect::parsing::SyntaxSet;
use syntect::util::LinesWithEndings;

use crate::fs::{self as xfs, Entry, SortBy};
use crate::graphics::{GfxMode, MAX_CELLS};

/// Everything a preview depends on. A change in any field makes a new preview.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Key {
    pub path: PathBuf,
    pub mtime: Option<SystemTime>,
    pub size: u64,
    pub cols: u16,
    pub rows: u16,
    pub mode: GfxMode,
    pub hidden: bool,
    pub sort: SortBy,
    pub cell: (u16, u16),
}

pub enum Content {
    Dir(Vec<Entry>),
    Text { lines: Vec<Line<'static>>, info: String },
    Image { data: ImageData, info: String },
    Info(Vec<Line<'static>>),
}

pub enum ImageData {
    /// Pixels padded to exactly `cols` x `rows` cells, for a kitty placement.
    Kitty { rgba: Vec<u8>, w: u32, h: u32, cols: u16, rows: u16 },
    /// `cols` x `rows` cells, each an upper and a lower pixel (None when transparent).
    Blocks { cols: u16, rows: u16, cells: Vec<(Option<Color>, Option<Color>)> },
}

pub type Result = (Key, Arc<Content>);

pub fn spawn() -> (Sender<Key>, Receiver<Result>) {
    let (req_tx, req_rx) = mpsc::channel::<Key>();
    let (res_tx, res_rx) = mpsc::channel::<Result>();
    thread::spawn(move || {
        while let Ok(mut key) = req_rx.recv() {
            // Only the newest request matters; skip the ones scrolled past.
            while let Ok(newer) = req_rx.try_recv() {
                key = newer;
            }
            let content = Arc::new(build(&key));
            if res_tx.send((key, content)).is_err() {
                break;
            }
        }
    });
    (req_tx, res_rx)
}

const TEXT_BYTES: usize = 256 * 1024;
const TEXT_LINES: usize = 1000;
const LONG_LINE: usize = 2000;

fn build(key: &Key) -> Content {
    let path = &key.path;
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) => return error(&e.to_string()),
    };
    if meta.is_dir() {
        return match xfs::list(path, key.hidden, key.sort) {
            Ok(entries) => Content::Dir(entries),
            Err(e) => error(&e.to_string()),
        };
    }
    let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    if xfs::IMAGE_EXTS.contains(&ext.as_str())
        && let Some(content) = image_preview(key)
    {
        return content;
    }
    text_preview(path, meta.len())
}

fn error(msg: &str) -> Content {
    Content::Info(vec![Line::styled(msg.to_string(), Style::new().fg(Color::Red))])
}

fn binary_info(path: &Path, size: u64) -> Content {
    let kind = path.extension().map(|e| e.to_string_lossy().to_uppercase()).unwrap_or_else(|| "binary".into());
    let dim = Style::new().fg(Color::DarkGray);
    Content::Info(vec![
        Line::from(""),
        Line::styled(format!("  {kind} file"), Style::new().add_modifier(Modifier::BOLD)),
        Line::styled(format!("  {}", xfs::human_size(size)), dim),
        Line::from(""),
        Line::styled("  no text preview, press o to open", dim),
    ])
}

fn text_preview(path: &Path, size: u64) -> Content {
    let mut buf = Vec::with_capacity(TEXT_BYTES.min(size as usize));
    if let Err(e) = fs::File::open(path).and_then(|f| f.take(TEXT_BYTES as u64).read_to_end(&mut buf)) {
        return error(&e.to_string());
    }
    if buf[..buf.len().min(8192)].contains(&0) {
        return binary_info(path, size);
    }
    let text = String::from_utf8_lossy(&buf);
    let (ss, theme) = syntax();
    let first = text.lines().next().unwrap_or("");
    let syntax = ss
        .find_syntax_for_file(path)
        .ok()
        .flatten()
        .or_else(|| ss.find_syntax_by_first_line(first))
        .unwrap_or_else(|| ss.find_syntax_plain_text());
    let mut hl = HighlightLines::new(syntax, theme);
    let total = text.lines().count();
    let width = total.to_string().len().max(3);
    let number = Style::new().fg(Color::Rgb(90, 96, 110));
    let mut lines = Vec::new();
    for (i, raw) in LinesWithEndings::from(&text).take(TEXT_LINES).enumerate() {
        let mut spans = vec![Span::styled(format!("{:>width$} ", i + 1), number)];
        if raw.len() > LONG_LINE {
            spans.push(Span::raw(clean(&raw[..floor_char(raw, LONG_LINE)])));
        } else {
            match hl.highlight_line(raw, ss) {
                Ok(ranges) => spans.extend(ranges.into_iter().map(|(st, s)| {
                    let c = st.foreground;
                    Span::styled(clean(s), Style::new().fg(Color::Rgb(c.r, c.g, c.b)))
                })),
                Err(_) => spans.push(Span::raw(clean(raw))),
            }
        }
        lines.push(Line::from(spans));
    }
    let more = if size as usize > TEXT_BYTES { "+" } else { "" };
    let info = format!("{} · {total}{more} lines", syntax.name);
    Content::Text { lines, info }
}

fn floor_char(s: &str, mut i: usize) -> usize {
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn clean(s: &str) -> String {
    s.trim_end_matches(['\n', '\r']).replace('\t', "    ").chars().filter(|c| !c.is_control()).collect()
}

fn syntax() -> &'static (SyntaxSet, Theme) {
    static CELL: OnceLock<(SyntaxSet, Theme)> = OnceLock::new();
    CELL.get_or_init(|| {
        let ss = SyntaxSet::load_defaults_newlines();
        let mut themes = ThemeSet::load_defaults();
        let theme = themes.themes.remove("base16-ocean.dark").expect("bundled theme");
        (ss, theme)
    })
}

fn image_preview(key: &Key) -> Option<Content> {
    let img = image::ImageReader::open(&key.path).ok()?.with_guessed_format().ok()?.decode().ok()?;
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 || key.cols == 0 || key.rows == 0 {
        return None;
    }
    let format = key.path.extension().map(|e| e.to_string_lossy().to_uppercase()).unwrap_or_default();
    let info = format!("{w}×{h} {format}");
    let data = match key.mode {
        GfxMode::Kitty => kitty_image(&img, key),
        GfxMode::Tui => block_image(&img, key),
    };
    Some(Content::Image { data, info })
}

/// Scales to fit the area (never up), then pads with transparency to whole cells so the
/// placement maps pixels 1:1 onto the cell grid.
fn kitty_image(img: &DynamicImage, key: &Key) -> ImageData {
    let (cw, ch) = (key.cell.0 as u32, key.cell.1 as u32);
    let cols = key.cols.min(MAX_CELLS) as u32;
    let rows = key.rows.min(MAX_CELLS) as u32;
    let (w, h) = img.dimensions();
    let scale = f64::min((cols * cw) as f64 / w as f64, (rows * ch) as f64 / h as f64).min(1.0);
    let nw = ((w as f64 * scale).round() as u32).max(1);
    let nh = ((h as f64 * scale).round() as u32).max(1);
    let scaled = if (nw, nh) == (w, h) { img.to_rgba8() } else { img.resize_exact(nw, nh, FilterType::CatmullRom).to_rgba8() };
    let used_cols = nw.div_ceil(cw).clamp(1, cols);
    let used_rows = nh.div_ceil(ch).clamp(1, rows);
    let (pw, ph) = (used_cols * cw, used_rows * ch);
    let mut canvas = RgbaImage::new(pw, ph);
    image::imageops::overlay(&mut canvas, &scaled, ((pw - nw) / 2) as i64, ((ph - nh) / 2) as i64);
    ImageData::Kitty { rgba: canvas.into_raw(), w: pw, h: ph, cols: used_cols as u16, rows: used_rows as u16 }
}

/// Two pixels per cell (upper and lower half block), sized so the result keeps the
/// image's aspect ratio on the real cell shape.
fn block_image(img: &DynamicImage, key: &Key) -> ImageData {
    let (cw, ch) = (key.cell.0 as f64, key.cell.1 as f64);
    let (w, h) = img.dimensions();
    let scale = f64::min(key.cols as f64 * cw / w as f64, key.rows as f64 * ch / h as f64);
    let tw = ((w as f64 * scale / cw).round() as u32).clamp(1, key.cols as u32);
    let th = ((h as f64 * scale / (ch / 2.0)).round() as u32).clamp(1, key.rows as u32 * 2);
    let small = img.resize_exact(tw, th, FilterType::Triangle).to_rgba8();
    let rows = th.div_ceil(2);
    let px = |x: u32, y: u32| -> Option<Color> {
        if y >= th {
            return None;
        }
        let p = small.get_pixel(x, y).0;
        (p[3] >= 128).then_some(Color::Rgb(p[0], p[1], p[2]))
    };
    let mut cells = Vec::with_capacity((tw * rows) as usize);
    for row in 0..rows {
        for x in 0..tw {
            cells.push((px(x, row * 2), px(x, row * 2 + 1)));
        }
    }
    ImageData::Blocks { cols: tw as u16, rows: rows as u16, cells }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(mode: GfxMode) -> Key {
        Key {
            path: PathBuf::new(),
            mtime: None,
            size: 0,
            cols: 40,
            rows: 20,
            mode,
            hidden: false,
            sort: SortBy::Name,
            cell: (10, 20),
        }
    }

    #[test]
    fn kitty_image_pads_to_cells() {
        let img = DynamicImage::new_rgba8(1000, 500);
        let ImageData::Kitty { w, h, cols, rows, rgba } = kitty_image(&img, &key(GfxMode::Kitty)) else { panic!() };
        // Box is 400x400 px; the image scales to 400x200 = 40x10 cells.
        assert_eq!((w, h, cols, rows), (400, 200, 40, 10));
        assert_eq!(rgba.len(), 400 * 200 * 4);
    }

    #[test]
    fn small_images_are_not_upscaled() {
        let img = DynamicImage::new_rgba8(25, 25);
        let ImageData::Kitty { w, h, cols, rows, .. } = kitty_image(&img, &key(GfxMode::Kitty)) else { panic!() };
        assert_eq!((w, h, cols, rows), (30, 40, 3, 2));
    }

    #[test]
    fn block_image_keeps_aspect() {
        let img = DynamicImage::new_rgba8(1000, 500);
        let ImageData::Blocks { cols, rows, cells } = block_image(&img, &key(GfxMode::Tui)) else { panic!() };
        assert_eq!((cols, rows), (40, 10));
        assert_eq!(cells.len(), 400);
    }
}
