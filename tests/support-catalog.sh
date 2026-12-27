#!/usr/bin/env bash
# Runs the optional release step with a fake cosign and a fixed clock.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
tool=$(realpath "${1:-$root/release-tool/target/debug/tool-index-release}")
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

export RELEASE_TOOL=$tool RELEASE_DIR=$work/release SUPPORT_SOURCE=$work/support.json
export COSIGN=$work/cosign SUPPORT_TIMEOUT=2
now=2026-12-27T10:00:00Z
mkdir "$RELEASE_DIR"
cat > "$COSIGN" <<'FAKE'
#!/usr/bin/env bash
set -euo pipefail
case "$1" in
  attest-blob)
    [[ $2 = --yes && $3 = --statement && $5 = --bundle ]]
    jq -n --arg payload "$(base64 -w0 "$4")" '{
      mediaType: "application/vnd.dev.sigstore.bundle.v0.3+json",
      dsseEnvelope: {payloadType: "application/vnd.in-toto+json", $payload}
    }' > "$6" ;;
  verify-blob-attestation)
    [[ $2 = --bundle && $4 = --type && $5 = https://sigstore.dev/cosign/sign/v1 ]]
    [[ $6 = --certificate-identity && $7 = https://github.com/oyzuai/tool-index/.github/workflows/release.yml@refs/heads/main ]]
    [[ $8 = --certificate-oidc-issuer && $9 = https://token.actions.githubusercontent.com ]]
    [[ ${10} = support.json ]]
    [[ ${FAKE_HANG:-0} = 0 ]] || exec sleep 120
    [[ ${FAKE_VERIFY_FAILS:-0} = 0 ]] ;;
  *) exit 1 ;;
esac
FAKE
chmod +x "$COSIGN"
printf '%s\n' '{"format":1,"tools":{"oyzu:go":{"lines":{"1.22":{"ends":"2025-02-11","source":"https://go.dev/doc/devel/release#go1.24.0"}}}}}' > "$SUPPORT_SOURCE"

"$tool" stamp --index "$root/tests/fixtures/sample-index.json" --config "$root/config" \
  --now "$now" --out "$RELEASE_DIR/index.json" > /dev/null
"$tool" plugins generate --source "$root/config/plugins.toml" --index "$RELEASE_DIR/index.json" \
  --now "$now" --out "$RELEASE_DIR/plugins.json" > /dev/null
"$tool" plugins statement --file "$RELEASE_DIR/plugins.json" > "$work/plugins-statement.json"
"$COSIGN" attest-blob --yes --statement "$work/plugins-statement.json" \
  --bundle "$RELEASE_DIR/plugins.json.sigstore.json" "$RELEASE_DIR/plugins.json"
plan() { "$tool" release --dry-run --dir "$RELEASE_DIR" --now "$now"; }
original=$(plan)
cp "$RELEASE_DIR/index.json" "$work/index.before"
cp "$RELEASE_DIR/plugins.json" "$work/plugins.before"
cp "$RELEASE_DIR/plugins.json.sigstore.json" "$work/plugins-bundle.before"
step=$root/.github/scripts/support-catalog.sh

"$step"
[[ $(plan | jq -c '[.assets[].name]') = '["index.json","plugins.json","plugins.json.sigstore.json","support.json","support.json.sigstore.json"]' ]]
jq -e --slurpfile index "$RELEASE_DIR/index.json" '.serial == $index[0].serial and .expires == $index[0].expires' \
  "$RELEASE_DIR/support.json" > /dev/null
python3 - "$root/docs/support.schema.json" "$RELEASE_DIR/support.json" <<'PY'
import json
import sys
from pathlib import Path
from jsonschema import Draft202012Validator, FormatChecker

schema, catalog = (json.loads(Path(p).read_text(encoding="utf-8")) for p in sys.argv[1:])
Draft202012Validator.check_schema(schema)
Draft202012Validator(schema, format_checker=FormatChecker()).validate(catalog)
PY

mv "$RELEASE_DIR/support.json.sigstore.json" "$work/bundle"
[[ $(plan) = "$original" ]]
mv "$work/bundle" "$RELEASE_DIR/support.json.sigstore.json"
jq '.serial += 1' "$RELEASE_DIR/support.json" > "$work/tampered"
mv "$work/tampered" "$RELEASE_DIR/support.json"
[[ $(plan) = "$original" ]]

for mode in FAKE_VERIFY_FAILS FAKE_HANG; do
  start=$SECONDS
  env "$mode=1" "$step"
  [[ $((SECONDS - start)) -lt 15 ]]
  [[ ! -e "$RELEASE_DIR/support.json" && ! -e "$RELEASE_DIR/support.json.sigstore.json" ]]
  [[ $(plan) = "$original" ]]
done
# A clean-up that fails must not stop the release either.
mkdir "$work/bin"
printf '#!/bin/sh\n[ "$1" = -rf ] && exit 1\nexec /bin/rm "$@"\n' > "$work/bin/rm"
chmod +x "$work/bin/rm"
PATH="$work/bin:$PATH" "$step"
rm -rf "$RELEASE_DIR"/.support.*
mv "$SUPPORT_SOURCE" "$work/committed"
"$step"
[[ $(plan) = "$original" ]]
cmp "$work/index.before" "$RELEASE_DIR/index.json"
cmp "$work/plugins.before" "$RELEASE_DIR/plugins.json"
cmp "$work/plugins-bundle.before" "$RELEASE_DIR/plugins.json.sigstore.json"
