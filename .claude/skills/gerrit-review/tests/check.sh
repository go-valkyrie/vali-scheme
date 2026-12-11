#!/usr/bin/env bash
# Tests how review.sh builds the summary from its parts and what `review.sh
# check` asks of them: the summary it writes, the parts it refuses, and the
# rules of SKILL.md's Review format that check holds. Run it from anywhere;
# it needs bash and jq, and no network.
#
#   .claude/skills/gerrit-review/tests/check.sh
set -euo pipefail

review=$(cd "$(dirname "$0")/../scripts" && pwd)/review.sh
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export REVIEW_DIR=$tmp
failed=0 ran=0

fail() { failed=$((failed + 1)); echo "FAIL: $*"; }
# A fresh answer, as `review.sh init` starts it, without the fetch.
fresh() {
  echo '{"change": 1, "patchset": 1, "rev": "0", "files": {}, "threads": []}' > "$tmp/context.json"
  jq -n '{review: "", codeReview: null, verdict: "", opening: "", comments: [],
    sections: {"Blocking": [], "Disagreements": [], "Checked": [], "Not blocking": []}}' > "$tmp/answer.json"
}
r() { "$review" "$@" > "$tmp/out" 2>&1; }
# expect pass|fail NAME: what `review.sh check` does with the answer as it is.
expect() {
  ran=$((ran + 1))
  local got
  if r check; then got=pass; else got=fail; fi
  [ "$got" = "$1" ] || { fail "$2: check should $1, but it did $got:"; sed 's/^/  /' "$tmp/out"; }
}
# refused NAME COMMAND...: the command must refuse its input.
refused() {
  ran=$((ran + 1))
  local name=$1
  shift
  if "$review" "$@" > "$tmp/out" 2>&1; then fail "$name: review.sh $* should refuse"; fi
}

# A complete -1, and the summary review.sh writes for it.
fresh
r vote -1
r opening <<< 'Patch set 2 settles thread 1.'
r verdict <<< 'A bug.'
r add blocking <<< '`a:1`: the bug. See the inline comment.'
r add disagreements <<< 'Thread 2: still disagree.'
r add checked <<< 'A check that holds.'
r add checked <<< 'Related work: none.'
r add not-blocking <<< 'Nit: `a:2`: a typo.'
expect pass "a -1 with every section"
ran=$((ran + 1))
want='Patch set 2 settles thread 1.

**Code-Review -1:** A bug.

**Blocking**
- `a:1`: the bug. See the inline comment.

**Disagreements**
- Thread 2: still disagree.

**Checked**
- A check that holds.
- Related work: none.

**Not blocking**
- Nit: `a:2`: a typo.'
[ "$(jq -r .review "$tmp/answer.json")" = "$want" ] || fail "the summary isn't the one SKILL.md's format gives:
$(jq -r .review "$tmp/answer.json")"

r remove disagreements 1
ran=$((ran + 1))
[[ $(jq -r .review "$tmp/answer.json") != *Disagreements* ]] || fail "an emptied section stays in the summary"

# The vote's sign, and a 0 or +1 without the sections a -1 needs.
fresh
r vote 1
r verdict <<< 'Ready.'
r add checked <<< 'A check.'
expect pass "a +1 with Checked"
ran=$((ran + 1))
[[ $(jq -r .review "$tmp/answer.json") == "**Code-Review +1:** Ready."* ]] || fail "a +1's verdict line doesn't read **Code-Review +1:**"
r vote 0
expect pass "a 0 with Checked"
ran=$((ran + 1))
[[ $(jq -r .review "$tmp/answer.json") == "**Code-Review 0:** Ready."* ]] || fail "changing the vote doesn't rewrite the verdict line"

# What check holds.
r add blocking <<< 'x.'
expect fail "Blocking under 0"
r vote 1
expect fail "Blocking under +1"
r remove blocking 1
r vote -1
expect fail "a -1 with no Blocking lines"
fresh
r vote 1
r verdict <<< 'Ready.'
expect fail "no Checked lines"
fresh
r vote 1
r add checked <<< 'A check.'
expect fail "no verdict"
fresh
r verdict <<< 'Ready.'
r add checked <<< 'A check.'
expect fail "no vote"
r vote 1
jq '.review += "\n\n**Code-Review -1:** hidden."' "$tmp/answer.json" > "$tmp/edited" && mv "$tmp/edited" "$tmp/answer.json"
expect fail "a summary edited by hand"

# Parts it refuses.
fresh
refused "a verdict of two lines" verdict <<< $'Ready.\nMore.'
refused "a line with a CR in it" add checked <<< $'A check.\rMore.'
refused "an empty line" add checked <<< '   '
refused "an unknown section" add evil <<< 'x.'
refused "removing a line that isn't there" remove checked 1
refused "a vote of 2" vote 2

if [ "$failed" -gt 0 ]; then
  echo "$failed of $ran cases failed"
  exit 1
fi
echo "all $ran cases passed"
