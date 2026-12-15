#!/usr/bin/env bash
set -euo pipefail

command -v cmark-gfm >/dev/null || { echo "Install cmark-gfm to run the offline tests" >&2; exit 1; }
workflow=$(dirname "$0")/../workflows/ai-review-gate.yml
RUNNER_TEMP=$(mktemp -d)
trap 'rm -rf "$RUNNER_TEMP"' EXIT
GITHUB_EVENT_PATH=$RUNNER_TEMP/event.json
sed -n '/^        run: |$/,$ { s/^          //p; }' "$workflow" > "$RUNNER_TEMP/gate.sh"
default=$(sed -n "s/.*REVIEWER: .*vars.AI_REVIEWER || '\([^']*\)'.*/\1/p" "$workflow")

export REPO=example/project PR=1 RUNNER_TEMP GITHUB_EVENT_PATH REVIEWER SKIP_COMMAND
export fixture_repo fixture_labels fixture_permission fixture_body fixture_title fixture_summary fixture_conclusion
export fixture_text='' fixture_annotations=0
provenance='Reviewed with review-loop: 2 rounds with Example'
failures=0
cases=0

cat > "$RUNNER_TEMP/gh" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
route='' filter='.'
for arg in "$@"; do
  case $arg in
    repos/*) route=${arg#repos/"$REPO"/} ;;
    --jq) filter=${!#} ;;
    state=*) printf '%s\n' "${arg#state=}" >> "$RUNNER_TEMP/status" ;;
  esac
done
case $route in
  pulls/1)
    jq -n --arg body "$fixture_body" --arg repo "$fixture_repo" --argjson labels "$fixture_labels" \
      '{head:{sha:"abc1234",repo:{full_name:$repo}},user:{login:"author",type:"User"},$body,$labels}'
    exit ;;
  collaborators/author/permission) data='{"permission":"write"}' ;;
  collaborators/reviewer/permission)
    if [[ $fixture_permission == error ]]; then exit 1; fi
    data="{\"permission\":\"$fixture_permission\"}" ;;
  issues/1/events*)
    data='[{"id":1,"event":"labeled","label":{"name":"ai-review-skip"},"actor":{"login":"reviewer","type":"User"}}]' ;;
  commits/abc1234/check-runs)
    data=$(jq -n --arg title "$fixture_title" --arg summary "$fixture_summary" --arg conclusion "$fixture_conclusion" \
      --arg text "$fixture_text" --argjson annotations_count "$fixture_annotations" \
      '{check_runs:[{app:{slug:"heydeer"},status:"completed",$conclusion,output:{$title,$summary,$text,$annotations_count}}]}') ;;
  pulls/1/reviews)
    data='[{"user":{"login":"coderabbitai[bot]"},"commit_id":"abc1234","state":"APPROVED"}]' ;;
  statuses/abc1234) exit ;;
  *) echo "Unexpected gh call: $*" >&2; exit 1 ;;
esac
jq -r "$filter" <<<"$data"
MOCK
chmod +x "$RUNNER_TEMP/gh"
export PATH="$RUNNER_TEMP:$PATH"

expect() {
  local expected=$1 name=$2 actual
  : > "$RUNNER_TEMP/status"
  bash "$RUNNER_TEMP/gate.sh" > "$RUNNER_TEMP/log"
  actual=$(cat "$RUNNER_TEMP/status")
  ((cases+=1))
  if [[ $actual != "$expected" ]]; then
    echo "FAIL $name: expected $expected, got $actual"
    cat "$RUNNER_TEMP/log"
    ((failures+=1))
  fi
}

REVIEWER=$default SKIP_COMMAND=false fixture_permission='write' fixture_repo=$REPO fixture_labels='[]'
fixture_body=$provenance fixture_conclusion=failure fixture_title='Changes requested' fixture_summary='Fix the quota handling'
expect failure 'default reviewer rejects'
fixture_conclusion=success
expect success 'default reviewer accepts'
fixture_conclusion=failure
REVIEWER=coderabbit
expect success 'configured CodeRabbit'
REVIEWER=heydeer,coderabbit
expect failure 'HeyDeer rejection overrides CodeRabbit approval'
REVIEWER=heydeer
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
expect pending 'no provenance fallback for fork'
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

echo "$cases cases, $failures failures"
exit "$failures"
