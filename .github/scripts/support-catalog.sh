#!/usr/bin/env bash
# The support pair is optional. Bound the whole worker, including cosign.
set -euo pipefail
dir=${RELEASE_DIR:-release}
source=${SUPPORT_SOURCE:-index/support.json}

if [ "${1:-}" = --worker ]; then
  work=$2
  tool=${RELEASE_TOOL:-./release-tool/target/release/tool-index-release}
  cosign=${COSIGN:-cosign}
  "$tool" support --source "$source" --index "$dir/index.json" --out "$work/support.json"
  (
    cd "$work"
    digest=$(sha256sum support.json | cut -d' ' -f1)
    jq -n --arg digest "$digest" '{
      _type: "https://in-toto.io/Statement/v1",
      subject: [{name: "support.json", digest: {sha256: $digest}}],
      predicateType: "https://sigstore.dev/cosign/sign/v1",
      predicate: {}
    }' > statement.json
    "$cosign" attest-blob --yes --statement statement.json \
      --bundle support.json.sigstore.json support.json
    "$cosign" verify-blob-attestation --bundle support.json.sigstore.json \
      --type https://sigstore.dev/cosign/sign/v1 \
      --certificate-identity https://github.com/oyzuai/tool-index/.github/workflows/release.yml@refs/heads/main \
      --certificate-oidc-issuer https://token.actions.githubusercontent.com \
      support.json
  )
  mv "$work/support.json" "$work/support.json.sigstore.json" "$dir/"
  exit 0
fi

cleanup_pair() { rm -f -- "$dir/support.json" "$dir/support.json.sigstore.json"; }
if ! cleanup_pair; then
  echo '::warning title=Support catalog::could not clear the support paths'
  exit 0
fi
[ -f "$source" ] && [ ! -L "$source" ] && [ ! -L "$(dirname "$source")" ] || exit 0
if ! work=$(mktemp -d "$dir/.support.XXXXXX"); then
  echo '::warning title=Support catalog::could not stage the support pair'
  exit 0
fi
trap 'rm -rf -- "$work" || true' EXIT
if timeout --kill-after=5 "${SUPPORT_TIMEOUT:-60}" bash "$0" --worker "$work"; then
  echo 'support catalog: signed and verified'
else
  status=$?
  cleanup_pair || true
  echo "::warning title=Support catalog::support.json was omitted (exit $status, 124 is a timeout)"
fi
exit 0
