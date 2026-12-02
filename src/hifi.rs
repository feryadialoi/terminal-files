//! High fidelity rendering for KITTY mode: the whole explorer drawn in pixels with real
//! fonts, vector icons and rounded cards, then shown through kitty Unicode placeholders.
//!
//! The frame is cut into tiles one cell row high and `TILE` cells wide. After each frame
//! only tiles whose pixels changed are uploaded again, so moving the selection sends a
//! few small strips instead of the whole screen. Rows stay on the cell grid, so mouse
//! hits and list scrolling work exactly as in TUI mode.

use std::collections::HashMap;
use std::path::PathBuf;

use ab_glyph::{Font, FontVec, GlyphId, PxScale, ScaleFont, VariableFont};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;
use tiny_skia::{FillRule, Paint, Path, PathBuilder, Pixmap, Stroke, Transform};

use crate::app::{App, ClipOp, PixelList, TreeInfo};
use crate::fs::{self as xfs, Entry};
use crate::graphics::{self, Transfer};
use crate::preview::{Content, ImageData};
use crate::ui;

type Rgb = (u8, u8, u8);

const BG: Rgb = (21, 22, 30);
const CARD: Rgb = (29, 31, 43);
const BORDER: Rgb = (52, 56, 78);
const TEXT: Rgb = (197, 205, 240);
const BRIGHT: Rgb = (240, 243, 255);
const MUTED: Rgb = (115, 123, 156);
const ACCENT: Rgb = (122, 162, 247);
const SEL: Rgb = (52, 76, 140);
const SEL_DIM: Rgb = (42, 46, 64);
const DIR: Rgb = (110, 155, 245);
const EXEC: Rgb = (158, 206, 106);
const LINK: Rgb = (125, 207, 255);
const IMAGE: Rgb = (187, 154, 247);
const MARK: Rgb = (224, 175, 104);
const RED: Rgb = (247, 118, 142);
const CODE: Rgb = (115, 218, 202);
const ARCHIVE: Rgb = (255, 158, 100);
const MEDIA: Rgb = (240, 120, 180);
const DOC: Rgb = (160, 170, 205);

/// Tile width in cells.
const TILE: u16 = 24;

// ---- fonts ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Face {
    Ui,
    Bold,
    Mono,
    Fallback(u8),
}

const UI_FONTS: [&str; 6] = [
    "/System/Library/Fonts/SFNS.ttf",
    "/System/Library/Fonts/Helvetica.ttc",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/TTF/DejaVuSans.ttf",
    "/usr/share/fonts/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
];
const MONO_FONTS: [&str; 5] = [
    "/System/Library/Fonts/SFNSMono.ttf",
    "/System/Library/Fonts/Menlo.ttc",
    "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
    "/usr/share/fonts/dejavu/DejaVuSansMono.ttf",
];
const FALLBACK_FONTS: [&str; 6] = [
    "/System/Library/Fonts/Hiragino Sans GB.ttc",
    "/System/Library/Fonts/STHeiti Medium.ttc",
    "/System/Library/Fonts/Apple Symbols.ttf",
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
];

fn load_font(path: &str) -> Option<FontVec> {
    let bytes = std::fs::read(path).ok()?;
    FontVec::try_from_vec_and_index(bytes, 0).ok()
}

/// The first font that loads, with its path, trying `env` before `paths`.
fn load_first(env: &str, paths: &[&str]) -> Option<(FontVec, String)> {
    let env = std::env::var(env).ok();
    env.iter().map(String::as_str).chain(paths.iter().copied()).find_map(|p| load_font(p).map(|f| (f, p.to_string())))
}

struct Bitmap {
    left: i32,
    top: i32,
    w: usize,
    h: usize,
    cov: Vec<u8>,
}

struct Glyphs {
    ui: FontVec,
    bold: FontVec,
    /// The bold face is the regular one drawn twice when the font has no weight axis.
    fake_bold: bool,
    mono: FontVec,
    fallback_paths: Vec<PathBuf>,
    fallback: Vec<Option<FontVec>>,
    cache: HashMap<(Face, u16, u32), Option<Bitmap>>,
}

impl Glyphs {
    fn load() -> Option<Glyphs> {
        let (ui, ui_path) = load_first("TFX_FONT", &UI_FONTS)?;
        let mut mono = load_first("TFX_MONO_FONT", &MONO_FONTS).map(|(f, _)| f).or_else(|| load_font(&ui_path))?;
        // SF Mono's default instance is light; code reads better at a regular weight.
        mono.set_variation(b"wght", 480.0);
        let mut bold = load_font(&ui_path)?;
        let fake_bold = !bold.set_variation(b"wght", 640.0);
        Some(Glyphs {
            ui,
            bold,
            fake_bold,
            mono,
            fallback_paths: FALLBACK_FONTS.iter().map(PathBuf::from).filter(|p| p.exists()).collect(),
            fallback: Vec::new(),
            cache: HashMap::new(),
        })
    }

    fn font(&self, face: Face) -> &FontVec {
        match face {
            Face::Ui => &self.ui,
            Face::Bold => &self.bold,
            Face::Mono => &self.mono,
            Face::Fallback(i) => self.fallback[i as usize].as_ref().unwrap_or(&self.ui),
        }
    }

    fn scale(&self, face: Face, size: f32) -> PxScale {
        let font = self.font(face);
        let upem = font.units_per_em().unwrap_or(1000.0);
        PxScale::from(size * font.height_unscaled() / upem)
    }

    /// The face that has a glyph for `c`, trying fallbacks (loaded on first need) when
    /// the base face lacks it.
    fn resolve(&mut self, base: Face, c: char) -> (Face, GlyphId) {
        let gid = self.font(base).glyph_id(c);
        if gid.0 != 0 || c.is_whitespace() {
            return (base, gid);
        }
        for i in 0..self.fallback_paths.len() {
            if self.fallback.len() <= i {
                let font = load_font(&self.fallback_paths[i].to_string_lossy());
                self.fallback.push(font);
            }
            if let Some(font) = &self.fallback[i] {
                let g = font.glyph_id(c);
                if g.0 != 0 {
                    return (Face::Fallback(i as u8), g);
                }
            }
        }
        (base, gid)
    }

