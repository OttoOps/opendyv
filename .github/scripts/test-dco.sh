#!/usr/bin/env bash
set -euo pipefail

check=$(realpath "$(dirname "$0")/check-dco.sh")
repo=$(mktemp -d)
trap 'rm -rf "$repo"' EXIT
git init -q "$repo"
cd "$repo"
export GIT_AUTHOR_NAME=Contributor GIT_AUTHOR_EMAIL=author@example.invalid
export GIT_COMMITTER_NAME=Contributor GIT_COMMITTER_EMAIL=author@example.invalid
export GITHUB_REPOSITORY=example/project
tree=$(git mktree </dev/null)
base=$(git commit-tree "$tree" -m base)
signoff="Signed-off-by: $GIT_AUTHOR_NAME <$GIT_AUTHOR_EMAIL>"
left=$(git commit-tree "$tree" -p "$base" -m left -m "$signoff")
right=$(git commit-tree "$tree" -p "$base" -m right -m "$signoff")
merge=$(git commit-tree "$tree" -p "$left" -p "$right" -m merge)
signed=$(git commit-tree "$tree" -p "$left" -p "$right" -m merge -m "$signoff")
wrong=$(git commit-tree "$tree" -p "$left" -p "$right" -m merge -m 'Signed-off-by: Other <other@example.invalid>')
mention=$(git commit-tree "$tree" -p "$base" -m mention -m "Signed-off-by: Other <other@example.invalid> for <$GIT_AUTHOR_EMAIL>")
multiple=$(git commit-tree "$tree" -p "$base" -m multiple -m "Signed-off-by: Other <other@example.invalid>
Signed-off-by: Contributor <${GIT_AUTHOR_EMAIL^^}>")
queued=$(git commit-tree "$tree" -p "$base" -p "$merge" -m queue)
bot=$(GIT_AUTHOR_EMAIL='example[bot]@users.noreply.github.com' git commit-tree "$tree" -p "$base" -m bot)

gh() {
  [[ $1 == api && $2 == "repos/$GITHUB_REPOSITORY/commits/"* ]] || return 1
  [[ $RESPONSE != unavailable ]] || return 1
  jq -c --arg sha "${2##*/}" '{sha: $sha} + .' <<<"$RESPONSE"
}
export -f gh

failures=0
expect() {
  local status=0
  BASE=$base HEAD=$3 GITHUB_EVENT_NAME=$4 RESPONSE=$5 bash "$check" >output 2>&1 || status=$?
  if [[ $status != "$1" ]]; then
    echo "FAIL $2 (expected $1, got $status)"
    cat output
    failures=$((failures + 1))
  else
    echo "ok $2"
  fi
}

verified_bot='{"author":{"type":"Bot","id":1},"committer":{"login":"web-flow"},"commit":{"verification":{"verified":true}}}'
web_flow='{"committer":{"login":"web-flow"},"commit":{"verification":{"verified":true}}}'
expect 0 "signed contributor merge" "$signed" pull_request unavailable
expect 1 "unsigned contributor merge" "$merge" pull_request '{}'
expect 1 "wrong signoff on merge" "$wrong" pull_request '{}'
expect 1 "author mentioned after another signer" "$mention" pull_request '{}'
expect 0 "matching second signoff with different case" "$multiple" pull_request unavailable
expect 0 "verified bot via GitHub" "$bot" pull_request "$verified_bot"
expect 0 "same bot committed" "$bot" pull_request "$(jq '.committer = .author' <<<"$verified_bot")"
expect 1 "human committed for bot" "$bot" pull_request "${verified_bot/web-flow/contributor}"
expect 1 "different bot committed" "$bot" pull_request "$(jq '.committer = {type:"Bot", id:2}' <<<"$verified_bot")"
expect 1 "missing bot committer" "$bot" pull_request "$(jq 'del(.committer)' <<<"$verified_bot")"
expect 1 "verified human with bot email" "$bot" pull_request "${verified_bot/Bot/User}"
expect 1 "unverified bot" "$bot" pull_request "${verified_bot/true/false}"
expect 1 "missing verification" "$bot" pull_request "$(jq 'del(.commit.verification)' <<<"$verified_bot")"
expect 1 "missing author" "$bot" pull_request "$(jq '.author = null' <<<"$verified_bot")"
expect 1 "verification must be boolean" "$bot" pull_request "$(jq '.commit.verification.verified = "true"' <<<"$verified_bot")"
expect 1 "metadata for another commit" "$bot" pull_request "$(jq '.sha = "other"' <<<"$verified_bot")"
expect 1 "API unavailable" "$bot" pull_request unavailable
expect 0 "verified queue merge" "$merge" merge_group "$web_flow"
expect 1 "web-flow merge on PR" "$merge" pull_request "$web_flow"
expect 1 "nested contributor merge" "$queued" merge_group "$web_flow"
expect 1 "unverified queue merge" "$merge" merge_group "${web_flow/true/false}"
expect 1 "other committer" "$merge" merge_group "${web_flow/web-flow/contributor}"
expect 1 "missing committer" "$merge" merge_group '{"commit":{"verification":{"verified":true}}}'
expect 1 "missing queue verification" "$merge" merge_group '{"committer":{"login":"web-flow"}}'
expect 1 "non-merge in queue" "$bot" merge_group "$web_flow"
exit "$failures"
