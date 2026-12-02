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

## Two display modes

| Mode | Images | Needs |
|---|---|---|
| `KITTY` | real pixels through the kitty graphics protocol, scaled 1:1 onto the cell grid | kitty, Ghostty, Rex, or another terminal with kitty Unicode placeholders |
| `TUI` | true color half blocks (two pixels per cell) | any 24-bit color terminal |

`--mode auto` (the default) asks the terminal whether it answers the kitty graphics
query and picks `KITTY` when it does. Press `m` to switch at any time.

Images are uploaded once, then drawn with Unicode placeholder cells (`U+10EEEE`), so the
terminal treats them as text: scrolling, popups and redraws send no image data again.
That keeps remote sessions (SSH, Tailscale) light.

Text files get syntax highlighting (syntect), folders show their contents, and binary
files show their type and size.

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
| `h` `←` `⌫` | parent folder |
| `l` `→` | enter folder |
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
| `R` | reload |
| `?` | help |
| `q` | quit |

Mouse: wheel scrolls the list or the preview, click selects, double click opens, clicking
the parent column goes up.

## Environment

| Variable | Effect |
|---|---|
| `TFX_KITTY_TRANSFER=file` | upload images through temporary files instead of the pty (local terminals only) |
