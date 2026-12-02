//! Drawing: a header, three bordered cards (parent, current, preview) and a status line.

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, List, ListItem, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use crate::app::{App, ClipOp, TreeInfo, ViewMode};
use crate::fs::{self as xfs, Entry};
use crate::graphics::{self, GfxMode};
use crate::preview::{Content, ImageData};

const ACCENT: Color = Color::Rgb(122, 162, 247);
const MUTED: Color = Color::Rgb(86, 95, 120);
const DIR: Color = Color::Rgb(122, 162, 247);
const EXEC: Color = Color::Rgb(158, 206, 106);
const LINK: Color = Color::Rgb(125, 207, 255);
const IMAGE: Color = Color::Rgb(187, 154, 247);
const MARK: Color = Color::Rgb(224, 175, 104);
const SELECT_BG: Color = Color::Rgb(41, 46, 66);

pub fn draw(f: &mut Frame, app: &mut App) {
    let hifi = app.gfx == GfxMode::Kitty && app.hifi.is_some();
    // KITTY mode draws the bars at the zoomed text size, so they take more cells.
    app.bar = if hifi { (app.zoom * 1.15).ceil().max(1.0) as u16 } else { 1 };
    let bar = app.bar;
    let [header, body, status] = Layout::vertical([Constraint::Length(bar), Constraint::Fill(1), Constraint::Length(bar)]).areas(f.area());
    let columns = match app.view_mode {
        ViewMode::Columns => [Constraint::Percentage(18), Constraint::Percentage(32), Constraint::Percentage(50)],
        ViewMode::Tree => [Constraint::Length(0), Constraint::Percentage(45), Constraint::Percentage(55)],
    };
    let [parent, current, preview] = Layout::horizontal(columns).areas(body);
    if !hifi {
        app.hifi_list = None;
        app.hifi_parent = None;
    }

    draw_header(f, app, header);
    draw_parent(f, app, parent);
    draw_current(f, app, current);
    draw_preview(f, app, preview);
    draw_status(f, app, status);
    if app.help {
        draw_help(f);
    }
    app.areas.parent = parent;
    app.areas.current = current;

    // KITTY mode: the widgets above measured the layout and scrolled the lists; now the
    // whole screen is drawn again in pixels and the cells become image placeholders.
    if app.gfx == GfxMode::Kitty
        && let Some(mut hifi) = app.hifi.take()
    {
        let (uploads, deletes) = hifi.render(app, f.area());
        if !uploads.is_empty() {
            // Before ratatui flushes this frame, so every placeholder has its image.
            let mut out = std::io::stdout();
            let _ = std::io::Write::write_all(&mut out, &uploads);
            let _ = std::io::Write::flush(&mut out);
        }
        // Old tiles go after this frame replaced them on screen.
        app.queue(deletes);
        hifi.place(f.buffer_mut());
        app.hifi = Some(hifi);
        if !app.help {
            draw_kitty_image(f, app);
        }
    }
}

/// Placeholder cells for the previewed image, on top of the hifi tiles.
fn draw_kitty_image(f: &mut Frame, app: &App) {
    let Some((key, content)) = &app.preview else { return };
    if app.current().is_none_or(|e| e.path != key.path) {
        return;
    }
    if let Content::Image { data: ImageData::Kitty { cols, rows, .. }, .. } = &**content
        && let Some(id) = app.kitty_id(key)
    {
        draw_placeholders(f.buffer_mut(), centered(app.areas.preview, *cols, *rows), id);
    }
}

fn card(title: String, focused: bool) -> Block<'static> {
    let color = if focused { ACCENT } else { MUTED };
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(color))
        .title(Line::from(Span::styled(format!(" {title} "), Style::new().fg(color).add_modifier(Modifier::BOLD))))
}

pub fn display_path(path: &std::path::Path) -> String {
    let s = path.display().to_string();
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() && s.starts_with(&home) => format!("~{}", &s[home.len()..]),
        _ => s,
    }
}

