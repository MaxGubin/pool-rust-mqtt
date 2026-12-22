#!/usr/bin/env bash
# Runs the checks: host crate tests and clippy (pentair, pentair-sniff, pentair-sim), then a
# clippy build of the firmware.
#
# Usage: scripts/test.sh [--host-only]
#   --host-only  skip the firmware (it needs the ESP toolchain and .scripts/secret_environment.sh)
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"

cd "$root"
echo "== host: tests"
cargo test --workspace
echo "== host: clippy"
cargo clippy --workspace --all-targets -- -D warnings

[[ "${1:-}" == "--host-only" ]] && exit 0

# The firmware compiles the Wi-Fi and MQTT settings in.
. "$root/scripts/load-secrets.sh"
echo "== firmware: clippy"
cd "$root/firmware"
cargo clippy --release
