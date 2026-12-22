# Sourced by the other scripts (not run directly). Loads .scripts/secret_environment.sh, which
# holds the Wi-Fi and MQTT passwords and is never committed. Create it from
# scripts/secret_environment.template.sh (see scripts/README.md).
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SECRETS_FILE="$REPO_ROOT/.scripts/secret_environment.sh"
if [[ ! -f "$SECRETS_FILE" ]]; then
  echo "Missing $SECRETS_FILE. Create it:" >&2
  echo "  mkdir -p .scripts && cp scripts/secret_environment.template.sh .scripts/secret_environment.sh" >&2
  echo "then fill in the values." >&2
  exit 1
fi
set -a
# shellcheck source=/dev/null
. "$SECRETS_FILE"
set +a
