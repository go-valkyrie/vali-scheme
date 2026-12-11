#!/usr/bin/env bash
# Tests `review.sh check`'s hold on the summary's shape: answers it must
# take, and answers it must refuse, among them whitespace and headings that
# Markdown hides or renders but a line-anchored match would miss. Run it from
# anywhere; it needs bash and jq, and no network.
#
#   .claude/skills/gerrit-review/tests/check.sh
set -euo pipefail

review=$(cd "$(dirname "$0")/../scripts" && pwd)/review.sh
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
failed=0 ran=0

# expect pass|fail NAME VOTE SUMMARY
expect() {
  local want=$1 name=$2 vote=$3 summary=$4 got
  ran=$((ran + 1))
  jq -n --arg s "$summary" --argjson v "$vote" '{review: $s, codeReview: $v, comments: []}' > "$tmp/answer.json"
  if REVIEW_DIR=$tmp "$review" check "$tmp/answer.json" > "$tmp/out" 2>&1; then got=pass; else got=fail; fi
  if [ "$got" != "$want" ]; then
    failed=$((failed + 1))
    echo "FAIL: $name: check should $want, but it did $got:"
    sed 's/^/  /' "$tmp/out"
  fi
}

checked='**Checked**
- A check that holds.
- Related work: none.'
cr=$(printf '\r')
tab=$(printf '\t')

# Answers in the review format.
expect pass "+1 with Checked" 1 "**Code-Review +1:** Ready.

$checked"
expect pass "+1 with Checked and Not blocking" 1 "**Code-Review +1:** Ready.

$checked

**Not blocking**
- \`a:1\`: a note."
expect pass "-1 with every section" -1 "**Code-Review -1:** A bug.

**Blocking**
- \`a:1\`: the bug. See the inline comment.

**Disagreements**
- Thread 2: still disagree.

$checked

**Not blocking**
- Nit: \`a:2\`: a typo."
expect pass "0 with Checked" 0 "**Code-Review 0:** Didn't cover b.

$checked"
expect pass "thread status before the verdict, as a re-review has it" 1 "Patch set 2 settles both threads.

**Code-Review +1:** Ready.

$checked"
expect pass "CRLF line endings" 1 "**Code-Review +1:** Ready.$cr
$cr
**Checked**$cr
- A check.$cr"
expect pass "an issue number at a line's start" 1 "**Code-Review +1:** Ready.

$checked
#70, which it cites, is described as it stands."

# The verdict.
expect fail "no verdict" 1 "$checked"
expect fail "verdict only" 1 "**Code-Review +1:** Ready."
expect fail "two verdicts" 1 "**Code-Review +1:** Ready.
**Code-Review -1:** Not ready.

$checked"
expect fail "a second verdict behind a leading space" 1 "**Code-Review +1:** Ready.
 **Code-Review -1:** hidden.

$checked"
expect fail "verdict disagrees with the vote" 1 "**Code-Review -1:** A bug.

**Blocking**
- x.

$checked"
expect fail "malformed verdict" 1 "**Code-Review: +1** Ready.

$checked"

# The sections.
expect fail "Blocking under +1" 1 "**Code-Review +1:** Ready.

**Blocking**
- x.

$checked"
expect fail "Blocking under 0" 0 "**Code-Review 0:** Partial.

**Blocking**
- x.

$checked"
expect fail "Blocking with a trailing space under +1" 1 "**Code-Review +1:** Ready.

**Blocking** 
- x.

$checked"
expect fail "Blocking with a trailing tab under +1" 1 "**Code-Review +1:** Ready.

**Blocking**$tab
- x.

$checked"
expect fail "Blocking with a trailing CR under +1" 1 "**Code-Review +1:** Ready.

**Blocking**$cr
- x.

$checked"
expect fail "Blocking with a leading space under +1" 1 "**Code-Review +1:** Ready.

 **Blocking**
- x.

$checked"
expect fail "Blocking with text after it on its line under +1" 1 "**Code-Review +1:** Ready.

**Blocking** - \`a:1\`: x.

$checked"
expect fail "## Blocking heading under +1" 1 "**Code-Review +1:** Ready.

## Blocking
- x.

$checked"
expect fail "# heading" 1 "# Review
**Code-Review +1:** Ready.

$checked"
expect fail "unknown section" 1 "**Code-Review +1:** Ready.

**Evil**
- x.

$checked"
expect fail "unknown section with a trailing space" 1 "**Code-Review +1:** Ready.

**Evil** 
- x.

$checked"
expect fail "duplicate section" 1 "**Code-Review +1:** Ready.

$checked

$checked"
expect fail "sections out of order" -1 "**Code-Review -1:** A bug.

$checked

**Blocking**
- x."
expect fail "no Checked section" 1 "**Code-Review +1:** Ready.

**Not blocking**
- a note."

if [ "$failed" -gt 0 ]; then
  echo "$failed of $ran cases failed"
  exit 1
fi
echo "all $ran cases passed"
