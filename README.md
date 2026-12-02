# tfx: terminal file explorer

A three-column file explorer for the terminal, written in Rust.

```
 ~/Project/terminal-files/src/app.rs                                    KITTY
╭ Project ──╮╭ src ─────────────────╮╭ app.rs ─────────────────────────────╮
│ chartos/  ││ app.rs        19.8 K ││   1 //! Explorer state and input ... │
│ markdown… ││ diacritics.rs  4.1 K ││   2                                  │
│ terminal… ││ fs.rs          8.0 K ││   3 use std::collections::{...}      │
╰───────────╯╰──────────── 1/7 ────╯╰────────────── Rust · 560 lines ────╯
 -rw-r--r--  19.8 K  2026-12-02 06:30                      sort name  ? help
```

## Two views

| View | Layout |
|---|---|
| columns (default) | parent, current folder and preview side by side, like the macOS column view |
| tree (`t`) | one expandable tree beside the preview; `l` opens a folder in place, `h` closes it |

## Two display modes

| Mode | What it draws | Needs |
|---|---|---|
| `KITTY` | the whole explorer in pixels: system fonts (SF Pro, SF Mono, CJK fallback), vector file and folder icons, rounded cards and selection, key-cap help, full resolution image previews, code at real line height | kitty, Ghostty, Rex, or another terminal with kitty Unicode placeholders |
| `TUI` | text cells with true color; images as half blocks (two pixels per cell) | any 24-bit color terminal |

`--mode auto` (the default) asks the terminal whether it answers the kitty graphics
query and picks `KITTY` when it does. Press `m` to switch at any time.

In `KITTY` mode each frame is cut into tiles one cell row high. Only tiles whose pixels
changed are uploaded, and they are drawn with Unicode placeholder cells (`U+10EEEE`), so
moving the selection sends the rows that changed plus the new preview, never the whole
screen. Rows stay on the cell grid, so the mouse works the same in both modes.

## Install

```sh
cargo install --path .
```

## Use

```sh
tfx [--mode auto|kitty|tui] [--hidden] [--choosedir FILE] [path]
```

Change the shell's folder on exit:

```sh
t() { local f; f=$(mktemp); tfx --choosedir "$f" "$@"; cd "$(cat "$f")"; rm -f "$f"; }
```

## Keys

| Key | Action |
|---|---|
| `j` `k` `↑` `↓` | move |
| `h` `←` `⌫` | parent folder; in the tree, close a folder or go to its parent |
| `l` `→` | enter folder; in the tree, open a folder |
| `Enter` | open: folder, `$EDITOR` for text, system app otherwise |
| `g` `G` | top, bottom |
| `Ctrl-d` `Ctrl-u` | half page down, up |
| `J` `K` | scroll preview |
| `/` | filter, `Esc` clears |
| `space` | mark and move down |
| `v` | invert marks |
| `y` `x` `p` | copy, cut, paste (marked items, or the selected one) |
| `d` | delete, asks first |
| `r` | rename |
| `a` | new file; end the name with `/` for a folder |
| `e` | edit in `$VISUAL` or `$EDITOR` |
| `o` | open with the system app |
| `.` | show hidden files |
| `s` | sort by name, size, modified |
| `~` | home |
| `m` | switch `KITTY` and `TUI` |
| `t` | switch the columns view and the tree view |
| `+` `-` `0` | zoom in, out, reset (`KITTY` mode) |
| `R` | reload |
| `?` | help |
| `q` | quit |

Mouse: wheel scrolls the list or the preview, click selects, double click opens, clicking
the parent column goes up.

## Environment

| Variable | Effect |
|---|---|
| `TFX_KITTY_TRANSFER=file` | upload images through temporary files instead of the pty (local terminals only) |
| `TFX_CELL_SIZE=WxH` | cell size in pixels, for terminals that report none or a wrong one |
| `TFX_FONT`, `TFX_MONO_FONT` | font files for `KITTY` mode |
| `TFX_ZOOM=1.5` | starting zoom in `KITTY` mode, 0.8 to 2.5 (default 1.25) |
| `TFX_FRAME_DUMP=file.png` | save each `KITTY` frame as a PNG |
