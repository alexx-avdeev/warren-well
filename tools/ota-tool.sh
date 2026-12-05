#!/bin/sh
# Run the host-side OTA release tool from the repo root, e.g.
#   tools/ota-tool.sh sign app.bin -o dist/warren-well-tank-0.2.0.wwota
# The repo's .cargo/config.toml targets the ESP32-C6 and builds core/alloc
# from source, so build the tool for the host explicitly.
set -e
cd "$(dirname "$0")/.."
HOST=$(rustc -vV | sed -n 's/^host: //p')
exec cargo run -q --release --manifest-path tools/ota-tool/Cargo.toml --target "$HOST" \
  --config 'unstable.build-std=["std","panic_abort"]' -- "$@"
