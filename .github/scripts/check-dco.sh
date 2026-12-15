#!/usr/bin/env bash
set -euo pipefail

if [[ -z ${BASE:-} || -z ${HEAD:-} ]]; then
  echo "::error::The event gave no base or head commit to check"
  exit 1
fi
if ! commits=$(git rev-list "$BASE..$HEAD"); then
  echo "::error::Could not list the commits in $BASE..$HEAD"
  exit 1
fi

queue_merges=
if [[ $GITHUB_EVENT_NAME == merge_group ]]; then
  queue_merges=$(git rev-list --first-parent --merges "$BASE..$HEAD")
fi

has_signoff() {
  local email=$1 signer identity='^[^<>]*<([^<>]+)>[[:space:]]*$'
  while IFS= read -r signer; do
    if [[ $signer =~ $identity && ${BASH_REMATCH[1],,} == "${email,,}" ]]; then
      return 0
    fi
  done
  return 1
}

fail=0
for sha in $commits; do
  email=$(git log -1 --format=%ae "$sha")
  trailers=$(git log -1 --format='%(trailers:key=Signed-off-by,valueonly,unfold)' "$sha")
  if has_signoff "$email" <<<"$trailers"; then
    echo "ok      $sha"
    continue
  fi

  queue_merge=false
  if grep -qxF "$sha" <<<"$queue_merges"; then
    queue_merge=true
  fi
  if ! metadata=$(gh api "repos/$GITHUB_REPOSITORY/commits/$sha"); then
    echo "::error::$sha has no matching Signed-off-by and GitHub could not confirm an exemption"
  elif jq -e --arg sha "$sha" --argjson queue "$queue_merge" '
    def same_bot:
      .committer.type == "Bot" and (.author.id | type) == "number" and .committer.id == .author.id;
    (.committer.login == "web-flow") as $github |
    .sha == $sha and .commit.verification.verified == true and
    ((.author.type == "Bot" and ($github or same_bot)) or ($queue and $github))
  ' <<<"$metadata" >/dev/null; then
    echo "exempt  $sha"
    continue
  else
    echo "::error::$sha has no Signed-off-by matching the author's email. See .github/CONTRIBUTING.md"
  fi
  fail=1
done
exit "$fail"
