#!/usr/bin/env bash
# Logs the bus frames the pool controller doesn't decode (MQTT topic pool/bus/unknown), for
# working out what other devices on the RS-485 bus are saying.
#
# Usage:
#   scripts/bus-unknown-log.sh          follow pool/bus/unknown and append to the daily log
#   scripts/bus-unknown-log.sh --summary [FILE...]
#                                       count frames per pattern (kind, src -> dst, action, reason)
#                                       in FILEs (default: all logs), with first/last time and the
#                                       payloads seen
#
# Each log line is "<receive time> <JSON from the controller>", in
# $LOG_DIR/bus-unknown-YYYY-MM-DD.log, a new file each day. Expect a few MB a day: this bus has
# about 2 unknown frames a second (pump polling, chlorinator, action 109 broadcasts, ...).
#
# The logs are saved on this machine, for development; the broker can be on another one.
# The broker and login come from .scripts/secret_environment.sh (not needed for --summary).
# Optional environment:
#   LOG_DIR                        default: $POOL_SERVER_DIR/logs, from server/.env
#
# To keep it running: nohup scripts/bus-unknown-log.sh >/dev/null 2>&1 &   (or in tmux/screen).
# Uses mosquitto_sub if installed here, otherwise the eclipse-mosquitto Docker image
# (see "MQTT tools" in scripts/README.md).
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
env_file="$here/../server/.env"
TOPIC=pool/bus/unknown

if [[ -z "${LOG_DIR:-}" ]]; then
  [[ -f "$env_file" ]] && POOL_SERVER_DIR="$(set -a; . "$env_file"; echo "${POOL_SERVER_DIR:-}")"
  : "${POOL_SERVER_DIR:?set LOG_DIR, or POOL_SERVER_DIR in server/.env}"
  LOG_DIR="$POOL_SERVER_DIR/logs"
fi

summary() {
  local files=("$@")
  if ((${#files[@]} == 0)); then
    shopt -s nullglob
    files=("$LOG_DIR"/bus-unknown-*.log)
    shopt -u nullglob
  fi
  if ((${#files[@]} == 0)); then
    echo "No logs in $LOG_DIR" >&2
    exit 1
  fi
  # Groups by kind/src/dst/action/reason, busiest first. Lists up to 5 distinct payloads per pattern.
  awk '
    function field(name,   re, s) {
      re = "\"" name "\":(\"[^\"]*\"|[0-9]+|null)"
      if (!match($0, re)) return ""
      s = substr($0, RSTART + length(name) + 3, RLENGTH - length(name) - 3)
      gsub(/"/, "", s)
      return s
    }
    {
      key = sprintf("%-11s %3s -> %-3s  action %-3s  %s", field("kind"), field("src"), field("dst"),
                    field("action"), field("reason"))
      count[key]++
      if (!(key in first)) first[key] = $1
      last[key] = $1
      p = field("payload")
      if (p == "") p = "(empty)"
      if (!((key, p) in seen) && npay[key] < 5) {
        seen[key, p] = 1
        npay[key]++
        pays[key] = pays[key] "\001      " p
      }
      total++
    }
    END {
      printf "%d frames\n\n", total
      # One line per pattern (\001 for line breaks), so sort can order them by count.
      for (k in count) printf "%8d  %s\001    first %s  last %s\001    payloads:%s\n", count[k], k, first[k], last[k], pays[k] | "sort -rn | tr \"\\001\" \"\\n\""
    }
  ' "${files[@]}"
}

if [[ "${1:-}" == "--summary" ]]; then
  shift
  summary "$@"
  exit 0
fi
[[ $# -eq 0 ]] || { echo "unknown option: $1 (see the top of $0)" >&2; exit 2; }

. "$here/load-secrets.sh"
: "${MQTT_URL:?set MQTT_URL in $SECRETS_FILE}"
: "${MQTT_USER:?set MQTT_USER in $SECRETS_FILE}"
: "${MQTT_PW:?set MQTT_PW in $SECRETS_FILE}"
hostport="${MQTT_URL#*://}"
mqtt_host="${hostport%%:*}"
mqtt_port=1883
[[ "$hostport" == *:* ]] && mqtt_port="${hostport##*:}"

sub_args=(-h "$mqtt_host" -p "$mqtt_port" -u "$MQTT_USER" -P "$MQTT_PW" -t "$TOPIC")
if command -v mosquitto_sub >/dev/null; then
  sub=(mosquitto_sub "${sub_args[@]}")
else
  sub=(docker run --rm -i --network host eclipse-mosquitto:2 mosquitto_sub "${sub_args[@]}")
fi

mkdir -p "$LOG_DIR"
echo "Logging $TOPIC to $LOG_DIR/bus-unknown-<date>.log (Ctrl-C to stop)" >&2
# mosquitto_sub reconnects by itself; restart it if it exits anyway (e.g. broker restart).
while true; do
  while IFS= read -r line; do
    printf -v day '%(%Y-%m-%d)T' -1
    printf -v now '%(%Y-%m-%dT%H:%M:%S)T' -1
    printf '%s %s\n' "$now" "$line" >>"$LOG_DIR/bus-unknown-$day.log"
  done < <("${sub[@]}")
  echo "mosquitto_sub exited; reconnecting in 5 s" >&2
  sleep 5
done