    /// Ascent and descent (negative) in pixels.
    fn metrics(&self, face: Face, size: f32) -> (f32, f32) {
        let sf = self.font(face).as_scaled(self.scale(face, size));
        (sf.ascent(), sf.descent())
    }

    fn glyph(&mut self, face: Face, gid: GlyphId, size: f32) -> Option<&Bitmap> {
        let key = (face, gid.0, (size * 4.0).round() as u32);
        if !self.cache.contains_key(&key) {
            let scale = self.scale(face, size);
            let font = self.font(face);
            let glyph = gid.with_scale_and_position(scale, ab_glyph::point(0.0, 0.0));
            let bitmap = font.outline_glyph(glyph).map(|outline| {
                let b = outline.px_bounds();
                let (w, h) = (b.width() as usize, b.height() as usize);
                let mut cov = vec![0u8; w * h];
                outline.draw(|x, y, c| {
                    let i = y as usize * w + x as usize;
                    if i < cov.len() {
                        cov[i] = (c.clamp(0.0, 1.0) * 255.0) as u8;
                    }
                });
                Bitmap { left: b.min.x as i32, top: b.min.y as i32, w, h, cov }
            });
            self.cache.insert(key, bitmap);
        }
        self.cache.get(&key).and_then(Option::as_ref)
    }
}

/// A card's drawable box in pixels.
struct CardBox {
    x0: f32,
    x1: f32,
    top: f32,
    bottom: f32,
}

struct Run {
    face: Face,
    gid: GlyphId,
    x: f32,
}

// ---- renderer ------------------------------------------------------------------------

pub struct Renderer {
    glyphs: Glyphs,
    pix: Pixmap,
    prev: Vec<u8>,
    cols: u16,
    rows: u16,
    cw: u32,
    ch: u32,
    /// Image id per tile, row major; 0 before the first upload.
    tiles: Vec<u32>,
    transfer: Transfer,
    /// Scale factor for margins and radii, 1.0 at an 18 px cell height.
    s: f32,
    /// List row height in pixels.
    row_h: f32,
    ui: f32,
    small: f32,
    mono: f32,
}

fn paint(c: Rgb, a: u8) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color_rgba8(c.0, c.1, c.2, a);
    p.anti_alias = true;
    p
}

fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    (m(a.0, b.0), m(a.1, b.1), m(a.2, b.2))
}

fn rounded(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<Path> {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    let k = r * 0.4477; // 1 - 0.5523, the cubic circle approximation
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - k, y, x + w, y + k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - k, x + w - k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + k, y + h, x, y + h - k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + k, x + k, y, x + r, y);
    pb.close();
    pb.finish()
}

fn rgb(c: Option<Color>, default: Rgb) -> Rgb {
    match c {
        Some(Color::Rgb(r, g, b)) => (r, g, b),
        Some(Color::Red) => RED,
        _ => default,
    }
}

fn file_color(e: &Entry) -> Rgb {
    if e.is_dir {
        return DIR;
    }
    if e.is_link {
        return LINK;
    }
    let ext = e.extension();
    match ext.as_str() {
        _ if xfs::is_image(e) => IMAGE,
        "rs" | "go" | "js" | "ts" | "tsx" | "jsx" | "py" | "c" | "h" | "cc" | "cpp" | "hpp" | "java" | "kt" | "swift" | "rb"
        | "sh" | "zsh" | "bash" | "lua" | "zig" | "toml" | "yaml" | "yml" | "json" | "html" | "css" | "scss" | "sql"
        | "proto" | "vue" | "svelte" | "php" | "cs" | "ex" | "exs" | "hs" | "ml" | "nix" | "lock" => CODE,
        "zip" | "tar" | "gz" | "tgz" | "xz" | "bz2" | "7z" | "rar" | "dmg" | "zst" | "crate" | "jar" => ARCHIVE,
        "mp3" | "wav" | "flac" | "ogg" | "m4a" | "mp4" | "mov" | "mkv" | "webm" | "avi" => MEDIA,
        _ if e.is_exec => EXEC,
        _ => DOC,
    }
}

impl Renderer {
    pub fn new(transfer: Transfer) -> Option<Renderer> {
        Some(Renderer {
            glyphs: Glyphs::load()?,
            pix: Pixmap::new(1, 1)?,
            prev: Vec::new(),
            cols: 0,
            rows: 0,
            cw: 0,
            ch: 0,
            tiles: Vec::new(),
            transfer,
            s: 1.0,
            row_h: 16.0,
            ui: 9.0,
            small: 8.0,
            mono: 9.0,
        })
    }

    fn tiles_x(&self) -> u16 {
        self.cols.div_ceil(TILE)
    }

    /// Frees every uploaded tile; the next frame uploads everything again.
    pub fn release(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        for id in self.tiles.iter_mut() {
            if *id != 0 {
                out.extend(graphics::kitty_delete(*id));
                *id = 0;
            }
        }
        self.prev.clear();
        out
    }

    fn x(&self, col: u16) -> f32 {
        col as f32 * self.cw as f32
    }

    fn y(&self, row: u16) -> f32 {
        row as f32 * self.ch as f32
    }

    /// Draws the frame, records the pixel list layout in `app` (for mouse hits, paging
    /// and the preview image area), and returns uploads (send before the frame) and
    /// deletes (send after).
    pub fn render(&mut self, app: &mut App, area: Rect) -> (Vec<u8>, Vec<u8>) {
        let (cw, ch) = (app.caps.cell_w as u32, app.caps.cell_h as u32);
        let mut deletes = Vec::new();
        if (area.width, area.height, cw, ch) != (self.cols, self.rows, self.cw, self.ch) {
            deletes = self.release();
            let Some(pix) = Pixmap::new(area.width as u32 * cw, area.height as u32 * ch) else {
                return (Vec::new(), deletes);
            };
            self.pix = pix;
            (self.cols, self.rows, self.cw, self.ch) = (area.width, area.height, cw, ch);
            self.tiles = vec![0; self.tiles_x() as usize * self.rows as usize];
        }
        // Rows are pixels, not cells: zoom 1 makes a row one cell high with text the size
        // of the terminal's own.
        self.row_h = (ch as f32 * app.zoom).round();
        self.s = self.row_h / 18.0;
        self.ui = self.row_h * 0.7;
        self.small = self.row_h * 0.6;
        self.mono = self.row_h * 0.66;

        self.pix.fill(tiny_skia::Color::from_rgba8(BG.0, BG.1, BG.2, 255));
        let bar = app.bar as f32 * ch as f32;
        self.header(app, (0.0, bar));
        let parent = self.parent_card(app);
        let current = self.current_card(app);
        let preview = self.preview_card(app);
        self.status(app, (self.y(self.rows) - bar, bar));
        if app.help {
            self.help();
        }
        app.hifi_parent = Some(parent);
        app.hifi_list = Some(current);
        app.areas.preview = preview;
        if let Ok(path) = std::env::var("TFX_FRAME_DUMP") {
            self.dump(app, &path);
        }

        let (uploads, changed_deletes) = self.diff();
        if let Ok(log) = std::env::var("TFX_DEBUG_LOG") {
            let tiles = uploads.windows(6).filter(|w| *w == b"a=p,U=").count();
            let line = format!("frame {}x{} cells, {} tiles uploaded, {} bytes\n", self.cols, self.rows, tiles, uploads.len());
            let _ = std::fs::OpenOptions::new().create(true).append(true).open(log).and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
        }
        deletes.extend(changed_deletes);
        (uploads, deletes)
    }

