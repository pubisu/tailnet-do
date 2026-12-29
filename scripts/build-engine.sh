#!/bin/sh
# Build the engine to src/engine/. Needs rustup; the rest is downloaded, such as
# Emscripten, which Cloudflare's worker-build brings along.
# Usage: scripts/build-engine.sh [output directory] [cargo arguments]
set -eu
cd "$(dirname "$0")/.."
root=$PWD
version=0.10.0 # of worker-build; the worker crate in rust/Cargo.toml has the same
out=${1:-src/engine}
[ $# -eq 0 ] || shift

tools=$root/rust/target/tools
if [ "$("$tools/bin/worker-build" --version 2>/dev/null)" != "$version" ]; then
  cargo +stable install --quiet --locked --root "$tools" "worker-build@$version"
fi

build=$root/rust/target/worker
(cd rust && "$tools/bin/worker-build" --emscripten --release --out-dir "$build" . --locked "$@")

# The rest of what worker-build writes is for a Worker that is all Rust.
rm -rf "$out"
mkdir -p "$out"
cp -R "$build/index_bg.js" "$build/index_bg.wasm" "$build/snippets" "$out"
echo "$out/index_bg.wasm: $(($(wc -c <"$out/index_bg.wasm"))) bytes"
