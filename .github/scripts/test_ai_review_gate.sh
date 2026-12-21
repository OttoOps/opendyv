#!/usr/bin/env bash
set -euo pipefail

command -v cmark-gfm >/dev/null || { echo "Install cmark-gfm to run the offline tests" >&2; exit 1; }
here=$(cd "$(dirname "$0")" && pwd)
workflow=$here/../workflows/ai-review-gate.yml
RUNNER_TEMP=$(mktemp -d)
trap 'rm -rf "$RUNNER_TEMP"' EXIT
GITHUB_EVENT_PATH=$RUNNER_TEMP/event.json
FIXTURES=$RUNNER_TEMP/fixtures
mkdir -p "$FIXTURES"
sed -n '/^        run: |$/,$ { s/^          //p; }' "$workflow" > "$RUNNER_TEMP/gate.sh"
default=$(sed -n "s/.*REVIEWER: .*vars.AI_REVIEWER || '\([^']*\)'.*/\1/p" "$workflow")

export REPO=example/project PR=1 RUN_HEAD_SHA="" RUNNER_TEMP GITHUB_EVENT_PATH FIXTURES REVIEWER SKIP_COMMAND fixture_permission
export fixture_fail='' fixture_fail_page='' fixture_open_prs=1
fixture_dir='' fixture_head=abc1234 fixture_text='' fixture_annotations=0
fixture_coderabbit='' fixture_coderabbit_sha='' fixture_coderabbit_comment='' fixture_codex='' fixture_copilot=''
fixture_reviews='[]' fixture_extra_comments='[]' fixture_codex_notice='' fixture_author=author fixture_rabbit_check='{}'
provenance='Reviewed with review-loop: 2 rounds with Example'
failures=0
cases=0

