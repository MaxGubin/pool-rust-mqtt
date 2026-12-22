#!/usr/bin/env bash
# First-time setup of the Home Assistant + Mosquitto data directory, then starts the stack.
# Safe to re-run: existing files are never overwritten.
#
# Needs only docker (no sudo): ownership fixes and password hashing run inside the
# eclipse-mosquitto container.
set -euo pipefail
cd "$(dirname "$0")"

if [[ ! -f .env ]]; then
  cp .env.example .env
  echo "Created server/.env from .env.example. Check POOL_SERVER_DIR and TZ, then run this again."
  exit 1
fi
set -a; . ./.env; set +a
: "${POOL_SERVER_DIR:?POOL_SERVER_DIR is not set in server/.env}"

repo_root="$(git rev-parse --show-toplevel 2>/dev/null || pwd)"
case "$(realpath -m "$POOL_SERVER_DIR")/" in
  "$(realpath "$repo_root")"/*) echo "POOL_SERVER_DIR must be outside the git repository"; exit 1 ;;
esac

mkdir -p "$POOL_SERVER_DIR/homeassistant" "$POOL_SERVER_DIR/mosquitto/data" "$POOL_SERVER_DIR/mosquitto/log" \
  "$POOL_SERVER_DIR/firmware"

if [[ ! -e "$POOL_SERVER_DIR/homeassistant/configuration.yaml" ]]; then
  cp homeassistant/configuration.yaml "$POOL_SERVER_DIR/homeassistant/"
  echo "Installed homeassistant/configuration.yaml"
fi

mosq() { docker run --rm -i -v "$POOL_SERVER_DIR/mosquitto:/m" eclipse-mosquitto:2 "$@"; }

if ! mosq test -e /m/passwd; then
  echo "Creating MQTT users (homeassistant: used by HA; pool-controller: used by the ESP32 firmware)."
  create=-c
  for user in homeassistant pool-controller; do
    read -rsp "  password for '$user': " pw; echo
    mosq mosquitto_passwd $create -b /m/passwd "$user" "$pw"
    create=
  done
fi
# Mosquitto runs as uid 1883 and wants the password file private.
mosq sh -c 'chown -R 1883:1883 /m/data /m/log /m/passwd && chmod 0700 /m/passwd'

docker compose up -d
echo
echo "Home Assistant: http://$(hostname -I | awk '{print $1}'):8123   MQTT: port 1883"
