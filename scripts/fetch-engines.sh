#!/bin/sh
set -eu

project=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
mkdir -p "$project/upstream"

fetch_engine() (
    name=$1
    url=$2
    revision=$3
    path="$project/upstream/$name"

    if [ ! -e "$path" ]; then
        git init -q "$path"
        git -C "$path" remote add origin "$url"
    fi
    test "$(git -C "$path" rev-parse --show-toplevel)" = "$path"
    test "$(git -C "$path" remote get-url origin)" = "$url"
    if git -C "$path" rev-parse --verify HEAD >/dev/null 2>&1; then
        test "$(git -C "$path" rev-parse HEAD)" = "$revision" || {
            printf '%s already has a different revision; leaving it intact.\n' "$path" >&2
            exit 1
        }
        test -z "$(git -C "$path" status --porcelain)" || {
            printf '%s contains local changes; leaving it intact.\n' "$path" >&2
            exit 1
        }
    else
        git -C "$path" fetch --depth=1 origin "$revision"
        git -C "$path" checkout --detach "$revision"
    fi
    git -C "$path" submodule update --init --recursive --depth=1 --jobs 4
)

case "${1:-all}" in
    all|host|client) role=${1:-all} ;;
    *) printf 'Usage: %s [all|host|client]\n' "$0" >&2; exit 2 ;;
esac

if [ "$role" != client ]; then
    fetch_engine sunshine https://github.com/SunshineStream/Sunshine.git 4126fbef620ea656c08acc30f2e9b6158873756f
fi
if [ "$role" != host ]; then
    fetch_engine moonlight-qt https://github.com/moonlight-stream/moonlight-qt.git de2467e433821664cdd2224aad8c89a625be1ad9
fi
