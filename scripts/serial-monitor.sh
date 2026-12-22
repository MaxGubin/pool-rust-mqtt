#!/usr/bin/env bash
# Prints raw bytes from a serial port, e.g. a USB-RS485 adapter or a board's UART.
# For the ESP32's own log, `espflash monitor` (or scripts/run.sh) is usually better.
#
# Usage: scripts/serial-monitor.sh [PORT] [BAUD]   (default: /dev/ttyUSB0 115200;
#        the Pentair bus itself runs at 9600)
set -euo pipefail
port="${1:-/dev/ttyUSB0}"
baud="${2:-115200}"
stty -F "$port" "$baud" raw -echo
exec cat "$port"
