#!/bin/sh
# Install tfx, the terminal file explorer.
#
#   curl -fsSL https://raw.githubusercontent.com/feryadialoi/terminal-files/main/install.sh | sh
#
# Downloads the latest prebuilt binary for this machine and checks its SHA-256 sum. With
# --build, or on a machine with no prebuilt binary, it downloads the source archive of main
# (no git clone) and builds it with cargo.

set -eu

REPO="https://github.com/feryadialoi/terminal-files"
DIR="${TFX_INSTALL_DIR:-$HOME/.local/bin}"
BUILD=0

usage() {
    cat <<'USAGE'
Install tfx, the terminal file explorer.

  curl -fsSL https://raw.githubusercontent.com/feryadialoi/terminal-files/main/install.sh | sh
  curl -fsSL .../install.sh | sh -s -- --build        build main from source with cargo
  curl -fsSL .../install.sh | sh -s -- --dir DIR      install into DIR (default ~/.local/bin)

TFX_INSTALL_DIR sets the folder too.
USAGE
}

while [ $# -gt 0 ]; do
    case "$1" in
        --build) BUILD=1 ;;
        --dir) shift; DIR="${1:?--dir needs a folder}" ;;
        -h|--help) usage; exit 0 ;;
        *) echo "tfx install: unknown option $1" >&2; exit 2 ;;
    esac
    shift
done

say() { printf '%s\n' "$*"; }
die() { printf 'tfx install: %s\n' "$*" >&2; exit 1; }

command -v curl >/dev/null 2>&1 || die "curl is needed"
command -v tar >/dev/null 2>&1 || die "tar is needed"

# The release target of this machine, or nothing when no binary is built for it.
target() {
    case "$(uname -s)-$(uname -m)" in
        Darwin-arm64) echo aarch64-apple-darwin ;;
        Darwin-x86_64) echo x86_64-apple-darwin ;;
        Linux-x86_64) echo x86_64-unknown-linux-musl ;;
        Linux-aarch64|Linux-arm64) echo aarch64-unknown-linux-musl ;;
    esac
}

sha256() {
    if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1
}

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT INT TERM

# Puts the file $1 at $DIR/tfx through a rename, so a running tfx keeps its old file.
place() {
    mkdir -p "$DIR"
    cp "$1" "$DIR/tfx.new" && chmod 755 "$DIR/tfx.new" && mv -f "$DIR/tfx.new" "$DIR/tfx"
}

# The latest release's binary, checked against its sum. Fails, changing nothing, when
# there is none for this machine or it does not match.
download() {
    t=$(target)
    [ -n "$t" ] || { say "no prebuilt binary for $(uname -s) $(uname -m)"; return 1; }
    url="$REPO/releases/latest/download/tfx-$t.tar.gz"
    say "downloading $url"
    if ! curl -fsSL "$url" -o "$TMP/tfx.tar.gz" || ! curl -fsSL "$url.sha256" -o "$TMP/sum"; then
        say "download failed"
        return 1
    fi
    [ "$(sha256 "$TMP/tfx.tar.gz")" = "$(cut -d' ' -f1 < "$TMP/sum")" ] || { say "checksum mismatch, not installing it"; return 1; }
    tar -xzf "$TMP/tfx.tar.gz" -C "$TMP"
    place "$TMP/tfx"
}

# Builds main from its source archive (a tarball, not a git clone).
build() {
    command -v cargo >/dev/null 2>&1 || die "cargo is needed to build: install Rust from https://rustup.rs"
    url="$REPO/archive/refs/heads/main.tar.gz"
    say "downloading $url"
    curl -fsSL "$url" -o "$TMP/src.tar.gz" || die "download failed"
    mkdir -p "$TMP/src"
    tar -xzf "$TMP/src.tar.gz" -C "$TMP/src" --strip-components 1
    say "building"
    CARGO_INCREMENTAL=0 cargo build --locked --release --manifest-path "$TMP/src/Cargo.toml" --target-dir "$TMP/target"
    place "$TMP/target/release/tfx"
}

if [ "$BUILD" = 1 ]; then
    build
elif ! download; then
    say "building from source instead"
    build
fi

say "installed $DIR/tfx ($("$DIR/tfx" --version))"
case ":$PATH:" in
    *":$DIR:"*) ;;
    *) say "note: $DIR is not on PATH; add it, for example: export PATH=\"$DIR:\$PATH\"" ;;
esac
