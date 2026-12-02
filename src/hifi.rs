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

use crate::app::{App, ClipOp};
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

    /// Draws the frame. Returns uploads (send before the frame) and deletes (send after).
    pub fn render(&mut self, app: &App, area: Rect) -> (Vec<u8>, Vec<u8>) {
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
        self.s = ch as f32 / 18.0;
        self.ui = ch as f32 * 0.52;
        self.small = ch as f32 * 0.45;
        self.mono = ch as f32 * 0.46;

        self.pix.fill(tiny_skia::Color::from_rgba8(BG.0, BG.1, BG.2, 255));
        self.header(app);
        self.parent_card(app);
        self.current_card(app);
        self.preview_card(app);
        self.status(app);
        if app.help {
            self.help();
        }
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

    /// The baseline that centers `face` at `size` vertically in cell row `row`.
    fn baseline(&self, row: u16, face: Face, size: f32) -> f32 {
        let (asc, desc) = self.glyphs.metrics(face, size);
        (self.y(row) + (self.ch as f32 - (asc - desc)) / 2.0 + asc).round()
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

    /// Text in a cell row, vertically centered.
    #[allow(clippy::too_many_arguments)]
    fn row_text(&mut self, s: &str, face: Face, size: f32, c: Rgb, x: f32, row: u16, max_w: f32) -> f32 {
        let b = self.baseline(row, face, size);
        self.text(s, face, size, c, x, b, max_w, true)
    }

    fn row_text_right(&mut self, s: &str, face: Face, size: f32, c: Rgb, right: f32, row: u16) -> f32 {
        let w = self.measure(s, face, size);
        self.row_text(s, face, size, c, right - w, row, w + 1.0);
        w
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

    fn header(&mut self, app: &App) {
        let s = self.s;
        let width = self.x(self.cols);
        let label = app.gfx.label();
        let lw = self.measure(label, Face::Bold, self.small);
        let pill_w = lw + 18.0 * s;
        let pill_h = self.ch as f32 - 6.0 * s;
        let pill_x = width - pill_w - 8.0 * s;
        self.fill_rr(pill_x, 3.0 * s, pill_w, pill_h, pill_h / 2.0, IMAGE, 255);
        self.row_text(label, Face::Bold, self.small, BG, pill_x + 9.0 * s, 0, lw + 1.0);

        // Breadcrumb: muted folders, the selected entry bright, oldest folders dropped first.
        let path = ui::display_path(&app.cwd);
        let mut parts: Vec<String> = if let Some(rest) = path.strip_prefix('~') {
            std::iter::once("~".to_string()).chain(rest.split('/').filter(|p| !p.is_empty()).map(String::from)).collect()
        } else {
            std::iter::once("/".to_string()).chain(path.split('/').filter(|p| !p.is_empty()).map(String::from)).collect()
        };
        let current = app.current().map(|e| e.name.clone());
        let sep = "  ›  ";
        let sep_w = self.measure(sep, Face::Ui, self.ui);
        let max = pill_x - 20.0 * s;
        let mut dropped = false;
        loop {
            let mut w: f32 = parts.iter().map(|p| self.measure(p, Face::Ui, self.ui)).sum::<f32>() + sep_w * parts.len() as f32;
            if let Some(c) = &current {
                w += self.measure(c, Face::Bold, self.ui);
            }
            if dropped {
                w += self.measure("…", Face::Ui, self.ui) + sep_w;
            }
            if w <= max || parts.len() <= 1 {
                break;
            }
            parts.remove(0);
            dropped = true;
        }
        let mut x = 12.0 * s;
        if dropped {
            x += self.row_text("…", Face::Ui, self.ui, MUTED, x, 0, max);
            x += self.row_text(sep, Face::Ui, self.ui, BORDER, x, 0, max);
        }
        for p in &parts {
            x += self.row_text(p, Face::Ui, self.ui, MUTED, x, 0, max - x);
            x += self.row_text(sep, Face::Ui, self.ui, mix(MUTED, BG, 0.4), x, 0, max - x);
        }
        if let Some(c) = current {
            self.row_text(&c, Face::Bold, self.ui, BRIGHT, x, 0, max - x);
        }
    }

    /// A rounded card over the cell rect `r`, with a title row and an optional footer in
    /// its bottom row. Returns the content x range.
    fn card(&mut self, r: Rect, title: &str, footer: &str, active: bool) -> (f32, f32) {
        let s = self.s;
        let m = 3.0 * s;
        let (x, y) = (self.x(r.x) + m, self.y(r.y) + m);
        let (w, h) = (r.width as f32 * self.cw as f32 - 2.0 * m, r.height as f32 * self.ch as f32 - 2.0 * m);
        let rad = 10.0 * s;
        self.fill_rr(x, y, w, h, rad, CARD, 255);
        if active {
            self.stroke_rr(x, y, w, h, rad, ACCENT, 150, 1.3 * s);
        } else {
            self.stroke_rr(x, y, w, h, rad, BORDER, 255, 1.0 * s);
        }
        let title_c = if active { BRIGHT } else { MUTED };
        self.row_text(title, Face::Bold, self.small, title_c, x + 12.0 * s, r.y, w - 24.0 * s);
        self.fill_rect(x + 1.0, self.y(r.y + 1) - 1.0, w - 2.0, 1.0, BORDER, 160);
        if !footer.is_empty() && r.height > 2 {
            self.row_text_right(footer, Face::Ui, self.small, MUTED, x + w - 12.0 * s, r.y + r.height - 1);
        }
        (x, x + w)
    }

    #[allow(clippy::too_many_arguments)]
    fn entry_row(&mut self, e: &Entry, x0: f32, x1: f32, row: u16, selected: bool, active: bool, marked: bool, show_size: bool) {
        let s = self.s;
        let ch = self.ch as f32;
        let top = self.y(row);
        if selected {
            self.fill_rr(x0 + 5.0 * s, top + 1.0 * s, x1 - x0 - 10.0 * s, ch - 2.0 * s, 6.0 * s, if active { SEL } else { SEL_DIM }, 255);
        }
        if marked {
            self.fill_rr(x0 + 2.0 * s, top + 4.0 * s, 3.0 * s, ch - 8.0 * s, 1.5 * s, MARK, 255);
        }
        let isz = (ch * 0.62).round();
        let ix = x0 + 12.0 * s;
        self.icon(e, ix, top + (ch - isz) / 2.0, isz);
        let nx = ix + isz + 8.0 * s;
        let mut right = x1 - 12.0 * s;
        if show_size && !e.is_dir {
            let size = xfs::human_size(e.size);
            let c = if selected && active { TEXT } else { MUTED };
            let w = self.row_text_right(&size, Face::Ui, self.small, c, right, row);
            right -= w + 10.0 * s;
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
        self.row_text(&e.name, face, self.ui, color, nx, row, right - nx);
    }

    fn parent_card(&mut self, app: &App) {
        let r = app.areas.parent;
        if r.width < 3 || r.height < 3 {
            return;
        }
        let title = app.cwd.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "/".into());
        let (x0, x1) = self.card(r, &title, "", false);
        let offset = app.parent_state.offset();
        for i in 0..r.height.saturating_sub(2) {
            let Some(e) = app.parent.get(offset + i as usize) else { break };
            let selected = app.parent_state.selected() == Some(offset + i as usize);
            self.entry_row(e, x0, x1, r.y + 1 + i, selected, false, false, false);
        }
    }

    fn current_card(&mut self, app: &App) {
        let r = app.areas.current;
        if r.width < 3 || r.height < 3 {
            return;
        }
        let name = app.cwd.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "/".into());
        let title = if app.filter.is_empty() { name } else { format!("{name}   filter: {}", app.filter) };
        let footer = if app.len() == 0 { "empty".to_string() } else { format!("{} of {}", app.selected() + 1, app.len()) };
        let (x0, x1) = self.card(r, &title, &footer, true);
        let offset = app.list_state.offset();
        let selected = app.selected();
        for (i, e) in app.entries().skip(offset).take(r.height.saturating_sub(2) as usize).enumerate() {
            let idx = offset + i;
            self.entry_row(e, x0, x1, r.y + 1 + i as u16, idx == selected, true, app.marks.contains(&e.path), true);
        }
        if app.len() == 0 {
            let msg = if app.filter.is_empty() { "Empty folder" } else { "No matches" };
            let w = self.measure(msg, Face::Ui, self.ui);
            self.row_text(msg, Face::Ui, self.ui, MUTED, (x0 + x1 - w) / 2.0, r.y + r.height / 2, w + 1.0);
        }
    }

    fn preview_card(&mut self, app: &App) {
        let inner = app.areas.preview;
        if inner.width < 1 || inner.height < 1 {
            return;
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
        let (x0, x1) = self.card(outer, &title, &footer, false);
        let Some(content) = content else { return };
        match &*content {
            Content::Dir(entries) => {
                for (i, e) in entries.iter().take(inner.height as usize).enumerate() {
                    self.entry_row(e, x0, x1, inner.y + i as u16, false, false, false, true);
                }
                if entries.is_empty() {
                    let w = self.measure("Empty folder", Face::Ui, self.ui);
                    self.row_text("Empty folder", Face::Ui, self.ui, MUTED, (x0 + x1 - w) / 2.0, inner.y + inner.height / 2, w + 1.0);
                }
            }
            Content::Text { lines, .. } => {
                // Pixels are not bound to cells: code gets a real line height, so far more
                // of the file fits than one line per cell row.
                let s = self.s;
                let size = self.mono;
                let lh = (size * 1.5).round();
                let (asc, desc) = self.glyphs.metrics(Face::Mono, size);
                let top = self.y(inner.y) + 2.0 * s;
                let bottom = self.y(inner.y + inner.height);
                if lines.is_empty() {
                    let w = self.measure("Empty file", Face::Ui, self.ui);
                    self.row_text("Empty file", Face::Ui, self.ui, MUTED, (x0 + x1 - w) / 2.0, inner.y + inner.height / 2, w + 1.0);
                }
                let gutter = lines.first().and_then(|l| l.spans.first()).map_or(0.0, |sp| self.measure(&sp.content, Face::Mono, size));
                for (i, line) in lines.iter().skip(app.preview_scroll as usize).enumerate() {
                    let line_top = top + i as f32 * lh;
                    if line_top + lh > bottom {
                        break;
                    }
                    let b = (line_top + (lh - (asc - desc)) / 2.0 + asc).round();
                    let mut x = x0 + 10.0 * s;
                    let end = x1 - 10.0 * s;
                    for (n, span) in line.spans.iter().enumerate() {
                        if x >= end {
                            break;
                        }
                        let c = if n == 0 { mix(MUTED, CARD, 0.35) } else { rgb(span.style.fg, TEXT) };
                        x += self.text(&span.content, Face::Mono, size, c, x, b, end - x, false);
                        if n == 0 {
                            x = x0 + 10.0 * s + gutter + 8.0 * s;
                            self.fill_rect(x - 5.0 * s, line_top, 1.0, lh, BORDER, 140);
                        }
                    }
                }
            }
            Content::Info(lines) => {
                let mid = (x0 + x1) / 2.0;
                let mut row = inner.y + inner.height / 2;
                if let Some(e) = current.filter(|e| !e.is_dir) {
                    let isz = (self.ch as f32 * 4.0).min((x1 - x0) * 0.4);
                    let rows_up = (isz / self.ch as f32).ceil() as u16 + 1;
                    let top_row = row.saturating_sub(rows_up).max(inner.y);
                    self.icon(e, mid - isz / 2.0, self.y(top_row), isz);
                    let name = e.name.clone();
                    let w = self.measure(&name, Face::Bold, self.ui).min(x1 - x0 - 20.0 * self.s);
                    self.row_text(&name, Face::Bold, self.ui, BRIGHT, mid - w / 2.0, row, w + 1.0);
                    row += 1;
                }
                for line in lines {
                    let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect::<String>().trim().to_string();
                    if text.is_empty() || row >= inner.y + inner.height {
                        continue;
                    }
                    let c = rgb(line.spans.first().and_then(|s| s.style.fg).or(line.style.fg), MUTED);
                    let c = if c == (128, 128, 128) { MUTED } else { c };
                    let w = self.measure(&text, Face::Ui, self.small).min(x1 - x0 - 20.0 * self.s);
                    self.row_text(&text, Face::Ui, self.small, c, mid - w / 2.0, row, w + 1.0);
                    row += 1;
                }
            }
            Content::Image { .. } => {}
        }
    }

    fn status(&mut self, app: &App) {
        let s = self.s;
        let row = self.rows.saturating_sub(1);
        let width = self.x(self.cols);
        if let Some(prompt) = &app.prompt {
            let label = prompt.label();
            let lw = self.measure(&label, Face::Bold, self.small);
            let h = self.ch as f32 - 4.0 * s;
            let top = self.y(row) + 2.0 * s;
            self.fill_rr(8.0 * s, top, lw + 18.0 * s, h, h / 2.0, MARK, 255);
            self.row_text(&label, Face::Bold, self.small, BG, 17.0 * s, row, lw + 1.0);
            let bx = lw + 34.0 * s;
            let bw = (width * 0.55).max(bx + 200.0 * s) - bx;
            self.fill_rr(bx, top, bw, h, 6.0 * s, CARD, 255);
            self.stroke_rr(bx, top, bw, h, 6.0 * s, ACCENT, 180, 1.2 * s);
            let tw = self.row_text(&prompt.input, Face::Ui, self.ui, BRIGHT, bx + 8.0 * s, row, bw - 20.0 * s);
            self.fill_rect(bx + 9.0 * s + tw, top + 4.0 * s, 2.0 * s, h - 8.0 * s, ACCENT, 255);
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
        let mut right = width - 12.0 * s;
        for (text, c) in items.iter().rev() {
            let w = self.row_text_right(text, Face::Ui, self.small, *c, right, row);
            right -= w + 18.0 * s;
        }

        let mut x = 12.0 * s;
        let max = right - 10.0 * s;
        if let Some(msg) = &app.msg {
            self.row_text(&msg.text, Face::Ui, self.small, if msg.error { RED } else { EXEC }, x, row, max - x);
        } else if let Some(e) = app.current() {
            x += self.row_text(&xfs::perm_string(e), Face::Mono, self.small, MUTED, x, row, max - x) + 14.0 * s;
            if !e.is_dir {
                x += self.row_text(&xfs::human_size(e.size), Face::Ui, self.small, TEXT, x, row, max - x) + 14.0 * s;
            }
            if let Some(t) = e.modified {
                x += self.row_text(&xfs::format_time(t), Face::Ui, self.small, MUTED, x, row, max - x) + 14.0 * s;
            }
            if e.is_link
                && let Ok(target) = std::fs::read_link(&e.path)
            {
                self.row_text(&format!("→ {}", target.display()), Face::Ui, self.small, LINK, x, row, max - x);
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
