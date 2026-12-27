#!/usr/bin/env bash
# Decides the `index-review` status of one pull request into main. Runs from a
# checkout of main and treats the pull request as data: nothing in it is built,
# run or checked out. Needs GH_TOKEN, GITHUB_REPOSITORY, PR and HEAD_SHA, and
# the gate built at $GATE. Writes `state` and `description` to $GITHUB_OUTPUT.
set -euo pipefail

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

git fetch --quiet --no-tags origin "refs/pull/$PR/head"
[ "$(git rev-parse FETCH_HEAD)" = "$HEAD_SHA" ] || {
  echo "pull request $PR has moved on from $HEAD_SHA; its newer run decides"
  exit 1
}

# What main would hold after the merge. A conflict fails here.
merged=$(git merge-tree --write-tree HEAD "$HEAD_SHA")
# Links, submodules and programs have no place under index/.
if git ls-tree -r "$merged" -- index | grep -v '^100644 blob '; then
  echo "index/ holds something other than plain files"
  exit 1
fi
git diff --name-only --no-renames -z HEAD "$merged" > "$work/changed"
git show HEAD:index/index.json > "$work/previous.json"
git show "$merged:index/index.json" > "$work/next.json"
if git cat-file -e HEAD:index/support.json 2>/dev/null; then
  git show HEAD:index/support.json > "$work/previous-support.json"
fi
if git cat-file -e "$merged:index/support.json" 2>/dev/null; then
  git show "$merged:index/support.json" > "$work/next-support.json"
fi
"$GATE" "$work/changed" "$work/previous.json" "$work/next.json" \
  "$work/previous-support.json" "$work/next-support.json" > "$work/review.json"
decision=$(jq -r .decision "$work/review.json")
echo "decision: ${decision//[^a-z-]/}"
# As JSON: a line of its own could be read as a workflow command.
jq -c .reasons "$work/review.json"

finish() {
  echo "$1: $2"
  { echo "state=$1"; echo "description=$2"; } >> "$GITHUB_OUTPUT"
  exit 0
}

case "$decision" in
  routine | no-change) finish success "No review needed ($decision)" ;;
  review) ;;
  *) echo "unknown decision"; exit 1 ;;
esac

# The latest review of each person counts, when it approves the current commit
# and they have write access.
gh api --paginate "repos/$GITHUB_REPOSITORY/pulls/$PR/reviews" \
  --jq '.[] | select(.user.type == "User" and .state != "COMMENTED" and .state != "PENDING")
        | "\(.user.login) \(.state) \(.commit_id)"' > "$work/reviews"
awk '{ last[$1] = $2 " " $3 } END { for (u in last) print u, last[u] }' "$work/reviews" > "$work/latest"
approvers=()
while read -r user state commit; do
  [ "$state" = APPROVED ] && [ "$commit" = "$HEAD_SHA" ] || continue
  permission=$(gh api "repos/$GITHUB_REPOSITORY/collaborators/$user/permission" --jq .permission)
  case "$permission" in admin | write) approvers+=("$user") ;; esac
done < "$work/latest"
if [ "${#approvers[@]}" = 0 ]; then
  finish pending "Needs review: approve the current commit (write access required)"
fi
finish success "Approved by $(IFS=,; echo "${approvers[*]}" | cut -c1-100)"
