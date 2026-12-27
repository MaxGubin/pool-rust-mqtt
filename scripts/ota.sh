#!/usr/bin/env bash
# Builds the firmware, puts the image on the LAN firmware server and offers it to the controller
# over MQTT (retained on pool/ota/available). Home Assistant then shows "Update available" on the
# Pool Controller's Firmware entity; pressing Install there downloads and installs it.
# See firmware/src/ota.rs, docs/home-assistant-setup.md (3.6) and scripts/README.md.
#
# Usage: scripts/ota.sh [--install] [--no-build] [--with-config]
#   --install   also start the update now (same as Install in Home Assistant) and follow it
#   --no-build  publish the last release build as it is
#   --with-config  put the Wi-Fi and MQTT settings in the image. The controller saves them if it
#               has none yet. Needed once, to update from firmware that had them compiled in.
#
# The image is copied over SSH to the machine running server/ (the MQTT host), so `ssh <that host>`
# must work without a password. The MQTT messages are sent from there too, by the mosquitto
# container, unless mosquitto_pub and mosquitto_sub are installed here.
#
# The broker login comes from .scripts/secret_environment.sh. Optional environment:
#   OTA_SSH       SSH destination to copy the image to (default: the host in MQTT_URL).
#                 Set it to "local" if server/ runs on this machine.
#   OTA_DIR       directory the firmware server serves, on that machine
#                 (default: $POOL_SERVER_DIR/firmware, from server/.env here)
#   OTA_BASE_URL  that directory's URL as the controller sees it
#                 (default: http://<MQTT host>:8070, the `firmware` service in server/docker-compose.yaml)
#
# An image built --with-config contains the Wi-Fi and MQTT passwords. Serve it on the LAN only.
set -euo pipefail

. "$(dirname "$0")/load-secrets.sh"
install=false
build=true
with_config=false
for arg in "$@"; do
  case "$arg" in
    --install) install=true ;;
    --no-build) build=false ;;
    --with-config) with_config=true ;;
    *) echo "unknown option: $arg" >&2; exit 2 ;;
  esac
done

if $with_config && ! $build; then
  echo "--with-config needs a build; leave out --no-build" >&2
  exit 2
fi

: "${MQTT_URL:?set MQTT_URL in $SECRETS_FILE}"
: "${MQTT_USER:?set MQTT_USER in $SECRETS_FILE}"
: "${MQTT_PW:?set MQTT_PW in $SECRETS_FILE}"

# mqtt://host[:port]
hostport="${MQTT_URL#*://}"
mqtt_host="${hostport%%:*}"
mqtt_port=1883
[[ "$hostport" == *:* ]] && mqtt_port="${hostport##*:}"
if [[ "$MQTT_URL" == mqtts://* ]]; then
  echo "mqtts:// isn't supported by this script; publish pool/ota/available by hand" >&2
  exit 1
fi

if [[ -z "${OTA_DIR:-}" ]]; then
  env_file="$REPO_ROOT/server/.env"
  [[ -f "$env_file" ]] && POOL_SERVER_DIR="$(set -a; . "$env_file"; echo "${POOL_SERVER_DIR:-}")"
  : "${POOL_SERVER_DIR:?set OTA_DIR, or POOL_SERVER_DIR in server/.env}"
  OTA_DIR="$POOL_SERVER_DIR/firmware"
fi
OTA_BASE_URL="${OTA_BASE_URL:-http://$mqtt_host:8070}"
OTA_SSH="${OTA_SSH:-$mqtt_host}"

# Runs a bash script (stdin is passed on) where the firmware server is. Usage: on_server SCRIPT ARG...
on_server() {
  if [[ "$OTA_SSH" == local ]]; then
    bash -c "$1" _ "${@:2}"
  else
    ssh -o BatchMode=yes -o ConnectTimeout=10 "$OTA_SSH" "bash -c $(printf '%q ' "$1" _ "${@:2}")"
  fi
}
# Check before the build, which takes a while.
if ! on_server 'mkdir -p "$1" && test -w "$1"' "$OTA_DIR" </dev/null; then
  echo "Can't write to $OTA_DIR on $OTA_SSH. Does \`ssh $OTA_SSH\` work without a password?" >&2
  exit 1
fi

# mosquitto_pub / mosquitto_sub from this machine, or else in the broker's container.
mqtt() {
  local tool="$1"
  shift
  if command -v "$tool" >/dev/null; then
    "$tool" -h "$mqtt_host" -p "$mqtt_port" -u "$MQTT_USER" -P "$MQTT_PW" "$@"
  else
    on_server 'docker exec mosquitto "$@"' \
      "$tool" -h localhost -u "$MQTT_USER" -P "$MQTT_PW" "$@" </dev/null
  fi
}

cd "$REPO_ROOT/firmware"
profile_dir=target/riscv32imac-esp-espidf/release
if $build; then
  # In a subshell: the MQTT login is still needed below.
  ($with_config || drop_config; cargo build --release)
fi
version="$(cat "$profile_dir/firmware-version.txt")"
image="$(mktemp)"
trap 'rm -f "$image"' EXIT
espflash save-image --chip esp32c6 --partition-table partitions.csv \
  "$profile_dir/pool-controller" "$image" >/dev/null
sha256="$(sha256sum "$image" | cut -d' ' -f1)"
name="pool-controller-${sha256:0:16}.bin"

# Copy, check and only then give it its final name. Keep the five newest images.
on_server 'set -euo pipefail
  cd "$1"
  trap "rm -f .upload.$$" EXIT
  cat > ".upload.$$"
  [[ "$(sha256sum < ".upload.$$" | cut -d" " -f1)" == "$3" ]] || { echo "The image was damaged while copying" >&2; exit 1; }
  chmod 644 ".upload.$$"
  mv ".upload.$$" "$2"
  ls -1t pool-controller-*.bin | tail -n +6 | xargs -r rm -f' "$OTA_DIR" "$name" "$sha256" < "$image"
url="$OTA_BASE_URL/$name"

if ! curl -sfI "$url" >/dev/null; then
  echo "Can't fetch $url. Is the firmware server running there? (cd server && docker compose up -d firmware)" >&2
  exit 1
fi

payload="{\"version\":\"$version\",\"url\":\"$url\",\"sha256\":\"$sha256\"}"
mqtt mosquitto_pub -r -q 1 -t pool/ota/available -m "$payload"
echo "Offered $version ($(stat -c %s "$image") bytes) at $url"

if ! $install; then
  echo "Install it from Home Assistant (Pool Controller > Firmware), or run again with --install."
  exit 0
fi

mqtt mosquitto_pub -q 1 -t pool/ota/install -m install
echo "Install requested; following pool/ota/state (Ctrl-C to stop watching)..."
# Done when the controller comes back reporting the new version.
bash -c '
  while IFS= read -r line; do
    echo "$line"
    [[ "$line" == *"\"installed_version\":\"$1\""* ]] && exit 0
  done
  exit 1
' _ "$version" < <(mqtt mosquitto_sub -W 600 -t pool/ota/state) \
  && echo "Controller is running $version." \
  || { echo "No confirmation within 10 minutes; check pool/ota/state." >&2; exit 1; }