    /// Placeholder cells for every tile.
    pub fn place(&self, buf: &mut Buffer) {
        let tx = self.tiles_x();
        for row in 0..self.rows {
            for col in 0..self.cols {
                let id = self.tiles[(row * tx + col / TILE) as usize];
                if id == 0 || col >= buf.area.width || row >= buf.area.height {
                    continue;
                }
                let cell = &mut buf[(col, row)];
                cell.reset();
                cell.set_symbol(&graphics::placeholder(0, col % TILE));
                cell.set_fg(graphics::id_color(id));
            }
        }
    }

    fn diff(&mut self) -> (Vec<u8>, Vec<u8>) {
        let (mut uploads, mut deletes) = (Vec::new(), Vec::new());
        let stride = (self.cols as usize) * self.cw as usize * 4;
        let data = self.pix.data();
        let have_prev = self.prev.len() == data.len();
        let tx = self.tiles_x();
        for row in 0..self.rows {
            for t in 0..tx {
                let c0 = t * TILE;
                let c1 = (c0 + TILE).min(self.cols);
                let (b0, b1) = (c0 as usize * self.cw as usize * 4, c1 as usize * self.cw as usize * 4);
                let y0 = row as usize * self.ch as usize;
                let lines = y0..y0 + self.ch as usize;
                let idx = (row * tx + t) as usize;
                let changed = !have_prev
                    || self.tiles[idx] == 0
                    || lines.clone().any(|y| data[y * stride + b0..y * stride + b1] != self.prev[y * stride + b0..y * stride + b1]);
                if !changed {
                    continue;
                }
                let mut bytes = Vec::with_capacity((b1 - b0) * self.ch as usize);
                for y in lines {
                    bytes.extend_from_slice(&data[y * stride + b0..y * stride + b1]);
                }
                let id = graphics::alloc_id();
                let w = (c1 - c0) as u32 * self.cw;
                uploads.extend(graphics::kitty_upload(id, &bytes, w, self.ch, c1 - c0, 1, self.transfer));
                let old = std::mem::replace(&mut self.tiles[idx], id);
                if old != 0 {
                    deletes.extend(graphics::kitty_delete(old));
                }
            }
        }
        self.prev.clear();
        self.prev.extend_from_slice(data);
        (uploads, deletes)
    }

    /// Saves the frame, with the preview image composited in, for checking without a
    /// screen.
    fn dump(&self, app: &App, path: &str) {
        let mut pix = self.pix.clone();
        if let Some((key, content)) = &app.preview
            && let Content::Image { data: ImageData::Kitty { rgba, w, h, cols, rows }, .. } = &**content
            && app.current().is_some_and(|e| e.path == key.path)
        {
            let r = ui::centered(app.areas.preview, *cols, *rows);
            let (ox, oy) = (r.x as usize * self.cw as usize, r.y as usize * self.ch as usize);
            let stride = pix.width() as usize * 4;
            let data = pix.data_mut();
            for y in 0..*h as usize {
                for x in 0..*w as usize {
                    let s = (y * *w as usize + x) * 4;
                    let d = (oy + y) * stride + (ox + x) * 4;
                    if d + 3 >= data.len() || ox + x >= stride / 4 {
                        continue;
                    }
                    let a = rgba[s + 3] as u32;
                    for k in 0..3 {
                        data[d + k] = ((rgba[s + k] as u32 * a + data[d + k] as u32 * (255 - a)) / 255) as u8;
                    }
                }
            }
        }
        let _ = image::save_buffer(path, pix.data(), pix.width(), pix.height(), image::ColorType::Rgba8);
    }

