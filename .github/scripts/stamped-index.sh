#!/usr/bin/env bash
# Usage: stamped-index.sh COMMITTED STAMPED SERIAL
# Checks, without the release tool, that the copy about to be signed is the
# committed index plus SERIAL and an expiry clients accept, and nothing else.
set -euo pipefail
committed=$1 stamped=$2 serial=$3
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# Written the one way jq writes it, so no key appears twice.
jq --indent 1 . "$stamped" | cmp - "$stamped"
jq 'del(.serial, .expires)' "$stamped" > "$work/stamped"
jq . "$committed" | cmp - "$work/stamped"
jq -e --argjson serial "$serial" '
  .serial == $serial and
  ((.expires | fromdateiso8601) - now | . > 0 and . <= 15 * 86400)' "$stamped" > /dev/null || {
  echo "the stamped index has another serial than $serial, or an expiry outside the next 15 days"
  exit 1
}
echo "the stamped index is the committed one, with serial $serial"
