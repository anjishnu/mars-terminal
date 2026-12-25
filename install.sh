#!/bin/sh
# Mars installer for macOS and any Linux distro:
#   curl -fsSL https://mars-terminal.com/install.sh | sh
# `mars ssh` also drops this file at ~/.mars/install.sh on hosts it connects to.
#
# It downloads the ready-made `mars` for this machine from the latest GitHub release and checks it
# against that release's checksums. Where there is none, or it does not run, it compiles Mars:
#   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
#   cargo install mars-terminal --features web --locked
# Either way the build has Rover's bridge in it, which `mars pair` needs.
#
# Design points:
#   - This shell installer is Unix-only. Native Windows is supported, but uses
#     rustup + the MSVC build tools from PowerShell (see README.md).
#   - A distro-packaged cargo (e.g. Ubuntu's 1.75) is too old (needs >= 1.85 /
#     edition2024): detected; rustup is installed instead. Never `apt install cargo`.
#   - Minimal images lack a C linker; cargo fails mid-build with a confusing
#     error. Preflighted here with the exact per-distro fix line.
#   - `--locked` builds with the crate's shipped lockfile — the same dependency
#     versions on every machine (the "consistent build" guarantee).
set -eu
ORIGINAL_PATH=$PATH

MSRV_MINOR=85                 # Mars needs Rust >= 1.85
CRATE=mars-terminal           # crates.io package name (the binary is `mars`)
RELEASE=https://github.com/anjishnu/mars-terminal/releases/latest/download

say() { printf '\033[1m[mars-install]\033[0m %s\n' "$1"; }
die() { printf '\033[1;31m[mars-install]\033[0m %s\n' "$1" >&2; exit 1; }

# ── 0. Platform gate ─────────────────────────────────────────────────────────
OS=$(uname -s 2>/dev/null || echo unknown)
case "$OS" in
  MINGW*|MSYS*|CYGWIN*|Windows*)
    die "install.sh configures Unix hosts and is not the native Windows installer.
  Mars supports Windows; from PowerShell, install rustup's MSVC toolchain and
  Visual Studio Build Tools, then run:
    cargo install mars-terminal --locked
  See README.md for the Windows prerequisites."
    ;;
  Linux|Darwin) : ;;
  *) say "unrecognized OS '$OS' — proceeding as unix; expect the unexpected." ;;
esac

# ── 1. A fetcher ─────────────────────────────────────────────────────────────
# Package-manager detection, used only to print EXACT fix commands (never sudo here).
pkg_hint() { # $1 = what to install per manager: "<apt> | <dnf> | <pacman> | <zypper> | <apk>"
  if   command -v apt-get >/dev/null 2>&1; then echo "sudo apt-get update && sudo apt-get install -y $1"
  elif command -v dnf     >/dev/null 2>&1; then echo "sudo dnf install -y $2"
  elif command -v yum     >/dev/null 2>&1; then echo "sudo yum install -y $2"
  elif command -v pacman  >/dev/null 2>&1; then echo "sudo pacman -S --noconfirm $3"
  elif command -v zypper  >/dev/null 2>&1; then echo "sudo zypper install -y $2"
  elif command -v apk     >/dev/null 2>&1; then echo "sudo apk add $4"
  else echo "install '$1' with your distro's package manager"
  fi
}

FETCH=""
if command -v curl >/dev/null 2>&1; then FETCH="curl --proto '=https' --tlsv1.2 -sSfL"
elif command -v wget >/dev/null 2>&1; then FETCH="wget -qO-"
else
  die "need curl or wget to download Mars. Fix:
    $(pkg_hint curl curl curl curl)"
fi

# ── 2. The ready-made binary ─────────────────────────────────────────────────
target() {
  arch=$(uname -m)
  # A shell running under Rosetta says x86_64 on Apple Silicon.
  [ "$OS" = Darwin ] && [ "$(sysctl -n hw.optional.arm64 2>/dev/null)" = 1 ] && arch=arm64
  case "$OS/$arch" in
    Darwin/arm64)               echo aarch64-apple-darwin ;;
    Darwin/x86_64)              echo x86_64-apple-darwin ;;
    Linux/x86_64)               echo x86_64-unknown-linux-musl ;;
    Linux/aarch64|Linux/arm64)  echo aarch64-unknown-linux-musl ;;
    *) return 1 ;;
  esac
}

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1
}

# Any failure returns 1 and leaves an installed Mars as it was.
prebuilt() {
  t=$(target) || return 1
  file=mars-$t.tar.gz
  tmp=$(mktemp -d) || return 1
  trap 'rm -rf "$tmp"' EXIT
  say "downloading Mars for $t…"
  eval "$FETCH $RELEASE/SHA256SUMS" > "$tmp/sums" 2>/dev/null \
    && eval "$FETCH $RELEASE/$file" > "$tmp/$file" 2>/dev/null || return 1
  want=$(awk -v f="$file" '$2 == f { print $1 }' "$tmp/sums")
  if [ -z "$want" ] || [ "$(sha256 "$tmp/$file")" != "$want" ]; then
    say "the download does not match its checksum — not using it."
    return 1
  fi
  tar -xzf "$tmp/$file" -C "$tmp" && "$tmp/mars" --version >/dev/null 2>&1 || return 1
  # Over the copy cargo installed, if there is one: a second `mars` on PATH would hide the first.
  dir="$HOME/.local/bin"
  [ -x "$HOME/.cargo/bin/mars" ] && dir="$HOME/.cargo/bin"
  # Moved into place, never written over: a running session still has the old file open.
  mkdir -p "$dir" && cp "$tmp/mars" "$dir/.mars-new" && mv -f "$dir/.mars-new" "$dir/mars" || return 1
}