cat > "$RUNNER_TEMP/gh" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
route='' filter='.' check_name='' state=''
for arg in "$@"; do
  case $arg in
    repos/*) route=${arg#repos/"$REPO"/} ;;
    --jq) filter=${!#} ;;
    check_name=*) check_name=${arg#check_name=} ;;
    state=*) state=${arg#state=} ;;
  esac
done
route=${route%%\?*}
if [[ -n $fixture_fail && $route == $fixture_fail ]]; then echo "gh: HTTP 502 for $route" >&2; exit 1; fi
case $route in
  pulls) data=$(jq --argjson n "$fixture_open_prs" '[range($n) as $i | . + {number: (.number + $i)}]' "$FIXTURES/pull.json") ;;
  "pulls/$PR") cat "$FIXTURES/pull.json"; exit ;;
  "pulls/$PR/reviews") data=$(cat "$FIXTURES/reviews.json") ;;
  "issues/$PR/comments") data=$(cat "$FIXTURES/comments.json") ;;
  "issues/$PR/events") data=$(cat "$FIXTURES/events.json") ;;
  collaborators/*/permission)
    login=${route#collaborators/} login=${login%/permission}
    if [[ $login != reviewer ]]; then data='{"permission":"write"}'
    elif [[ $fixture_permission == error ]]; then exit 1
    else data="{\"permission\":\"$fixture_permission\"}"; fi ;;
  commits/*/check-runs)
    data=$(jq --arg name "$check_name" '.check_runs |= map(select($name == "" or .name == $name))' \
      "$FIXTURES/check-runs.json") ;;
  commits/*) data=$(cat "$FIXTURES/commit.json") ;;
  statuses/*)
    if [[ ${route#statuses/} != "$(jq -r .head.sha "$FIXTURES/pull.json")" ]]; then
      echo "Status posted to ${route#statuses/}, not the head" >&2; exit 1
    fi
    printf '%s\n' "$state" >> "$RUNNER_TEMP/status"
    exit ;;
  *) echo "Unexpected gh call: $*" >&2; exit 1 ;;
esac
jq -r "$filter" <<<"$data"
if [[ $route == "$fixture_fail_page" ]]; then exit 1; fi
MOCK
chmod +x "$RUNNER_TEMP/gh"
export PATH="$RUNNER_TEMP:$PATH"

write_fixtures() {
  local sha=$fixture_head comments
  jq -n --arg author "$fixture_author" --arg sha "$sha" --arg body "$fixture_body" --arg repo "$fixture_repo" --argjson labels "$fixture_labels" \
    '{number:1,head:{$sha,repo:{full_name:$repo}},user:{login:$author,type:"User"},$body,$labels}' > "$FIXTURES/pull.json"
  jq -n '{commit:{committer:{date:"2026-01-01T00:00:00Z"}}}' > "$FIXTURES/commit.json"
  jq -n '[{id:1,event:"labeled",label:{name:"ai-review-skip"},actor:{login:"reviewer",type:"User"}}]' \
    > "$FIXTURES/events.json"
  jq -n --argjson rabbit "$fixture_rabbit_check" --arg conclusion "$fixture_conclusion" --arg title "$fixture_title" --arg summary "$fixture_summary" \
    --arg text "$fixture_text" --argjson annotations_count "$fixture_annotations" \
    '{check_runs:[if $rabbit != {} then
      {name:"CodeRabbit",app:{slug:"coderabbitai"},status:"completed"} + $rabbit else empty end,
      if $conclusion == "" then empty else
      {name:"HeyDeer Review",app:{slug:"heydeer"},status:"completed",$conclusion,
       started_at:"2026-01-01T00:01:00Z",output:{$title,$summary,$text,$annotations_count}} end]}' \
    > "$FIXTURES/check-runs.json"
  jq -n --arg sha "$sha" --arg coderabbit "$fixture_coderabbit" --arg coderabbit_sha "${fixture_coderabbit_sha:-$sha}" \
    --arg copilot "$fixture_copilot" --argjson reviews "$fixture_reviews" \
    '[if $coderabbit == "" then empty else
       {user:{login:"coderabbitai[bot]"},commit_id:$coderabbit_sha,state:$coderabbit} end,
     if $copilot == "" then empty else
       {id:2,user:{login:"copilot-pull-request-reviewer[bot]"},commit_id:$copilot,state:"COMMENTED"} end] + $reviews' \
    > "$FIXTURES/reviews.json"
  comments='[]'
  if [[ -n $fixture_coderabbit_comment ]]; then
    comments=$(jq --arg body "$fixture_coderabbit_comment" \
      '. + [{user:{login:"coderabbitai[bot]"},created_at:"2026-01-01T00:02:00Z",$body}]' <<<"$comments")
  fi
  if [[ -n $fixture_codex ]]; then
    comments=$(jq --argjson review "$fixture_codex" --arg notice "$fixture_codex_notice" \
      '. + [{user:{login:"chatgpt-codex-connector[bot]"},created_at:"2026-01-01T00:03:00Z",
             body:"<!-- codex-pull-request-review-summary -->\n<!-- codex-review-state:v1 \({code_review:$review} | tojson) -->\nCodex Review Summary\n\($notice)"}]' \
      <<<"$comments")
  fi
  jq --argjson extra "$fixture_extra_comments" '. + $extra' <<<"$comments" > "$FIXTURES/comments.json"
}

expect() {
  local expected=$1 name=$2 description=${3:-} actual
  : > "$RUNNER_TEMP/status"
  if [[ -n $fixture_dir ]]; then
    cp "$fixture_dir"/{pull,reviews,comments,check-runs,commit}.json "$FIXTURES/"
    cp "$fixture_dir/event.json" "$GITHUB_EVENT_PATH"
  else
    write_fixtures
  fi
  if ! bash "$RUNNER_TEMP/gate.sh" > "$RUNNER_TEMP/log" 2>&1; then
    actual='an unsuccessful gate exit'
  elif grep -q 'Unexpected gh call' "$RUNNER_TEMP/log"; then
    actual='an unmocked gh call'
  else
    actual=$(cat "$RUNNER_TEMP/status")
  fi
  ((cases+=1))
  if [[ $actual != "$expected" ]]; then
    echo "FAIL $name: expected $expected, got $actual"
    cat "$RUNNER_TEMP/log"
    ((failures+=1))
  elif [[ -n $description ]] && ! grep -qF -- "$description" "$RUNNER_TEMP/log"; then
    echo "FAIL $name: description lacks [$description]"
    cat "$RUNNER_TEMP/log"
    ((failures+=1))
  fi
}

REVIEWER=$default SKIP_COMMAND=false fixture_permission='write' fixture_repo=$REPO fixture_labels='[]'
fixture_body=$provenance fixture_conclusion=failure fixture_title='Changes requested' fixture_summary='Fix the quota handling'
expect failure 'default reviewer rejects'
fixture_conclusion=success
expect success 'default reviewer accepts'
fixture_conclusion=''
expect pending 'default reviewer has not started' 'Waiting for HeyDeer to review abc1234'
REVIEWER=coderabbit fixture_coderabbit=APPROVED
expect success 'configured CodeRabbit'
REVIEWER=heydeer
expect success 'CodeRabbit approval outside AI_REVIEWER' 'CodeRabbit approved abc1234'
fixture_coderabbit_sha=0000000
expect pending 'CodeRabbit approval of an older commit'
fixture_coderabbit_sha='' fixture_conclusion=failure
for REVIEWER in heydeer,coderabbit coderabbit; do
  expect failure "HeyDeer rejection overrides CodeRabbit approval with AI_REVIEWER=$REVIEWER"
done
fixture_coderabbit='' fixture_copilot=abc1234 fixture_conclusion=''
expect success 'Copilot review outside AI_REVIEWER'
fixture_copilot=''

codex_head='{"commit_sha":"abc1234","has_any_findings":false,"has_unresolved_findings":false,"status":"completed"}'
codex_findings='{"commit_sha":"abc1234","has_any_findings":true,"has_unresolved_findings":true,"status":"completed"}'
codex_stale='{"commit_sha":"0000000","has_any_findings":false,"has_unresolved_findings":false,"status":"completed"}'
reviews() {
  local login=$1
  shift
  jq -n --arg login "$login" --arg sha "$fixture_head" --args \
    '[$ARGS.positional[] | {user:{$login},commit_id:$sha,state:.}]' "$@"
}

fixture_body='' fixture_conclusion=skipped fixture_title='Review skipped' fixture_summary='Insufficient credits'
fixture_coderabbit=APPROVED
for REVIEWER in heydeer unknown ','; do
  expect success "unlisted approval with AI_REVIEWER=$REVIEWER" 'CodeRabbit approved'
done
REVIEWER=heydeer
copilot='copilot-pull-request-reviewer[bot]'
fixture_reviews=$(reviews "$copilot" CHANGES_REQUESTED)
expect failure 'Copilot blocks CodeRabbit approval' 'Copilot requested changes'
fixture_coderabbit='' fixture_body=$provenance
for bot in 'coderabbitai[bot]' 'heydeer[bot]' 'chatgpt-codex-connector[bot]' "$copilot"; do
  fixture_codex=$codex_head
  fixture_reviews=$(reviews "$bot" CHANGES_REQUESTED COMMENTED)
  expect failure "$bot rejection survives a comment, competing pass and provenance" 'requested changes'
  fixture_codex='' fixture_body=''
  fixture_reviews=$(reviews "$bot" CHANGES_REQUESTED APPROVED)
  expect success "$bot reapproval supersedes a rejection"
  fixture_reviews=$(reviews "$bot" APPROVED DISMISSED)
  expect pending "$bot dismissal clears approval"
  fixture_reviews=$(reviews "$bot" CHANGES_REQUESTED DISMISSED)
  expect pending "$bot dismissal clears rejection"
  fixture_reviews=$(reviews "$bot" APPROVED CHANGES_REQUESTED | jq 'map(.commit_id="old")')
  expect pending "$bot stale reviews do not count"
  fixture_body=$provenance
done
fixture_body=''
for state in DISMISSED PENDING; do
  fixture_reviews=$(reviews "$copilot" "$state")
  expect pending "Copilot $state alone"
done
fixture_reviews=$(reviews "$copilot" COMMENTED | jq '.[0].body="Review of quota handling"')
expect success 'Copilot can review changes to quota handling'
for overview in 'This PR improves handling of HTTP 429 Too Many Requests' 'Review of usage limits' $'Overview\nRate limit exceeded\nFix the retry'; do
  fixture_reviews=$(reviews "$copilot" COMMENTED | jq --arg body "$overview" '.[0].body=$body')
  expect success "Copilot overview counts as a review: $overview"
done
fixture_reviews=$(reviews "$copilot" APPROVED COMMENTED | jq '.[1].body="Usage limit reached"')
expect success 'throttled Copilot retry preserves approval' 'Copilot approved'
fixture_reviews=$(reviews "$copilot" COMMENTED COMMENTED | jq '.[1].body="Usage limit reached"')
expect success 'throttled Copilot retry preserves completed review'
fixture_reviews=$(reviews "$copilot" APPROVED DISMISSED COMMENTED)
expect success 'Copilot can submit a fresh review after dismissal' 'Copilot reviewed'
fixture_reviews=$(reviews "$copilot" APPROVED DISMISSED COMMENTED | jq '.[2].body="Copilot: Rate limit exceeded."')
expect pending 'a service notice after dismissal is not a new pass'
REVIEWER=copilot
quota_notice='Copilot was unable to review this pull request because the user who requested the review has insufficient remaining quota.'
for advice in '' $' Try a lower effort level.\n\nChoose a different billing source.'; do
  fixture_reviews=$(reviews "$copilot" COMMENTED | jq --arg body "$quota_notice$advice" '.[0].body=$body')
  expect pending 'Copilot quota notice needs another reviewer' 'copilot credit/rate-limited'
done
for previous in APPROVED COMMENTED; do
  fixture_reviews=$(reviews "$copilot" "$previous" COMMENTED | jq --arg body "$quota_notice" '.[1].body=$body')
  expect success "Copilot quota notice preserves $previous"
done
error_notice='Copilot encountered an error and was unable to review this pull request. You can try again.'
file_limit="Copilot wasn't able to review this pull request because it exceeds the maximum number of files (300)."
fixture_body=$provenance
for notice in "$error_notice" "$file_limit" \
    'Copilot wasn’t able to review this pull request because it exceeds the maximum number of files (300).' \
    "Copilot wasn't able to review any files." 'Copilot wasn’t able to review any files.' \
    'Copilot was unable to review any files.' \
    'Copilot was unable to review this pull request due to an internal error.' \
    'Copilot was unable to review this pull request. Check for insufficient remaining quota.'; do
  fixture_reviews=$(reviews "$copilot" COMMENTED | jq --arg body "$notice" '.[0].body=$body')
  expect pending "Copilot cannot use provenance for $notice" 'Waiting for Copilot'
done
quota_limit='Copilot was unable to review this pull request because the user who requested the review has reached their quota limit.'
fixture_reviews=$(reviews "$copilot" COMMENTED | jq --arg body "$quota_limit" '.[0].body=$body')
expect success 'Copilot quota limit permits first-party fallback' 'passed via review-loop'
fixture_repo=example/fork
expect pending 'Copilot quota limit cannot pass a fork' 'copilot credit/rate-limited'
fixture_repo=$REPO fixture_body=''
expect pending 'Copilot quota limit alone cannot pass' 'copilot credit/rate-limited'
for notice in "$error_notice" "$file_limit" "$quota_limit"; do
  fixture_reviews=$(reviews "$copilot" APPROVED COMMENTED | jq --arg body "$notice" '.[1].body=$body')
  expect success "Copilot approval survives $notice" 'Copilot approved'
  fixture_reviews=$(reviews "$copilot" COMMENTED COMMENTED | jq --arg body "$notice" '.[1].body=$body')
  expect success "Completed Copilot review survives $notice" 'Copilot reviewed'
  fixture_reviews=$(reviews "$copilot" CHANGES_REQUESTED COMMENTED | jq --arg body "$notice" '.[1].body=$body')
  expect failure "Copilot rejection survives $notice" 'Copilot requested changes'
done
fixture_reviews=$(reviews "$copilot" COMMENTED | jq --arg body "This PR handles: $error_notice" '.[0].body=$body')
expect success 'Copilot can review code handling a service notice' 'Copilot reviewed'
fixture_reviews=$(reviews "$copilot" COMMENTED | jq '.[0].body="Usage limit reached"')
fixture_coderabbit_comment='Rate limited by CodeRabbit'
fixture_codex='{"commit_sha":"abc1234","status":"skipped"}' fixture_codex_notice='Not enough credits'
REVIEWER=heydeer,coderabbit,codex,copilot
expect pending 'all four limited without provenance' 'heydeer,coderabbit,codex,copilot credit/rate-limited'
fixture_body=$provenance
expect success 'all four limited with provenance' 'passed via review-loop'
fixture_author='other[bot]'
expect pending 'untrusted same-repo bot cannot use provenance'
fixture_author='ottoops-agents[bot]'
expect success 'first-party App can use provenance' 'passed via review-loop'
fixture_author=author fixture_coderabbit_comment='' fixture_codex_notice='' fixture_reviews='[]'
REVIEWER=codex
fixture_extra_comments=$(jq -n --argjson review "$fixture_codex" \
  '[{user:{login:"chatgpt-codex-connector[bot]"},created_at:"2025-12-31T00:00:00Z",updated_at:"2026-01-01T00:05:00Z",
     body:"<!-- codex-review-state:v1 \({code_review:$review} | tojson) -->\nNot enough credits"}]')
expect success 'edited current-head summary reports throttling' 'passed via review-loop'
fixture_extra_comments=$(jq '.[0].body="Not enough credits"' <<<"$fixture_extra_comments")
expect pending 'edited old notice without a commit cannot establish throttling'
fixture_extra_comments=$(jq '.[0].created_at="2026-01-01T00:05:00Z"' <<<"$fixture_extra_comments")
expect success 'new standalone Codex service notice counts' 'passed via review-loop'
fixture_extra_comments='[]'
REVIEWER=heydeer,coderabbit,codex,copilot
fixture_codex=$codex_findings fixture_coderabbit=APPROVED
expect failure 'unresolved Codex findings block a competing approval'
fixture_extra_comments=$(jq -n --argjson review "$codex_stale" \
  '[{user:{login:"chatgpt-codex-connector[bot]"},created_at:"2026-01-01T00:04:00Z",
     body:"<!-- codex-review-state:v1 \({code_review:$review} | tojson) -->"}]')
expect failure 'a later stale summary cannot hide current Codex findings'
fixture_extra_comments='[]'
fixture_codex='' fixture_rabbit_check='{"conclusion":"failure","output":{"title":"Changes requested"}}'
expect failure 'failed CodeRabbit check blocks approval'
fixture_author='ottoops-release-bot[bot]'
expect success 'release bot is exempt' 'Release PR'
fixture_author='dependabot[bot]'
expect success 'Dependabot is exempt' 'Dependabot PR'
fixture_author=dependabot
expect failure 'a user named like Dependabot is not exempt'
fixture_author=author fixture_rabbit_check='{"conclusion":"success"}' fixture_coderabbit=''
expect pending 'CodeRabbit check success alone is not approval'
fixture_rabbit_check='{"conclusion":"skipped","output":{"title":"Rate limit exceeded"}}'
REVIEWER=coderabbit
expect success 'CodeRabbit skipped for exhaustion' 'passed via review-loop'
fixture_rabbit_check='{"conclusion":"failure","app":{"slug":"other"}}' fixture_coderabbit=APPROVED
expect success 'unrelated app cannot reject for CodeRabbit'
fixture_rabbit_check='{}' fixture_coderabbit=''
REVIEWER=unknown
expect failure 'invalid reviewer with no verdict' 'Unknown AI_REVIEWER'
REVIEWER=heydeer fixture_conclusion=skipped fixture_title='Review skipped: excluded by automatic review filters'
fixture_summary="This pull request doesn't match the repository's automatic review filters, so HeyDeer didn't review it."
fixture_coderabbit=APPROVED
expect success '#145: HeyDeer filtered out, CodeRabbit approved the head'
fixture_coderabbit=''
expect pending 'HeyDeer filtered out, nothing else reviewed, no review-loop fallback' 'try coderabbit (@coderabbitai review)'
fixture_coderabbit_comment='<!-- This is an auto-generated comment: rate limited by coderabbit.ai -->'
expect pending 'HeyDeer filtered out, CodeRabbit rate-limited' 'try codex (@codex review)'
fixture_codex=$codex_head
expect success '#177: HeyDeer filtered out, Codex reviewed the head' 'Codex reviewed abc1234'
fixture_coderabbit_comment=''
fixture_codex=$codex_findings
expect failure 'Codex unresolved findings on the head' 'Codex has unresolved findings on abc1234'
fixture_codex=$codex_stale
expect pending 'Codex review of an older commit'
REVIEWER=codex
expect pending 'configured Codex review of an older commit' 'Waiting for Codex to review abc1234'
fixture_codex='{"commit_sha":"abc1234","status":"failed"}'
expect pending 'Codex review failed on the head' 'comment @codex review to retry'
fixture_coderabbit=APPROVED
expect success 'a failed Codex run does not override a CodeRabbit approval'
fixture_coderabbit=''
fixture_codex=$codex_head fixture_coderabbit=CHANGES_REQUESTED
for REVIEWER in heydeer codex; do
  expect failure "CodeRabbit changes requested overrides Codex with AI_REVIEWER=$REVIEWER"
done
fixture_codex='' fixture_coderabbit='' fixture_conclusion=''
REVIEWER=heydeer fixture_coderabbit_comment='<!-- This is an auto-generated comment: rate limited by coderabbit.ai -->'
expect pending 'CodeRabbit limit outside AI_REVIEWER keeps the HeyDeer wait' 'Waiting for HeyDeer to review abc1234'
fixture_coderabbit_comment=''
PR='' RUN_HEAD_SHA=abc1234 fixture_repo=example/fork fixture_coderabbit=APPROVED
expect success 'fork review relay finds the pull request by head SHA'
RUN_HEAD_SHA=0000000
expect '' 'relay for a commit with no open pull request posts nothing'
RUN_HEAD_SHA=abc1234 fixture_open_prs=2
expect pending 'relay for a commit two open pull requests share replaces any earlier status' 'Open pull requests #1, #2 share abc1234'
fixture_open_prs=1
PR=1 RUN_HEAD_SHA='' fixture_repo=$REPO
fixture_conclusion=failure fixture_fail='commits/*/check-runs'
expect pending 'an unreadable HeyDeer verdict blocks a CodeRabbit approval' 'Could not read the HeyDeer review of abc1234'
fixture_conclusion='' fixture_fail='issues/1/comments' fixture_codex=$codex_findings
expect pending 'an unreadable Codex verdict blocks a CodeRabbit approval' 'Could not read the Codex review of abc1234'
fixture_fail='pulls/1/reviews' fixture_codex=''
expect pending 'unreadable reviews block approval' 'Could not read'
fixture_fail='' fixture_fail_page='pulls/1/reviews' fixture_codex=$codex_head
expect pending 'a later review page failed after an approval' 'Could not read'
fixture_fail_page='' fixture_codex='' fixture_coderabbit=''
REVIEWER=heydeer fixture_conclusion=failure fixture_title='Changes requested'
fixture_summary='Rate limit exceeded'
expect failure 'finding with quota diagnostic in summary'
fixture_title='Fix rate-limit handling' fixture_summary='Incorrect retry after too many requests'
expect failure 'substantive review'
fixture_title='Quota exceeded' fixture_summary='Major finding in the retry logic'
expect failure 'finding with diagnostic title'
fixture_title='HeyDeer Review' fixture_summary='Insufficient credits.'
expect success 'explicit exhaustion in summary'
fixture_text='Major finding in quota handling'
expect failure 'finding in check details'
fixture_text='' fixture_annotations=1
expect failure 'check has annotations'
fixture_annotations=0
for fixture_title in 'Review failed' 'Review could not run'; do
  expect success "explicit exhaustion under $fixture_title"
done
fixture_summary='Quota exceeded when saving a draft'
expect failure 'generic title with substantive summary'
fixture_title='HeyDeer: Rate limit exceeded' fixture_summary=''
expect success 'explicit rate limit in title'
fixture_title='Quota exhausted' fixture_summary=''
expect success 'explicit exhaustion with provenance'
fixture_repo=example/fork
expect pending 'no provenance fallback for fork' 'try coderabbit (@coderabbitai review) or a maintainer skip'
fixture_repo=$REPO

fixture_body=''
expect pending 'missing provenance'
fixture_body=$provenance
fixture_conclusion=skipped fixture_title='Review skipped'
expect pending 'skipped review'
fixture_summary='Out of credits'
expect success 'skipped for exhaustion'
fixture_summary='See the quota documentation'
expect pending 'skipped with quota discussion'
fixture_conclusion=action_required fixture_title='Review required'
fixture_summary='Incorrect rate-limit handling'
expect failure 'action required for a finding'
fixture_summary='Rate limit exceeded'
expect success 'action required for exhaustion'
fixture_summary='Review unavailable. <!-- heydeer:insufficient_credits -->'
expect success 'explicit HeyDeer credit marker'
fixture_title='Review required: out of credits'
expect success 'action required with reason and credit marker'
fixture_conclusion=skipped fixture_title='Review skipped'
expect success 'skipped with HeyDeer credit marker'
fixture_title='Review skipped: usage limit reached'
expect success 'skipped with reason and credit marker'
fixture_annotations=1
expect pending 'skip with annotations cannot use the credit marker'
fixture_annotations=0 fixture_summary='See usage documentation'
expect pending 'skip reason without a credit marker or explicit summary'
fixture_conclusion=cancelled fixture_title='Review canceled' fixture_summary='Quota exhausted'
expect success 'cancelled for exhaustion'
fixture_summary='Rate-limit tests changed'
expect pending 'cancelled with quota discussion'
fixture_conclusion=neutral fixture_title='Review incomplete' fixture_summary='Quota handling needs clarification'
expect failure 'neutral with quota discussion'
fixture_conclusion=failure fixture_title='Quota exhausted' fixture_summary=''

fixture_body=$(printf '![\n%s\n](example.png)' "$provenance")
expect pending 'image alt text'
fixture_body=$(printf 'Review | Note\n--- | ---\n%s | Example' "$provenance")
expect pending 'table cell'
fixture_body='Reviewed with review-loop: 1 round with Example\_Model'
expect success 'escaped underscore in reviewer name'
for name in '~~Example~~' 'Ex~~ample~~' '~Example~'; do
  fixture_body="Reviewed with review-loop: 1 round with $name"
  expect pending "strikethrough in reviewer name $name"
done
fixture_body="Reviewed with review-loop: 2 rounds with ~~Example~~$provenance"
expect pending 'a later node cannot validate the start of the line'
for tag in del code; do
  fixture_body=$(printf 'Notes <%s>\n%s\n</%s>' "$tag" "$provenance" "$tag")
  expect pending "provenance inside inline $tag"
  fixture_body=$(printf 'Notes <%s>example</%s>\n%s' "$tag" "$tag" "$provenance")
  expect success "provenance after closed $tag"
done
fixture_body=$(printf 'Notes <br>\n%s' "$provenance")
expect success 'provenance after a line break'
for separator in $'\xc2\xa0' '&nbsp;'; do
  fixture_body="$provenance${separator}**high**"
  expect success 'nonbreaking space after reviewer name'
done
fixture_body='Reviewed with review-loop: 1 round with Example on **high**'
expect success 'formatting after a plain reviewer name'
fixture_body='Reviewed with review-loop: 2 rounds with <!-- Example -->'
expect pending 'hidden reviewer name'
fixture_body=$(printf '<div>\n%s\n</div>' "$provenance")
expect pending 'raw HTML block'
fixture_body=$(printf '<div>Example</div>\n\n%s' "$provenance")
expect success 'Markdown paragraph after raw HTML'
fixture_body=$(printf '<!--\n~~~~md\n~~~\n-->\n%s' "$provenance")
expect success 'commented example before visible provenance'
fixture_body=$(printf '<!--\n%s\n-->' "$provenance")
expect pending 'commented provenance'
fixture_body=$(printf 'Notes <!-- example\n%s\n-->' "$provenance")
expect pending 'inline comment hides provenance'
fixture_body=$(printf 'Notes <!-- one --> and <!-- two\n%s\n-->' "$provenance")
expect pending 'second inline comment hides provenance'
fixture_body=$(printf 'Notes <!-- draft -- example\n%s\n-->' "$provenance")
expect pending 'inline comment with adjacent hyphens'
for literal in '# Notes <!--' 'Notes \<!--' "Notes \`<!--\`"; do
  fixture_body=$(printf '%s\n%s\n-->' "$literal" "$provenance")
  expect success "visible provenance after $literal"
done
fixture_body=$(printf 'Notes\n  %s' "$provenance")
expect pending 'provenance must begin in the first column'
fixture_body=$(printf 'Notes <!-- example\n-->\n%s' "$provenance")
expect success 'visible provenance after an inline comment'
fixture_body=$(printf 'Notes <!--\n\n%s\n-->' "$provenance")
expect success 'inline comment cannot span paragraphs'
fixture_body=$(printf 'Notes <!--\n~~~~\n-->\n%s' "$provenance")
expect pending 'fence interrupts an inline comment'
fixture_body=$(printf '~~~~\n<!--\n~~~~\n%s' "$provenance")
expect success 'comment opener inside a fence'

for fence in '````' '~~~~'; do
  if [[ $fence == ~* ]]; then other='````'; else other='~~~~'; fi
  for closer in "${fence:0:3}" "$other" "${fence}text" "    $fence" "$fence trailing"; do
    fixture_body=$(printf '%sjson\n%s\n%s' "$fence" "$closer" "$provenance")
    expect pending "invalid closer [$closer] for $fence"
  done
  for closer in "$fence" "   $fence${fence:0:1}  " "$fence"$'\t'; do
    fixture_body=$(printf '%sjson\r\n%s\r\n%s' "$fence" "$closer" "$provenance")
    expect success "valid closer [$closer] for $fence"
  done
done

SKIP_COMMAND=true fixture_repo=example/fork fixture_title='Changes requested' fixture_body=''
event() {
  jq -n --arg type "$1" --argjson app "$2" --arg sender "${3:-reviewer}" \
    '{sender:{login:$sender,type:"User"},comment:{user:{login:"reviewer",type:$type},
      body:"/ai-review skip",author_association:"MEMBER",performed_via_github_app:$app}}' > "$GITHUB_EVENT_PATH"
}
event User null
for fixture_permission in admin maintain write; do expect success "skip by $fixture_permission"; done
for fixture_permission in read triage none error; do expect failure "ignore skip by $fixture_permission"; done
fixture_permission='write'
event User null editor
expect failure 'ignore edits by another user'
event Bot null
expect failure 'ignore bot skip'
event User '{"slug":"example-app"}'
expect failure 'ignore app skip'
SKIP_COMMAND=false fixture_labels='[{"name":"ai-review-skip"}]'
expect success 'skip label by writer'
fixture_permission='read'
expect failure 'ignore label by reader'

fixture_dir=$here/fixtures/ai-review-gate/pr177
SKIP_COMMAND=false REVIEWER=heydeer REPO=OttoOps/opendyv PR=$(jq -r .issue.number "$fixture_dir/event.json")
expect success '#177 replay: Codex state edit on head 8679d87' 'Codex reviewed 8679d87'

echo "$cases cases, $failures failures"
exit "$failures"