    // ---- primitives ------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn fill_rr(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, c: Rgb, a: u8) {
        if let Some(path) = rounded(x, y, w, h, r) {
            self.pix.fill_path(&path, &paint(c, a), FillRule::Winding, Transform::identity(), None);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn stroke_rr(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, c: Rgb, a: u8, width: f32) {
        if let Some(path) = rounded(x, y, w, h, r) {
            let stroke = Stroke { width, ..Stroke::default() };
            self.pix.stroke_path(&path, &paint(c, a), &stroke, Transform::identity(), None);
        }
    }

    fn fill_rect(&mut self, x: f32, y: f32, w: f32, h: f32, c: Rgb, a: u8) {
        if let Some(r) = tiny_skia::Rect::from_xywh(x, y, w, h) {
            self.pix.fill_rect(r, &paint(c, a), Transform::identity(), None);
        }
    }

    fn layout(&mut self, s: &str, base: Face, size: f32) -> (Vec<Run>, f32) {
        let mut runs = Vec::new();
        let mut x = 0.0;
        let mut prev: Option<(Face, GlyphId)> = None;
        for c in s.chars() {
            let c = if c.is_control() { ' ' } else { c };
            let (face, gid) = self.glyphs.resolve(base, c);
            let sf = self.glyphs.font(face).as_scaled(self.glyphs.scale(face, size));
            if let Some((pf, pg)) = prev
                && pf == face
            {
                x += sf.kern(pg, gid);
            }
            runs.push(Run { face, gid, x });
            x += sf.h_advance(gid);
            prev = Some((face, gid));
        }
        (runs, x)
    }

    fn measure(&mut self, s: &str, face: Face, size: f32) -> f32 {
        self.layout(s, face, size).1
    }

    /// The baseline that centers `face` at `size` in the band `top`..`top + h`.
    fn baseline(&self, top: f32, h: f32, face: Face, size: f32) -> f32 {
        let (asc, desc) = self.glyphs.metrics(face, size);
        (top + (h - (asc - desc)) / 2.0 + asc).round()
    }

    /// Draws `s` from `x` and returns its width. Text wider than `max_w` ends in an
    /// ellipsis, or is cut at `max_w` when `ellipsis` is false.
    #[allow(clippy::too_many_arguments)]
    fn text(&mut self, s: &str, face: Face, size: f32, c: Rgb, x: f32, baseline: f32, max_w: f32, ellipsis: bool) -> f32 {
        if max_w <= 0.0 {
            return 0.0;
        }
        let (mut runs, width) = self.layout(s, face, size);
        let mut drawn = width;
        if width > max_w {
            if ellipsis {
                let (dots, dots_w) = self.layout("…", face, size);
                let keep = runs.iter().take_while(|r| r.x + dots_w <= max_w).count();
                let at = runs.get(keep).map_or(0.0, |r| r.x);
                runs.truncate(keep);
                runs.extend(dots.into_iter().map(|d| Run { x: at + d.x, ..d }));
                drawn = at + dots_w;
            } else {
                drawn = max_w;
            }
        }
        let clip = (x, x + max_w);
        for run in runs {
            let ox = (x + run.x).round() as i32;
            let bold_twice = run.face == Face::Bold && self.glyphs.fake_bold;
            let Some(bm) = self.glyphs.glyph(run.face, run.gid, size) else { continue };
            blend(&mut self.pix, bm, ox, baseline as i32, c, clip);
            if bold_twice {
                blend(&mut self.pix, bm, ox + 1, baseline as i32, c, clip);
            }
        }
        drawn
    }

    /// Text vertically centered in the band `top`..`top + h`.
    #[allow(clippy::too_many_arguments)]
    fn band_text(&mut self, s: &str, face: Face, size: f32, c: Rgb, x: f32, band: (f32, f32), max_w: f32) -> f32 {
        let b = self.baseline(band.0, band.1, face, size);
        self.text(s, face, size, c, x, b, max_w, true)
    }

    #[allow(clippy::too_many_arguments)]
    fn band_text_right(&mut self, s: &str, face: Face, size: f32, c: Rgb, right: f32, band: (f32, f32)) -> f32 {
        let w = self.measure(s, face, size);
        self.band_text(s, face, size, c, right - w, band, w + 1.0);
        w
    }

    #[allow(clippy::too_many_arguments)]
    fn band_text_center(&mut self, s: &str, face: Face, size: f32, c: Rgb, x0: f32, x1: f32, band: (f32, f32)) {
        let w = self.measure(s, face, size).min(x1 - x0 - 20.0 * self.s);
        self.band_text(s, face, size, c, (x0 + x1 - w) / 2.0, band, w + 1.0);
    }

    // ---- icons -----------------------------------------------------------------------

    fn icon(&mut self, e: &Entry, x: f32, y: f32, size: f32) {
        let c = file_color(e);
        if e.is_dir {
            self.folder(x, y, size, c);
        } else {
            self.file(x, y, size, c);
        }
        if e.is_link {
            let r = size * 0.2;
            self.fill_rr(x + size - 2.0 * r, y + size - 2.0 * r, 2.0 * r, 2.0 * r, r, LINK, 255);
            self.fill_rr(x + size - 1.4 * r, y + size - 1.4 * r, 0.8 * r, 0.8 * r, 0.4 * r, CARD, 255);
        }
    }

    fn folder(&mut self, x: f32, y: f32, s: f32, c: Rgb) {
        let dark = mix(c, BG, 0.35);
        self.fill_rr(x + 0.04 * s, y + 0.12 * s, 0.44 * s, 0.24 * s, 0.07 * s, dark, 255);
        self.fill_rr(x + 0.04 * s, y + 0.24 * s, 0.92 * s, 0.64 * s, 0.09 * s, c, 255);
        self.fill_rr(x + 0.04 * s, y + 0.24 * s, 0.92 * s, 0.14 * s, 0.07 * s, mix(c, BRIGHT, 0.25), 255);
        self.fill_rect(x + 0.04 * s, y + 0.33 * s, 0.92 * s, 0.06 * s, c, 255);
    }

    fn file(&mut self, x: f32, y: f32, s: f32, c: Rgb) {
        let (l, r, t, b) = (x + 0.17 * s, x + 0.83 * s, y + 0.06 * s, y + 0.94 * s);
        let f = 0.24 * s;
        let rad = 0.08 * s;
        let mut pb = PathBuilder::new();
        pb.move_to(l + rad, t);
        pb.line_to(r - f, t);
        pb.line_to(r, t + f);
        pb.line_to(r, b - rad);
        pb.quad_to(r, b, r - rad, b);
        pb.line_to(l + rad, b);
        pb.quad_to(l, b, l, b - rad);
        pb.line_to(l, t + rad);
        pb.quad_to(l, t, l + rad, t);
        pb.close();
        if let Some(path) = pb.finish() {
            self.pix.fill_path(&path, &paint(mix(c, CARD, 0.15), 255), FillRule::Winding, Transform::identity(), None);
        }
        let mut fold = PathBuilder::new();
        fold.move_to(r - f, t);
        fold.line_to(r - f, t + f);
        fold.line_to(r, t + f);
        fold.close();
        if let Some(path) = fold.finish() {
            self.pix.fill_path(&path, &paint(mix(c, BRIGHT, 0.45), 255), FillRule::Winding, Transform::identity(), None);
        }
        let line = mix(c, BG, 0.45);
        for (i, w) in [0.38, 0.30, 0.38].iter().enumerate() {
            self.fill_rr(l + 0.12 * s, t + (0.42 + i as f32 * 0.13) * s, w * s, 0.055 * s, 0.03 * s, line, 200);
        }
    }

    // ---- regions ---------------------------------------------------------------------

    fn header(&mut self, app: &App, band: (f32, f32)) {
        let s = self.s;
        let width = self.x(self.cols);
        let label = app.gfx.label();
        let size = self.small;
        let lw = self.measure(label, Face::Bold, size);
        let pill_w = lw + 20.0 * s;
        let pill_h = (self.row_h * 0.86).min(band.1 - 4.0 * s);
        let pill_x = width - pill_w - 10.0 * s;
        let pill_y = band.0 + (band.1 - pill_h) / 2.0;
        self.fill_rr(pill_x, pill_y, pill_w, pill_h, pill_h / 2.0, IMAGE, 255);
        self.band_text(label, Face::Bold, size, BG, pill_x + 10.0 * s, (pill_y, pill_h), lw + 1.0);
        let zoom = format!("{:.0}%", app.zoom * 100.0);
        let zw = self.measure(&zoom, Face::Ui, size);
        let zoom_x = pill_x - zw - 14.0 * s;
        self.band_text(&zoom, Face::Ui, size, MUTED, zoom_x, band, zw + 1.0);

        // Breadcrumb: muted folders, the selected entry bright, oldest folders dropped first.
        let path = ui::display_path(&app.location());
        let mut parts: Vec<String> = if let Some(rest) = path.strip_prefix('~') {
            std::iter::once("~".to_string()).chain(rest.split('/').filter(|p| !p.is_empty()).map(String::from)).collect()
        } else {
            std::iter::once("/".to_string()).chain(path.split('/').filter(|p| !p.is_empty()).map(String::from)).collect()
        };
        let current = app.current().map(|e| e.name.clone());
        let size = self.ui;
        let sep = "  ›  ";
        let sep_w = self.measure(sep, Face::Ui, size);
        let max = zoom_x - 20.0 * s;
        let mut dropped = false;
        loop {
            let mut w: f32 = parts.iter().map(|p| self.measure(p, Face::Ui, size)).sum::<f32>() + sep_w * parts.len() as f32;
            if let Some(c) = &current {
                w += self.measure(c, Face::Bold, size);
            }
            if dropped {
                w += self.measure("…", Face::Ui, size) + sep_w;
            }
            if w <= max || parts.len() <= 1 {
                break;
            }
            parts.remove(0);
            dropped = true;
        }
        let mut x = 14.0 * s;
        if dropped {
            x += self.band_text("…", Face::Ui, size, MUTED, x, band, max);
            x += self.band_text(sep, Face::Ui, size, BORDER, x, band, max);
        }
        for p in &parts {
            x += self.band_text(p, Face::Ui, size, MUTED, x, band, max - x);
            x += self.band_text(sep, Face::Ui, size, mix(MUTED, BG, 0.4), x, band, max - x);
        }
        if let Some(c) = current {
            self.band_text(&c, Face::Bold, size, BRIGHT, x, band, max - x);
        }
    }

    /// A rounded card over the cell rect `r`: a title band, content, and a footer band.
    fn card(&mut self, r: Rect, title: &str, footer: &str, active: bool) -> CardBox {
        let s = self.s;
        let m = 3.0 * s;
        let (x, y) = (self.x(r.x) + m, self.y(r.y) + m);
        let (w, h) = (r.width as f32 * self.cw as f32 - 2.0 * m, r.height as f32 * self.ch as f32 - 2.0 * m);
        let rad = 12.0 * s;
        self.fill_rr(x, y, w, h, rad, CARD, 255);
        if active {
            self.stroke_rr(x, y, w, h, rad, ACCENT, 150, 1.3 * s);
        } else {
            self.stroke_rr(x, y, w, h, rad, BORDER, 255, 1.0 * s);
        }
        let title_h = self.row_h * 1.1;
        let footer_h = self.row_h * 0.95;
        let title_c = if active { BRIGHT } else { MUTED };
        self.band_text(title, Face::Bold, self.small, title_c, x + 14.0 * s, (y, title_h), w - 28.0 * s);
        self.fill_rect(x + 1.0, y + title_h, w - 2.0, 1.0, BORDER, 160);
        if !footer.is_empty() {
            self.band_text_right(footer, Face::Ui, self.small, MUTED, x + w - 14.0 * s, (y + h - footer_h, footer_h));
        }
        CardBox { x0: x, x1: x + w, top: y + title_h + 3.0 * s, bottom: y + h - footer_h }
    }

    /// Rows that fit in a card, and the first one shown so `sel` stays visible.
    fn window(&self, b: &CardBox, prev: usize, sel: Option<usize>, len: usize) -> (usize, usize) {
        let rows = ((b.bottom - b.top) / self.row_h).floor().max(0.0) as usize;
        let mut off = prev.min(len.saturating_sub(rows));
        if let Some(sel) = sel {
            if sel < off {
                off = sel;
            } else if rows > 0 && sel >= off + rows {
                off = sel + 1 - rows;
            }
        }
        (rows, off)
    }

    fn pixel_list(&self, b: &CardBox, rows: usize, offset: usize) -> PixelList {
        PixelList { top: b.top, row_h: self.row_h, rows, offset, cell_h: self.ch as f32 }
    }

    #[allow(clippy::too_many_arguments)]
    fn entry_row(&mut self, e: &Entry, x0: f32, x1: f32, top: f32, selected: bool, active: bool, marked: bool, show_size: bool, tree: Option<TreeInfo>) {
        let s = self.s;
        let h = self.row_h;
        let band = (top, h);
        if selected {
            self.fill_rr(x0 + 6.0 * s, top + 1.0 * s, x1 - x0 - 12.0 * s, h - 2.0 * s, 7.0 * s, if active { SEL } else { SEL_DIM }, 255);
        } else if marked {
            self.fill_rr(x0 + 6.0 * s, top + 1.0 * s, x1 - x0 - 12.0 * s, h - 2.0 * s, 7.0 * s, MARK, 34);
        }
        let isz = (h * 0.72).round();
        let mut ix = x0 + 14.0 * s;
        if let Some(t) = tree {
            ix = self.tree_guides(e, t, ix, top);
        }
        self.icon(e, ix, top + (h - isz) / 2.0, isz);
        let nx = ix + isz + 9.0 * s;
        let mut right = x1 - 14.0 * s;
        if marked {
            // A check badge on the right marks the row; no bar at the left edge.
            let r = h * 0.2;
            let cx = right - r;
            self.fill_rr(cx - r, top + h / 2.0 - r, 2.0 * r, 2.0 * r, r, MARK, 255);
            self.check(cx, top + h / 2.0, r * 0.62);
            right -= 2.0 * r + 10.0 * s;
        }
        if show_size && !e.is_dir {
            let size = xfs::human_size(e.size);
            let c = if selected && active { TEXT } else { MUTED };
            let w = self.band_text_right(&size, Face::Ui, self.small, c, right, band);
            right -= w + 12.0 * s;
        }
        let color = if marked {
            MARK
        } else if selected && active {
            BRIGHT
        } else if e.is_dir {
            mix(DIR, BRIGHT, 0.35)
        } else if e.is_exec {
            EXEC
        } else {
            TEXT
        };
        let face = if e.is_dir { Face::Bold } else { Face::Ui };
        self.band_text(&e.name, face, self.ui, color, nx, band, right - nx);
    }

    /// Tree guide lines, the elbow to this row, and a disclosure triangle for folders.
    /// Returns where the icon goes.
    fn tree_guides(&mut self, e: &Entry, t: TreeInfo, x: f32, top: f32) -> f32 {
        let s = self.s;
        let h = self.row_h;
        let u = (h * 0.85).round();
        let mid = top + h / 2.0;
        let line = mix(BORDER, MUTED, 0.35);
        let center = |level: u16| x + level as f32 * u + u / 2.0;
        for level in 0..t.depth.saturating_sub(1) {
            if t.rails & (1 << (level + 1)) != 0 {
                self.fill_rect(center(level).round(), top, 1.2 * s, h, line, 255);
            }
        }
        if t.depth > 0 {
            let c = center(t.depth - 1).round();
            let bottom = if t.last { mid } else { top + h };
            self.fill_rect(c, top, 1.2 * s, bottom - top, line, 255);
            self.fill_rect(c, mid, x + t.depth as f32 * u + u * 0.3 - c, 1.2 * s, line, 255);
        }
        let slot = x + t.depth as f32 * u;
        if e.is_dir {
            let r = h * 0.16;
            let (cx, cy) = (slot + u / 2.0, mid);
            let mut pb = PathBuilder::new();
            if t.expanded {
                pb.move_to(cx - r, cy - r * 0.55);
                pb.line_to(cx + r, cy - r * 0.55);
                pb.line_to(cx, cy + r * 0.75);
            } else {
                pb.move_to(cx - r * 0.55, cy - r);
                pb.line_to(cx - r * 0.55, cy + r);
                pb.line_to(cx + r * 0.75, cy);
            }
            pb.close();
            if let Some(path) = pb.finish() {
                self.pix.fill_path(&path, &paint(MUTED, 255), FillRule::Winding, Transform::identity(), None);
            }
        }
        slot + u
    }

    /// A check mark centered on `cx`, `cy` with arm length about `r`.
    fn check(&mut self, cx: f32, cy: f32, r: f32) {
        let mut pb = PathBuilder::new();
        pb.move_to(cx - r, cy);
        pb.line_to(cx - 0.3 * r, cy + 0.7 * r);
        pb.line_to(cx + r, cy - 0.65 * r);
        if let Some(path) = pb.finish() {
            let stroke = Stroke { width: 0.38 * r, line_cap: tiny_skia::LineCap::Round, line_join: tiny_skia::LineJoin::Round, ..Stroke::default() };
            self.pix.stroke_path(&path, &paint(BG, 255), &stroke, Transform::identity(), None);
        }
    }

    fn parent_card(&mut self, app: &App) -> PixelList {
        let r = app.areas.parent;
        if r.width < 3 || r.height < 3 {
            return PixelList::default();
        }
        let title = app.cwd.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "/".into());
        let b = self.card(r, &title, "", false);
        let sel = app.parent_state.selected();
        let prev = app.hifi_parent.map_or(0, |g| g.offset);
        let (rows, off) = self.window(&b, prev, sel, app.parent.len());
        for (i, e) in app.parent.iter().enumerate().skip(off).take(rows) {
            let top = b.top + (i - off) as f32 * self.row_h;
            self.entry_row(e, b.x0, b.x1, top, sel == Some(i), false, false, false, None);
        }
        self.pixel_list(&b, rows, off)
    }