# ── 3. Or compile it ─────────────────────────────────────────────────────────
from_source() {
dir="$HOME/.cargo/bin"
if [ "$OS" = Darwin ]; then
  # A Mac always has a `cc`; without Apple's tools it is a placeholder that only offers to install them.
  xcode-select -p >/dev/null 2>&1 || die "Apple's command line tools are missing — Rust needs them to link binaries. Fix:
    xcode-select --install
  then re-run this script."
elif ! command -v cc >/dev/null 2>&1 && ! command -v gcc >/dev/null 2>&1 \
   && ! command -v clang >/dev/null 2>&1; then
  # Without a linker, cargo fails MID-BUILD with a cryptic error — stop now, clearly.
  die "no C linker (cc/gcc/clang) — Rust needs one to link binaries. Fix:
    $(pkg_hint build-essential gcc gcc build-base)
  then re-run this script."
fi

# ── Rust toolchain (rustup; never the distro cargo) ──────────────────────
cargo_ok() {
  command -v cargo >/dev/null 2>&1 || return 1
  v=$(cargo --version 2>/dev/null | awk '{print $2}') || return 1
  maj=${v%%.*}; rest=${v#*.}; min=${rest%%.*}
  [ "${maj:-0}" -gt 1 ] 2>/dev/null && return 0
  [ "${maj:-0}" -eq 1 ] 2>/dev/null && [ "${min:-0}" -ge "$MSRV_MINOR" ] 2>/dev/null
}

# rustup's cargo (if present) should win over any distro cargo.
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
export PATH="$HOME/.cargo/bin:$PATH"

if cargo_ok; then
  say "toolchain OK: $(cargo --version)"
else
  if command -v cargo >/dev/null 2>&1; then
    say "found $(cargo --version) — too old (Mars needs Rust >= 1.$MSRV_MINOR). Installing rustup…"
    say "(the distro cargo can stay; rustup's toolchain will take precedence on PATH)"
  else
    say "no Rust toolchain — installing rustup (official installer)…"
  fi
  eval "$FETCH https://sh.rustup.rs" | sh -s -- -y --profile minimal \
    && [ -f "$HOME/.cargo/env" ] || die "rustup installation failed — see output above (network? proxy?)."
  . "$HOME/.cargo/env"
  cargo_ok || die "Rust is still older than 1.$MSRV_MINOR — try: rustup update stable"
fi

# ── Mars ──────────────────────────────────────────────────────────────────
say "installing $CRATE from crates.io (compiles once; a few minutes)…"
cargo install "$CRATE" --features web --locked --force \
  || die "cargo install failed — the full compiler output is above."
}

prebuilt || { say "no ready-made Mars to use here — compiling it instead."; from_source; }

# ── 4. PATH ──────────────────────────────────────────────────────────────────
BIN="$dir/mars"
[ -x "$BIN" ] || die "installed, but $BIN is missing."
say "done → $BIN"
"$BIN" version 2>/dev/null | tail -1 || true
case ":$ORIGINAL_PATH:" in
  *":$dir:"*) : ;;
  *)
    case "${SHELL:-}" in
      */zsh)  rc="${ZDOTDIR:-$HOME}/.zshrc" ;;
      */bash) rc="$HOME/.bashrc" ;;
      *)      rc="$HOME/.profile" ;;
    esac
    line="export PATH=\"$dir:\$PATH\""
    grep -qsF "$line" "$rc" || printf '\n# Mars\n%s\n' "$line" >> "$rc"
    say "added $dir to PATH in $rc. New terminals find mars; in this one, run:
    $line" ;;
esac
export PATH="$dir:$PATH"

# Model setup: the editor works out of the box; summaries, briefings and Ask need a model.
# Choose the integration now — Claude Code (your subscription) or Groq (a free key). Piped
# installs (curl | sh) have no terminal on stdin, so ask on /dev/tty when there is one.
echo
if mars setup --check >/dev/null 2>&1; then
  say "model: already set up — you're all set.  (mars setup --check)"
elif [ -t 1 ] && [ -r /dev/tty ] && [ -z "${MARS_NO_SETUP:-}" ]; then
  say "one more step: choose how Mars reaches a model."
  mars setup < /dev/tty || say "setup did not finish — run it any time:  mars setup"
else
  say "one more step: choose how Mars reaches a model (Claude Code or Groq):  mars setup"
fi

say "start:             mars"
if command -v ngrok >/dev/null 2>&1; then
  say "link your phone:   mars pair"
else
  say "link your phone:   mars pair   (first install ngrok, free: https://ngrok.com/download)"
fi
