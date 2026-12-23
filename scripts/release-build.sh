#!/bin/bash
# Build the four downloads that install.sh fetches, plus their checksums, into <out>.
#
#   ZIG=/path/to/zig scripts/release-build.sh <out>
#
# Runs on an Apple Silicon Mac. Linux builds are static (musl), so one file runs on any distro;
# zig is only their C compiler and linker. Needs:
#   rustup target add x86_64-apple-darwin x86_64-unknown-linux-musl aarch64-unknown-linux-musl
set -euo pipefail
cd "$(dirname "$0")/.."
OUT=${1:?usage: release-build.sh <out>}
ZIG=${ZIG:-$(command -v zig)}
TARGET_DIR=${CARGO_TARGET_DIR:-target}
mkdir -p "$OUT"
OUT=$(cd "$OUT" && pwd)
TOOLS=$(mktemp -d)
trap 'rm -rf "$TOOLS"' EXIT

for arch in x86_64 aarch64; do
  # cc-rs passes the Rust target name, which zig does not know.
  cat > "$TOOLS/cc-$arch" <<CC
#!/bin/bash
args=()
for a in "\$@"; do case "\$a" in --target=*) ;; *) args+=("\$a") ;; esac; done
exec "$ZIG" cc -target $arch-linux-musl "\${args[@]}"
CC
  upper=$(echo $arch | tr a-z A-Z)
  export "CC_${arch}_unknown_linux_musl=$TOOLS/cc-$arch"
  export "AR_${arch}_unknown_linux_musl=$TOOLS/ar"
  export "CARGO_TARGET_${upper}_UNKNOWN_LINUX_MUSL_LINKER=$TOOLS/cc-$arch"
  # zig brings its own C runtime start files; Rust's would collide with them.
  export "CARGO_TARGET_${upper}_UNKNOWN_LINUX_MUSL_RUSTFLAGS=-C link-self-contained=no"
done
printf '#!/bin/sh\nexec "%s" ar "$@"\n' "$ZIG" > "$TOOLS/ar"
chmod +x "$TOOLS"/*

TARGETS="aarch64-apple-darwin x86_64-apple-darwin x86_64-unknown-linux-musl aarch64-unknown-linux-musl"
cargo build --release --locked --features web $(printf -- '--target %s ' $TARGETS)
for t in $TARGETS; do
  tar -czf "$OUT/mars-$t.tar.gz" -C "$TARGET_DIR/$t/release" mars
done
(cd "$OUT" && shasum -a 256 mars-*.tar.gz > SHA256SUMS && cat SHA256SUMS)
