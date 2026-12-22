#!/usr/bin/env bash
# Cargo runner (see .cargo/config.toml): flashes over USB with the bootloader esp-idf-sys built
# (it has OTA rollback enabled; espflash's bundled one doesn't) and the OTA partition table.
#
# The app always goes to ota_0, and otadata is erased so the bootloader boots it. Without that,
# a board that last booted ota_1 after an OTA update would keep running the old image.
#
# The first flash after switching to the OTA layout also needs: espflash erase-flash
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
elf="$1"
shift
dir="$(dirname "$elf")"
exec espflash flash --chip esp32c6 \
  --bootloader "$dir/bootloader.bin" \
  --partition-table "$here/partitions.csv" \
  --target-app-partition ota_0 \
  --erase-parts otadata \
  --monitor "$@" "$elf"