fn draw_header(f: &mut Frame, app: &App, area: Rect) {
    let badge_style = match app.gfx {
        GfxMode::Kitty => Style::new().fg(Color::Black).bg(IMAGE),
        GfxMode::Tui => Style::new().fg(Color::Black).bg(EXEC),
    };
    let badge = format!(" {} ", app.gfx.label());
    let mut path = display_path(&app.location());
    if let Some(e) = app.current() {
        if !path.ends_with('/') {
            path.push('/');
        }
        path.push_str(&e.name);
    }
    // Keep the tail of a long path; the file name matters more than the root.
    let room = (area.width as usize).saturating_sub(badge.width() + 3);
    if path.width() > room {
        let mut tail: Vec<char> = Vec::new();
        let mut w = 1;
        for c in path.chars().rev() {
            w += unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
            if w > room {
                break;
            }
            tail.push(c);
        }
        path = std::iter::once('…').chain(tail.into_iter().rev()).collect();
    }
    let left = Line::from(vec![Span::raw(" "), Span::styled(path, Style::new().fg(ACCENT).add_modifier(Modifier::BOLD))]);
    f.render_widget(Paragraph::new(left), area);
    f.render_widget(Paragraph::new(Line::from(Span::styled(badge, badge_style.add_modifier(Modifier::BOLD)))).alignment(Alignment::Right), area);
}

fn entry_style(e: &Entry) -> Style {
    let fg = if e.is_dir {
        DIR
    } else if e.is_link {
        LINK
    } else if xfs::is_image(e) {
        IMAGE
    } else if e.is_exec {
        EXEC
    } else {
        Color::Reset
    };
    let style = Style::new().fg(fg);
    if e.is_dir { style.add_modifier(Modifier::BOLD) } else { style }
}

fn truncate(s: &str, width: usize) -> String {
    if s.width() <= width {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if w + cw + 1 > width {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('…');
    out
}

/// One list row: mark, name (with / for folders, @ for links), size on the right.
/// Tree guide lines and the open or closed marker for a tree row.
fn tree_prefix(e: &Entry, t: TreeInfo) -> String {
    let mut s = String::new();
    for level in 0..t.depth.saturating_sub(1) {
        s.push_str(if t.rails & (1 << (level + 1)) != 0 { "│ " } else { "  " });
    }
    if t.depth > 0 {
        s.push_str(if t.last { "└─" } else { "├─" });
    }
    s.push_str(match (e.is_dir, t.expanded) {
        (true, true) => "▾ ",
        (true, false) => "▸ ",
        _ if t.depth > 0 => " ",
        _ => "  ",
    });
    s
}

fn entry_line(e: &Entry, width: usize, marked: bool, with_size: bool, tree: Option<TreeInfo>) -> Line<'static> {
    let mark = if marked { Span::styled("✓", Style::new().fg(MARK)) } else { Span::raw(" ") };
    let prefix = tree.map(|t| tree_prefix(e, t)).unwrap_or_default();
    let suffix = if e.is_dir { "/" } else if e.is_link { "@" } else { "" };
    let size = if with_size && !e.is_dir { xfs::human_size(e.size) } else { String::new() };
    let name_width = width.saturating_sub(1 + prefix.width() + size.width() + usize::from(!size.is_empty()));
    let name = truncate(&format!("{}{suffix}", e.name), name_width);
    let pad = name_width.saturating_sub(name.width());
    let mut style = entry_style(e);
    if marked {
        style = style.fg(MARK);
    }
    Line::from(vec![
        mark,
        Span::styled(prefix, Style::new().fg(MUTED)),
        Span::styled(name, style),
        Span::raw(" ".repeat(pad + usize::from(!size.is_empty()))),
        Span::styled(size, Style::new().fg(MUTED)),
    ])
}

fn draw_parent(f: &mut Frame, app: &mut App, area: Rect) {
    if area.width == 0 {
        return;
    }
    let title = app.cwd.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "/".into());
    let block = card(title, false);
    let width = block.inner(area).width as usize;
    let items: Vec<ListItem> = app.parent.iter().map(|e| ListItem::new(entry_line(e, width, false, false, None))).collect();
    let list = List::new(items).block(block).highlight_style(Style::new().bg(SELECT_BG));
    f.render_stateful_widget(list, area, &mut app.parent_state);
}