    fn current_card(&mut self, app: &App) -> PixelList {
        let r = app.areas.current;
        let name = app.cwd.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "/".into());
        let title = if app.filter.is_empty() { name } else { format!("{name}   filter: {}", app.filter) };
        let footer = if app.len() == 0 { "empty".to_string() } else { format!("{} of {}", app.selected() + 1, app.len()) };
        let b = self.card(r, &title, &footer, true);
        let selected = app.selected();
        let prev = app.hifi_list.map_or(0, |g| g.offset);
        let (rows, off) = self.window(&b, prev, (app.len() > 0).then_some(selected), app.len());
        for (i, e) in app.entries().enumerate().skip(off).take(rows) {
            let top = b.top + (i - off) as f32 * self.row_h;
            self.entry_row(e, b.x0, b.x1, top, i == selected, true, app.marks.contains(&e.path), true, app.tree_info(i));
        }
        if app.len() == 0 {
            let msg = if app.filter.is_empty() { "Empty folder" } else { "No matches" };
            let mid = (b.top + b.bottom) / 2.0 - self.row_h / 2.0;
            self.band_text_center(msg, Face::Ui, self.ui, MUTED, b.x0, b.x1, (mid, self.row_h));
        }
        self.pixel_list(&b, rows, off)
    }

    /// Draws the preview card and returns the cell rect an image may fill.
    fn preview_card(&mut self, app: &App) -> Rect {
        let inner = app.areas.preview;
        if inner.width < 1 || inner.height < 1 {
            return inner;
        }
        let outer = Rect::new(inner.x - 1, inner.y - 1, inner.width + 2, inner.height + 2);
        let current = app.current();
        let title = current.map(|e| e.name.clone()).unwrap_or_default();
        let content = app.preview.as_ref().filter(|(k, _)| current.is_some_and(|e| e.path == k.path)).map(|(_, c)| c.clone());
        let footer = match content.as_deref() {
            Some(Content::Text { info, .. }) | Some(Content::Image { info, .. }) => info.clone(),
            Some(Content::Dir(entries)) => format!("{} items", entries.len()),
            _ => String::new(),
        };
        let b = self.card(outer, &title, &footer, false);
        // Whole cells inside the content band, for the image placement.
        let (cw, ch) = (self.cw as f32, self.ch as f32);
        let left = ((b.x0 + 8.0 * self.s) / cw).ceil() as u16;
        let right = ((b.x1 - 8.0 * self.s) / cw).floor() as u16;
        let top = (b.top / ch).ceil() as u16;
        let bottom = (b.bottom / ch).floor() as u16;
        let image_area = Rect::new(left, top, right.saturating_sub(left).max(1), bottom.saturating_sub(top).max(1));

        let Some(content) = content else { return image_area };
        let s = self.s;
        match &*content {
            Content::Dir(entries) => {
                let rows = ((b.bottom - b.top) / self.row_h).floor().max(0.0) as usize;
                for (i, e) in entries.iter().take(rows).enumerate() {
                    self.entry_row(e, b.x0, b.x1, b.top + i as f32 * self.row_h, false, false, false, true, None);
                }
                if entries.is_empty() {
                    let mid = (b.top + b.bottom) / 2.0 - self.row_h / 2.0;
                    self.band_text_center("Empty folder", Face::Ui, self.ui, MUTED, b.x0, b.x1, (mid, self.row_h));
                }
            }
            Content::Text { lines, .. } => {
                let size = self.mono;
                let lh = (size * 1.42).round();
                if lines.is_empty() {
                    let mid = (b.top + b.bottom) / 2.0 - self.row_h / 2.0;
                    self.band_text_center("Empty file", Face::Ui, self.ui, MUTED, b.x0, b.x1, (mid, self.row_h));
                }
                let gutter = lines.first().and_then(|l| l.spans.first()).map_or(0.0, |sp| self.measure(&sp.content, Face::Mono, size));
                let code_x = b.x0 + 12.0 * s + gutter + 10.0 * s;
                for (i, line) in lines.iter().skip(app.preview_scroll as usize).enumerate() {
                    let line_top = b.top + i as f32 * lh;
                    if line_top + lh > b.bottom {
                        break;
                    }
                    let base = self.baseline(line_top, lh, Face::Mono, size);
                    let end = b.x1 - 12.0 * s;
                    let mut x = b.x0 + 12.0 * s;
                    for (n, span) in line.spans.iter().enumerate() {
                        if x >= end {
                            break;
                        }
                        let c = if n == 0 { mix(MUTED, CARD, 0.35) } else { rgb(span.style.fg, TEXT) };
                        x += self.text(&span.content, Face::Mono, size, c, x, base, end - x, false);
                        if n == 0 {
                            x = code_x;
                            self.fill_rect(x - 5.0 * s, line_top, 1.0, lh, BORDER, 140);
                        }
                    }
                }
            }
            Content::Info(lines) => {
                let rh = self.row_h;
                let mut y = (b.top + b.bottom) / 2.0 - rh;
                if let Some(e) = current.filter(|e| !e.is_dir) {
                    let isz = (rh * 3.2).min((b.x1 - b.x0) * 0.4).min((b.bottom - b.top) * 0.35);
                    self.icon(e, (b.x0 + b.x1 - isz) / 2.0, y - isz - rh * 0.4, isz);
                    let name = e.name.clone();
                    self.band_text_center(&name, Face::Bold, self.ui, BRIGHT, b.x0, b.x1, (y, rh));
                    y += rh * 1.1;
                }
                for line in lines {
                    let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect::<String>().trim().to_string();
                    if text.is_empty() || y + rh > b.bottom {
                        continue;
                    }
                    let c = rgb(line.spans.first().and_then(|s| s.style.fg).or(line.style.fg), MUTED);
                    self.band_text_center(&text, Face::Ui, self.small, c, b.x0, b.x1, (y, rh));
                    y += rh;
                }
            }
            Content::Image { .. } => {}
        }
        image_area
    }

    fn status(&mut self, app: &App, band: (f32, f32)) {
        let s = self.s;
        let width = self.x(self.cols);
        if let Some(prompt) = &app.prompt {
            let label = prompt.label();
            let lw = self.measure(&label, Face::Bold, self.small);
            let h = (self.row_h * 0.95).min(band.1 - 4.0 * s);
            let top = band.0 + (band.1 - h) / 2.0;
            self.fill_rr(10.0 * s, top, lw + 20.0 * s, h, h / 2.0, MARK, 255);
            self.band_text(&label, Face::Bold, self.small, BG, 20.0 * s, (top, h), lw + 1.0);
            let bx = lw + 40.0 * s;
            let bw = (width * 0.55).max(bx + 200.0 * s) - bx;
            self.fill_rr(bx, top, bw, h, 7.0 * s, CARD, 255);
            self.stroke_rr(bx, top, bw, h, 7.0 * s, ACCENT, 180, 1.2 * s);
            let tw = self.band_text(&prompt.input, Face::Ui, self.ui, BRIGHT, bx + 10.0 * s, (top, h), bw - 24.0 * s);
            self.fill_rect(bx + 11.0 * s + tw, top + 5.0 * s, 2.0 * s, h - 10.0 * s, ACCENT, 255);
            return;
        }

        // Right side first so the left knows how much room it has.
        let mut items: Vec<(String, Rgb)> = Vec::new();
        if !app.marks.is_empty() {
            items.push((format!("{} marked", app.marks.len()), MARK));
        }
        if let Some((list, op)) = &app.clip {
            let verb = if *op == ClipOp::Copy { "copy" } else { "move" };
            items.push((format!("{} to {verb}", list.len()), MARK));
        }
        if app.hidden {
            items.push(("hidden shown".into(), MUTED));
        }
        items.push((format!("sort {}", app.sort.label()), MUTED));
        items.push(("? help".into(), ACCENT));
        let mut right = width - 14.0 * s;
        for (text, c) in items.iter().rev() {
            let w = self.band_text_right(text, Face::Ui, self.small, *c, right, band);
            right -= w + 20.0 * s;
        }

        let mut x = 14.0 * s;
        let max = right - 10.0 * s;
        if let Some(msg) = &app.msg {
            self.band_text(&msg.text, Face::Ui, self.small, if msg.error { RED } else { EXEC }, x, band, max - x);
        } else if let Some(e) = app.current() {
            x += self.band_text(&xfs::perm_string(e), Face::Mono, self.small, MUTED, x, band, max - x) + 16.0 * s;
            if !e.is_dir {
                x += self.band_text(&xfs::human_size(e.size), Face::Ui, self.small, TEXT, x, band, max - x) + 16.0 * s;
            }
            if let Some(t) = e.modified {
                x += self.band_text(&xfs::format_time(t), Face::Ui, self.small, MUTED, x, band, max - x) + 16.0 * s;
            }
            if e.is_link
                && let Ok(target) = std::fs::read_link(&e.path)
            {
                self.band_text(&format!("→ {}", target.display()), Face::Ui, self.small, LINK, x, band, max - x);
            }
        }
    }

    fn help(&mut self) {
        let s = self.s;
        let (width, height) = (self.x(self.cols), self.y(self.rows));
        self.fill_rect(0.0, 0.0, width, height, (0, 0, 0), 130);
        let size = self.ui;
        let key_w = ui::HELP.iter().map(|(k, _)| self.keys_width(k)).fold(0.0, f32::max);
        let desc_w = ui::HELP.iter().map(|(_, d)| self.measure(d, Face::Ui, size)).fold(0.0, f32::max);
        let col_w = key_w + 16.0 * s + desc_w;
        let pad = 24.0 * s;
        // Two columns when they fit; rows are pixels, not cells, so the card always fits.
        let columns = if 2.0 * col_w + 3.0 * pad <= width - 20.0 * s { 2 } else { 1 };
        let per_col = ui::HELP.len().div_ceil(columns);
        let title_h = self.ch as f32 * 1.4;
        let avail = height - 24.0 * s - title_h - pad;
        let lh = (avail / per_col as f32).min(self.ch as f32 * 1.05);
        let w = (columns as f32 * col_w + (columns as f32 + 1.0) * pad).min(width - 20.0 * s);
        let h = title_h + per_col as f32 * lh + pad;
        let (x, y) = ((width - w) / 2.0, ((height - h) / 2.0).max(10.0 * s));
        for i in (1..=6).rev() {
            let g = i as f32 * 3.0 * s;
            self.fill_rr(x - g, y - g + 4.0 * s, w + 2.0 * g, h + 2.0 * g, 16.0 * s + g, (0, 0, 0), 14);
        }
        self.fill_rr(x, y, w, h, 14.0 * s, CARD, 255);
        self.stroke_rr(x, y, w, h, 14.0 * s, BORDER, 255, 1.0 * s);
        let (asc, desc) = self.glyphs.metrics(Face::Bold, size);
        let tb = (y + (title_h - (asc - desc)) / 2.0 + asc).round();
        self.text("Keyboard", Face::Bold, size, BRIGHT, x + pad, tb, w, true);
        self.fill_rect(x + 1.0, y + title_h, w - 2.0, 1.0, BORDER, 160);
        for (i, (k, d)) in ui::HELP.iter().enumerate() {
            let (col, row) = (i / per_col, i % per_col);
            let cx = x + pad + col as f32 * (col_w + pad);
            let top = y + title_h + pad / 2.0 + row as f32 * lh;
            let mut kx = cx;
            for token in k.split(' ') {
                kx += self.key_cap(token, kx, top, lh) + 5.0 * s;
            }
            let b = (top + (lh - (asc - desc)) / 2.0 + asc).round();
            self.text(d, Face::Ui, size, TEXT, cx + key_w + 16.0 * s, b, desc_w + 2.0, true);
        }
    }

    /// Key names as drawn on a cap; symbols the UI font lacks become words.
    fn cap_label(key: &str) -> &str {
        match key {
            "⌫" => "bksp",
            _ => key,
        }
    }

    fn keys_width(&mut self, keys: &str) -> f32 {
        let s = self.s;
        keys.split(' ').map(|t| self.measure(Self::cap_label(t), Face::Mono, self.small) + 12.0 * s + 5.0 * s).sum()
    }

    fn key_cap(&mut self, key: &str, x: f32, top: f32, lh: f32) -> f32 {
        let s = self.s;
        let key = Self::cap_label(key);
        let tw = self.measure(key, Face::Mono, self.small);
        let w = tw + 12.0 * s;
        let h = (lh - 5.0 * s).max(8.0 * s);
        let t = top + (lh - h) / 2.0 - 0.75 * s;
        self.fill_rr(x, t + 1.5 * s, w, h, 5.0 * s, (16, 17, 24), 255);
        self.fill_rr(x, t, w, h, 5.0 * s, (46, 50, 70), 255);
        self.stroke_rr(x, t, w, h, 5.0 * s, (72, 78, 104), 255, 1.0 * s);
        let (asc, desc) = self.glyphs.metrics(Face::Mono, self.small);
        let b = (t + (h - (asc - desc)) / 2.0 + asc).round();
        self.text(key, Face::Mono, self.small, BRIGHT, x + 6.0 * s, b, tw + 1.0, false);
        w
    }
}

