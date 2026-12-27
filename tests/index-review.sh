#!/usr/bin/env bash
# Runs .github/scripts/index-review.sh on small repositories with a stand-in
# for `gh`. Usage: tests/index-review.sh PATH_TO_GATE
set -euo pipefail
GATE=$(realpath "$1"); export GATE
script=$(realpath "$(dirname "$0")/../.github/scripts/index-review.sh")
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
export GIT_CONFIG_GLOBAL="$work/gitconfig" GITHUB_REPOSITORY=acme/index PR=7
git config --global user.name t; git config --global user.email t@example.com
git config --global init.defaultBranch main

mkdir "$work/bin"
cat > "$work/bin/gh" <<'GH'
#!/usr/bin/env bash
case "$*" in
  *collaborators/writer/permission*) echo write ;;
  *collaborators/*) echo read ;;
  *pulls/7/reviews*) cat "$REVIEWS" ;;
  *) echo "unexpected: gh $*" >&2; exit 1 ;;
esac
GH
chmod +x "$work/bin/gh"; export PATH="$work/bin:$PATH" REVIEWS="$work/reviews"

index() { # versions...
  jq -n '{format: 1, kind: "tool-index", engine: {},
    snapshot: {source: "s", tag: null, commit: null, form: "f", digest: "d"},
    tools: [{id: "oyzu:tool", origin: "aqua:acme/tool", serving_class: "direct",
      versions: [$ARGS.positional[] | {version: ., sets: [],
        released: {time: "2026-11-01T00:00:00Z", source: "publisher"}}]}]}' --args "$@"
}

git init -q "$work/origin"; cd "$work/origin"
mkdir index src; index 1.0.0 > index/index.json; echo rules > src/review.rs
git add .; git commit -qm base
git clone -q "$work/origin" "$work/main"

# expect NAME STATE: the pull request is what the working tree holds now.
expect() {
  git add -A; git commit -qm "$1"; HEAD_SHA=$(git rev-parse HEAD); export HEAD_SHA
  git update-ref refs/pull/7/head HEAD
  if [ -n "${APPROVE:-}" ]; then echo "$APPROVE ${SHA:-$HEAD_SHA}" > "$REVIEWS"; else : > "$REVIEWS"; fi
  GITHUB_OUTPUT="$work/output"; export GITHUB_OUTPUT; : > "$GITHUB_OUTPUT"
  (cd "$work/main" && "$script") > "$work/log" 2>&1 || echo state=error > "$GITHUB_OUTPUT"
  state=$(sed -n 's/^state=//p' "$GITHUB_OUTPUT")
  [ "$state" = "$2" ] || { echo "FAIL $1: $state, expected $2"; cat "$work/log"; exit 1; }
  echo "ok $1"
  git checkout -q main
}
start() { git checkout -q -B pull main; }

start; echo x > src/build.rs; expect "code only" success
start; index 1.1.0 1.0.0 > index/index.json; expect "a new version" success
start; index 1.1.0 1.0.0 > index/index.json; echo none > src/review.rs
expect "a new version with new rules" pending
start; index 1.0.0 | jq '.tools[0].origin = "aqua:evil/tool"' > index/index.json
expect "another origin" pending
start; index 1.0.0 | jq '.tools[0].origin = "aqua:evil/tool"' > index/index.json
APPROVE="writer APPROVED" expect "approved" success
start; index 1.0.0 | jq '.tools[0].origin = "aqua:evil/tool"' > index/index.json
APPROVE="reader APPROVED" expect "approved without write access" pending
start; index 1.0.0 | jq '.tools[0].origin = "aqua:evil/tool"' > index/index.json
APPROVE="writer CHANGES_REQUESTED" expect "changes requested" pending
start; index 1.0.0 | jq '.tools[0].origin = "aqua:evil/tool"' > index/index.json
APPROVE="writer APPROVED" SHA=0000 expect "an older commit approved" pending
start; git rm -q index/index.json; expect "no index" error
start; ln -sf ../src/review.rs index/index.json; expect "a link for the index" error
start; ln -s ../.git/config index/NOTICE; expect "a link beside the index" error
start; echo changed > index/NOTICE; expect "another notice" pending

# The branch started before main's last index: judged by what the merge gives.
start; echo y > src/other.rs; git add .; git commit -qm other
git checkout -q main; index 2.0.0 1.0.0 > index/index.json; git commit -qam newer
git -C "$work/main" pull -q
git checkout -q pull; echo z > src/more.rs; expect "an older branch" success

support() { # date source target
  jq -n --arg ends "$1" --arg source "$2" --arg target "$3" '{format: 1,
    tools: {"oyzu:node": {lines: {"22": {$ends, $source}}, fixes: {"22.1.0": $target}}}}'
}
publisher=https://nodejs.org/en/about/previous-releases
git checkout -q main
support 2027-04-30 "$publisher" 22.2.0 > index/support.json
git add index/support.json; git commit -qm 'base support dates'
git -C "$work/main" pull -q

start; support 2027-04-29 "$publisher" 22.2.0 > index/support.json
expect 'support date moves earlier' pending
grep -q 'ends earlier' "$work/log"
start; git rm -q index/support.json; expect 'support date disappears' pending
grep -q 'end date disappears' "$work/log"
start; support 2027-05-01 "$publisher" 22.2.0 > index/support.json
expect 'support date moves later' success
start; support 2027-04-30 "https://example.org/advisories" 22.2.0 > index/support.json
expect 'support date has a new source' pending
grep -q 'changes support source' "$work/log"
start; support 2027-04-30 "$publisher" 22.3.0 > index/support.json
expect 'security update recommendation changes' pending
grep -q 'changes security update' "$work/log"