fn draw_current(f: &mut Frame, app: &mut App, area: Rect) {
    let name = app.cwd.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "/".into());
    let title = if app.filter.is_empty() { name } else { format!("{name}  /{}", app.filter) };
    let count = if app.len() == 0 { "empty".to_string() } else { format!("{}/{}", app.selected() + 1, app.len()) };
    let block = card(title, true).title_bottom(Line::from(Span::styled(format!(" {count} "), Style::new().fg(MUTED))).right_aligned());
    let width = block.inner(area).width as usize;
    let items: Vec<ListItem> =
        app.entries().enumerate().map(|(i, e)| ListItem::new(entry_line(e, width, app.marks.contains(&e.path), true, app.tree_info(i)))).collect();
    let list = List::new(items).block(block).highlight_style(Style::new().bg(SELECT_BG).add_modifier(Modifier::BOLD));
    f.render_stateful_widget(list, area, &mut app.list_state);
}

fn draw_preview(f: &mut Frame, app: &mut App, area: Rect) {
    let title = app.current().map(|e| e.name.clone()).unwrap_or_default();
    let mut block = card(title, false);
    let info = match app.preview.as_ref().map(|(_, c)| &**c) {
        Some(Content::Text { info, .. }) | Some(Content::Image { info, .. }) => Some(info.clone()),
        Some(Content::Dir(entries)) => Some(format!("{} items", entries.len())),
        _ => None,
    };
    if let Some(info) = info {
        block = block.title_bottom(Line::from(Span::styled(format!(" {info} "), Style::new().fg(MUTED))).right_aligned());
    }
    let inner = block.inner(area);
    app.areas.preview = inner;
    f.render_widget(block, area);

    let Some((key, content)) = app.preview.clone() else { return };
    // A preview from before the selection moved stays up until the new one is ready, but
    // only if it belongs to the selected entry.
    if app.current().is_none_or(|e| e.path != key.path) {
        return;
    }
    match &*content {
        Content::Dir(entries) => {
            let width = inner.width as usize;
            let lines: Vec<Line> = entries.iter().take(inner.height as usize).map(|e| entry_line(e, width, false, true, None)).collect();
            if lines.is_empty() {
                f.render_widget(Paragraph::new(Line::styled(" empty folder", Style::new().fg(MUTED))), inner);
            } else {
                f.render_widget(Paragraph::new(lines), inner);
            }
        }
        Content::Text { lines, .. } => {
            let max = lines.len().saturating_sub(inner.height as usize) as u16;
            app.preview_scroll = app.preview_scroll.min(max);
            f.render_widget(Paragraph::new(lines.clone()).scroll((app.preview_scroll, 0)), inner);
        }
        Content::Info(lines) => f.render_widget(Paragraph::new(lines.clone()).wrap(Wrap { trim: false }), inner),
        Content::Image { data, .. } => match data {
            ImageData::Kitty { cols, rows, .. } => {
                if let Some(id) = app.kitty_id(&key) {
                    draw_placeholders(f.buffer_mut(), centered(inner, *cols, *rows), id);
                }
            }
            ImageData::Blocks { cols, rows, cells } => draw_blocks(f.buffer_mut(), centered(inner, *cols, *rows), *cols, cells),
        },
    }
}

pub fn centered(area: Rect, cols: u16, rows: u16) -> Rect {
    let w = cols.min(area.width);
    let h = rows.min(area.height);
    Rect::new(area.x + (area.width - w) / 2, area.y + (area.height - h) / 2, w, h)
}

/// Kitty Unicode placeholder cells: every cell names its own row and column, so the
/// terminal can place any cell ratatui rewrites on its own.
fn draw_placeholders(buf: &mut Buffer, area: Rect, id: u32) {
    let color = graphics::id_color(id);
    for row in 0..area.height {
        for col in 0..area.width {
            let cell = &mut buf[(area.x + col, area.y + row)];
            cell.set_symbol(&graphics::placeholder(row, col));
            cell.set_style(Style::new().fg(color).bg(Color::Reset));
        }
    }
}

fn draw_blocks(buf: &mut Buffer, area: Rect, cols: u16, cells: &[(Option<Color>, Option<Color>)]) {
    for row in 0..area.height {
        for col in 0..area.width {
            let (top, bottom) = cells[(row * cols + col) as usize];
            let cell = &mut buf[(area.x + col, area.y + row)];
            match (top, bottom) {
                (Some(t), Some(b)) => {
                    cell.set_symbol("▀").set_fg(t).set_bg(b);
                }
                (Some(t), None) => {
                    cell.set_symbol("▀").set_fg(t).set_bg(Color::Reset);
                }
                (None, Some(b)) => {
                    cell.set_symbol("▄").set_fg(b).set_bg(Color::Reset);
                }
                (None, None) => {
                    cell.set_symbol(" ").set_bg(Color::Reset);
                }
            }
        }
    }
}

