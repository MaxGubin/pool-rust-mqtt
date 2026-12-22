#!/usr/bin/env bash
# Builds the firmware and flashes it over USB (via firmware/flash.sh), then opens the serial monitor.
#
# Usage: scripts/run.sh [--erase] [extra espflash flash options]
#   --erase  erase the whole flash first. Needed once when the partition layout changes
#            (e.g. the first flash with OTA support); also clears NVS.
set -euo pipefail
. "$(dirname "$0")/load-secrets.sh"

# Same as sdkconfig.defaults; kept from the original run script.
export CONFIG_ESPTOOLPY_FLASHSIZE_4MB=y

cd "$REPO_ROOT/firmware"
if [[ "${1:-}" == "--erase" ]]; then
  shift
  espflash erase-flash --chip esp32c6
fi
exec cargo run --release --bin pool-controller -- "$@"
