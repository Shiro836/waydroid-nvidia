#!/usr/bin/env bash
# build/nvpresent-sidecar/build.sh [SRCDIR] [TARGET_DIR]
# Build the host Wayland proxy / SGSR 1 upscaler / frame-generation sidecar (zero crates.io deps).
set -euo pipefail
REPO="${REPO:-$(cd "$(dirname "$0")/../.." && pwd)}"
SRCDIR="${1:-$REPO/src/nvpresent-sidecar}"
TARGET_DIR="${2:-$SRCDIR/target}"

cargo build --manifest-path "$SRCDIR/Cargo.toml" --target-dir "$TARGET_DIR" --release --offline --bin nvpresent-sidecar
echo "  -> $TARGET_DIR/release/nvpresent-sidecar"