/// Blends a glyph coverage bitmap onto an opaque pixmap, clipped to `clip` horizontally.
fn blend(pix: &mut Pixmap, bm: &Bitmap, ox: i32, baseline: i32, c: Rgb, clip: (f32, f32)) {
    let (pw, ph) = (pix.width() as i32, pix.height() as i32);
    let (cx0, cx1) = (clip.0.floor() as i32, clip.1.ceil() as i32);
    let data = pix.data_mut();
    for gy in 0..bm.h as i32 {
        let y = baseline + bm.top + gy;
        if y < 0 || y >= ph {
            continue;
        }
        for gx in 0..bm.w as i32 {
            let x = ox + bm.left + gx;
            if x < 0 || x >= pw || x < cx0 || x >= cx1 {
                continue;
            }
            let a = bm.cov[(gy as usize) * bm.w + gx as usize] as u32;
            if a == 0 {
                continue;
            }
            let i = ((y * pw + x) * 4) as usize;
            data[i] = ((c.0 as u32 * a + data[i] as u32 * (255 - a)) / 255) as u8;
            data[i + 1] = ((c.1 as u32 * a + data[i + 1] as u32 * (255 - a)) / 255) as u8;
            data[i + 2] = ((c.2 as u32 * a + data[i + 2] as u32 * (255 - a)) / 255) as u8;
        }
    }
}
