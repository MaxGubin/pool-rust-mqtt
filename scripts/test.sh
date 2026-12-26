#!/usr/bin/env bash
# Runs the checks: host crate tests and clippy (pentair, provisioning, pentair-sniff, pentair-sim), then a
# clippy build of the firmware.
#
# Usage: scripts/test.sh [--host-only]
#   --host-only  skip the firmware (it needs the ESP toolchain)
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"

cd "$root"
echo "== host: tests"
cargo test --workspace
echo "== host: clippy"
cargo clippy --workspace --all-targets -- -D warnings

[[ "${1:-}" == "--host-only" ]] && exit 0

echo "== firmware: clippy"
cd "$root/firmware"
cargo clippy --release