fn draw_status(f: &mut Frame, app: &App, area: Rect) {
    if let Some(prompt) = &app.prompt {
        let line = Line::from(vec![
            Span::styled(format!(" {} ", prompt.label()), Style::new().fg(Color::Black).bg(MARK).add_modifier(Modifier::BOLD)),
            Span::raw(" "),
            Span::raw(prompt.input.clone()),
            Span::styled("█", Style::new().fg(ACCENT)),
        ]);
        f.render_widget(Paragraph::new(line), area);
        return;
    }

    let left = if let Some(msg) = &app.msg {
        let color = if msg.error { Color::Red } else { EXEC };
        Line::from(Span::styled(format!(" {}", msg.text), Style::new().fg(color)))
    } else if let Some(e) = app.current() {
        let mut spans = vec![
            Span::styled(format!(" {}", xfs::perm_string(e)), Style::new().fg(MUTED)),
            Span::raw("  "),
            Span::raw(if e.is_dir { "-".into() } else { xfs::human_size(e.size) }),
            Span::raw("  "),
            Span::styled(e.modified.map(xfs::format_time).unwrap_or_default(), Style::new().fg(MUTED)),
        ];
        if e.is_link
            && let Ok(target) = std::fs::read_link(&e.path)
        {
            spans.push(Span::styled(format!("  → {}", target.display()), Style::new().fg(LINK)));
        }
        Line::from(spans)
    } else {
        Line::default()
    };
    f.render_widget(Paragraph::new(left), area);

    let mut right = Vec::new();
    if !app.marks.is_empty() {
        right.push(Span::styled(format!("{} marked  ", app.marks.len()), Style::new().fg(MARK)));
    }
    if let Some((items, op)) = &app.clip {
        let verb = if *op == ClipOp::Copy { "copy" } else { "move" };
        right.push(Span::styled(format!("{} to {verb}  ", items.len()), Style::new().fg(MARK)));
    }
    if app.hidden {
        right.push(Span::styled("hidden  ", Style::new().fg(MUTED)));
    }
    right.push(Span::styled(format!("sort {}  ", app.sort.label()), Style::new().fg(MUTED)));
    right.push("? help ".fg(ACCENT));
    f.render_widget(Paragraph::new(Line::from(right)).alignment(Alignment::Right), area);
}

pub const HELP: [(&str, &str); 24] = [
    ("j k ↑ ↓", "move"),
    ("h ← ⌫", "parent folder, or close in tree"),
    ("l →", "enter folder, or open in tree"),
    ("Enter", "open: folder, editor, or app"),
    ("g G", "top, bottom"),
    ("^d ^u", "half page down, up"),
    ("J K", "scroll preview"),
    ("/", "filter, Esc clears"),
    ("space", "mark and move down"),
    ("v", "invert marks"),
    ("y x p", "copy, cut, paste"),
    ("d", "delete (asks first)"),
    ("r", "rename"),
    ("a", "new file, or folder/"),
    ("e", "edit in $EDITOR"),
    ("o", "open with system app"),
    (".", "show hidden files"),
    ("s", "sort: name, size, modified"),
    ("~", "home"),
    ("m", "switch KITTY and TUI mode"),
    ("t", "tree or columns view"),
    ("+ - 0", "zoom in, out, reset"),
    ("R", "reload"),
    ("q", "quit"),
];

fn draw_help(f: &mut Frame) {
    let area = f.area();
    let w = 46.min(area.width);
    let h = (HELP.len() as u16 + 2).min(area.height);
    let popup = Rect::new(area.x + (area.width - w) / 2, area.y + (area.height - h) / 2, w, h);
    let lines: Vec<Line> = HELP
        .iter()
        .map(|(k, d)| Line::from(vec![Span::styled(format!(" {k:<10}"), Style::new().fg(MARK).add_modifier(Modifier::BOLD)), Span::raw(*d)]))
        .collect();
    f.render_widget(Clear, popup);
    f.render_widget(Paragraph::new(lines).block(card("keys".into(), true)), popup);
}
