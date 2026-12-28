#!/usr/bin/env bash
# Tries .github/scripts/stamped-index.sh on good and altered copies.
set -euo pipefail
check=$(realpath "$(dirname "$0")/../.github/scripts/stamped-index.sh")
cd "$(mktemp -d)"; trap 'rm -rf "$PWD"' EXIT
soon=$(jq -rn 'now + 13 * 86400 | todateiso8601')
late=$(jq -rn 'now + 40 * 86400 | todateiso8601')
jq -n '{format: 1, tools: [{id: "oyzu:tool", versions: [], names: {}}]}' > committed
stamp() { jq --indent 1 --arg e "$1" "{format, serial: 8, expires: \$e, tools} | $2" committed > stamped; }
passes() { "$check" committed stamped 8 > /dev/null || { echo "FAIL: $1"; exit 1; }; echo "ok $1"; }
fails() { ! "$check" committed stamped "${2:-8}" > /dev/null 2>&1 || { echo "FAIL: $1"; exit 1; }; echo "ok $1"; }

stamp "$soon" .; passes "serial and expiry only"
fails "another serial" 9
stamp "$soon" '.tools[0].id = "oyzu:other"'; fails "a changed tool"
stamp "$soon" '.more = 1'; fails "an extra field"
stamp "$late" .; fails "a late expiry"
stamp 2020-01-01T00:00:00Z .; fails "an old expiry"
stamp "$soon" 'del(.expires)'; fails "no expiry"
stamp "$soon" .; sed -i '2i\ "tools": [],' stamped; fails "a key twice"
stamp "$soon" .; jq . stamped > wide; mv wide stamped; fails "another indentation"
