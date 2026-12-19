#!/usr/bin/env bash
# Record the site's guided demo (public/demo.mp4, demo.webm, demo-poster.webp,
# demo-steps.json)
# in Charm's VHS image, so no local browser or tmux setup is involved:
#   1. build a static ttree for the container,
#   2. generate demo.tape and the caption filter from make-demo.py's steps,
#   3. record and caption in the container (demo-setup.sh).
# Needs docker. Re-run after any change to what ttree draws.
set -euo pipefail
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WORK="$(mktemp -d -t ttree-demo-XXXXXX)"
trap 'rm -rf "$WORK"' EXIT

echo "==> Building a static ttree..."
docker run --rm -v "$REPO:/src:ro" -v "$WORK:/out" -e CARGO_TARGET_DIR=/tmp/t rust:1.94 bash -c '
  apt-get update -qq >/dev/null && apt-get install -y -qq musl-tools >/dev/null 2>&1
  rustup target add x86_64-unknown-linux-musl >/dev/null 2>&1
  cd /src && cargo build -q --release --locked --target x86_64-unknown-linux-musl
  cp /tmp/t/x86_64-unknown-linux-musl/release/ttree /out/ttree'

echo "==> Writing the tape..."
python3 -I "$REPO/demo/make-demo.py" "$WORK/demo.tape" "$WORK/captions.json"
# The filter names its text files by their path inside the container.
sed -i "s|$WORK|/work|g" "$WORK/captions.ffscript"

echo "==> Recording..."
docker run --rm -v "$REPO:/src:ro" -v "$WORK:/work" --entrypoint bash \
  ghcr.io/charmbracelet/vhs:latest /src/demo/demo-setup.sh

cp "$WORK/demo.mp4" "$WORK/demo.webm" "$REPO/public/"
cp "$WORK/poster.webp" "$REPO/public/demo-poster.webp"
# Where each step starts, for the cuts and names on the site's timeline.
cp "$WORK/captions.json" "$REPO/public/demo-steps.json"
echo "Done -> public/demo.mp4, public/demo.webm, public/demo-poster.webp"
