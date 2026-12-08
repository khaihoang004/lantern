#!/bin/sh
set -eu

if [ "$#" -gt 1 ]; then
    printf 'Usage: %s [sunshine-executable]\n' "$0" >&2
    exit 2
fi

sunshine=${1:-sunshine}
if ! command -v "$sunshine" >/dev/null 2>&1; then
    printf 'Sunshine executable not found: %s\n' "$sunshine" >&2
    exit 127
fi

project_dir=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
CONFIGURATION_DIRECTORY="$project_dir/.sunshine-baseline"
export CONFIGURATION_DIRECTORY

umask 077
mkdir -p -- "$CONFIGURATION_DIRECTORY"

exec "$sunshine" \
    "$CONFIGURATION_DIRECTORY/sunshine.conf" \
    capture=portal encoder=nvenc \
    address_family=ipv4 bind_address=127.0.0.1 \
    origin_web_ui_allowed=pc upnp=disabled
