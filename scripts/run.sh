#!/usr/bin/env bash
# Builds the firmware and flashes it over USB (via firmware/flash.sh), then opens the serial monitor.
#
# Usage: scripts/run.sh [--erase] [--with-config] [extra espflash flash options]
#   --erase  erase the whole flash first. Needed once when the partition layout changes
#            (e.g. the first flash with OTA support); also clears NVS, where the settings are.
#   --with-config  put the Wi-Fi and MQTT settings from .scripts/secret_environment.sh in the image.
#            The controller saves them if it has none yet. Without them, a controller with no
#            settings opens its setup page (see scripts/README.md).
set -euo pipefail
. "$(dirname "$0")/load-secrets.sh"

# Same as sdkconfig.defaults; kept from the original run script.
export CONFIG_ESPTOOLPY_FLASHSIZE_4MB=y

erase=false
with_config=false
while true; do
  case "${1:-}" in
    --erase) erase=true ;;
    --with-config) with_config=true ;;
    *) break ;;
  esac
  shift
done
$with_config || drop_config

cd "$REPO_ROOT/firmware"
if $erase; then
  espflash erase-flash --chip esp32c6
fi
exec cargo run --release --bin pool-controller -- "$@"
