#!/usr/bin/env bash
# Tests `review.sh check`'s hold on the summary's shape: answers it must
# take, and answers it must refuse, among them whitespace and headings that
# Markdown hides or renders but a line-anchored match would miss. Run it from
# anywhere; it needs bash, jq and node, and no network.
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
zwsp=$(printf '\342\200\213') # U+200B, a zero-width space
bom=$(printf '\357\273\277')  # U+FEFF, a byte order mark
nbsp=$(printf '\302\240')      # U+00A0, a no-break space
minus=$(printf '\342\210\222') # U+2212, a minus sign
fence='```'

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
expect pass "a **Code-Reviewers** line is no verdict" 1 "**Code-Review +1:** Ready.

$checked
**Code-Reviewers** were asked."
expect pass "fenced code holds no heading, section or verdict" 1 "**Code-Review +1:** Ready.

$checked

**Not blocking**
- \`a:1\`: a note:
  $fence
  # retry
  **Summary**
  **Code-Review -1:** quoted.
  Blocking
  ---
  $fence"
expect pass "a thematic break after a blank line" 1 "**Code-Review +1:** Ready.

$checked

---"
expect pass "an issue number at a line's start" 1 "**Code-Review +1:** Ready.

$checked
#70, which it cites, is described as it stands."
expect pass "a rule after a Checked bullet is no heading" 1 "**Code-Review +1:** Ready.

**Checked**
- A check.
---"
expect pass "bold that starts a bullet is no section" 1 "**Code-Review +1:** Ready.

$checked

**Not blocking**
- **Thread 4**: a leftover."

# The verdict.
expect fail "no verdict" 1 "$checked"
expect fail "verdict only" 1 "**Code-Review +1:** Ready."
expect fail "two verdicts" 1 "**Code-Review +1:** Ready.
**Code-Review -1:** Not ready.

$checked"
expect fail "a second verdict behind a leading space" 1 "**Code-Review +1:** Ready.
 **Code-Review -1:** hidden.

$checked"
expect fail "a 0 verdict under vote 1" 1 "**Code-Review 0:** Partial.

$checked"
expect fail "a -1 verdict under vote 0" 0 "**Code-Review -1:** A bug.

$checked"
expect fail "a +1 verdict under vote -1" -1 "**Code-Review +1:** Ready.

**Blocking**
- x.

$checked"
expect fail "a second verdict after a lone CR" 1 "**Code-Review +1:** Ready.$cr**Code-Review -1:** hidden.

$checked"
expect fail "a second verdict behind a BOM" 1 "**Code-Review +1:** Ready.
$bom**Code-Review -1:** hidden.

$checked"
expect fail "a second verdict in __bold__" 1 "**Code-Review +1:** Ready.
__Code-Review -1:__ hidden.

$checked"
expect fail "malformed verdict" 1 "**Code-Review: +1** Ready.

$checked"
expect fail "verdict in __bold__" 1 "__Code-Review +1:__ Ready.

$checked"
expect fail "verdict with no sentence" 1 "**Code-Review +1:**

$checked"
expect fail "verdict with no space before its sentence" 1 "**Code-Review +1:**. Ready.

$checked"
expect fail "verdict of +2" 1 "**Code-Review +2:** Ready.

$checked"
expect fail "verdict after the sections" 1 "$checked

**Code-Review +1:** Ready."
expect fail "verdict inside a line" 1 "Verdict: **Code-Review +1:** Ready.

$checked"
expect fail "a second verdict with two spaces" 1 "**Code-Review +1:** Ready.
**Code-Review  -1:** hidden.

$checked"
expect fail "a second verdict spelled Code-Review: -1" 1 "**Code-Review +1:** Ready.
**Code-Review: -1** hidden.

$checked"
expect fail "a second verdict with a no-break space" 1 "**Code-Review +1:** Ready.
**Code-Review$nbsp-1:** hidden.

$checked"
expect fail "a second verdict with a minus sign" 1 "**Code-Review +1:** Ready.
**Code-Review ${minus}1:** hidden.

$checked"
expect fail "a second verdict in *italics*" 1 "**Code-Review +1:** Ready.
*Code-Review -1:* hidden.

$checked"
expect fail "a second verdict in a quote" 1 "**Code-Review +1:** Ready.

> **Code-Review -1:** hidden.

$checked"
expect fail "the only verdict in a quote" 1 "> **Code-Review +1:** Ready.

$checked"

# Code: what Gerrit shows as code holds nothing, and nothing else is code.
expect fail "a second verdict after inline code of three backticks" 1 "**Code-Review +1:** Ready.
\`\`\`x\`\`\` is inline code.
**Code-Review -1:** hidden.

$checked"
expect fail "a second verdict after a backtick line that isn't a fence" 1 "**Code-Review +1:** Ready.
\`\`\`a\`
**Code-Review -1:** hidden.

$checked"
expect fail "a second verdict after an indented code line of backticks" 1 "**Code-Review +1:** Ready.

    $fence

**Code-Review -1:** hidden.

$checked"
expect fail "a second verdict after backticks behind a zero-width space" 1 "**Code-Review +1:** Ready.
$zwsp$fence
**Code-Review -1:** hidden.

$checked"
expect fail "a second verdict after a fence with ~~~ inside" 1 "**Code-Review +1:** Ready.

$fence
~~~
$fence
**Code-Review -1:** hidden.

$checked"
expect fail "## Blocking after a fence with ~~~ inside" 1 "**Code-Review +1:** Ready.

$fence
~~~
$fence
## Blocking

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
expect fail "Blocking after a lone CR under +1" 1 "**Code-Review +1:** Ready.$cr**Blocking**
- x.

$checked"
expect fail "__Blocking__ under +1" 1 "**Code-Review +1:** Ready.

__Blocking__
- x.

$checked"
expect fail "***Blocking*** under +1" 1 "**Code-Review +1:** Ready.

***Blocking***
- x.

$checked"
expect fail "Blocking behind a zero-width space under +1" 1 "**Code-Review +1:** Ready.

$zwsp**Blocking**
- x.

$checked"
expect fail "Blocking behind a BOM under +1" 1 "**Code-Review +1:** Ready.

$bom**Blocking**
- x.

$checked"
expect fail "setext heading over dashes" 1 "**Code-Review +1:** Ready.

Blocking
-----
- x.

$checked"
expect fail "setext heading over equals signs" 1 "**Code-Review +1:** Ready.

Blocking
===

$checked"
expect fail "# heading" 1 "# Review
**Code-Review +1:** Ready.

$checked"
expect fail "**_Blocking_** under +1" 1 "**Code-Review +1:** Ready.

**_Blocking_**
- x.

$checked"
expect fail "_**Blocking**_ under +1" 1 "**Code-Review +1:** Ready.

_**Blocking**_
- x.

$checked"
expect fail "Blocking in a quote under +1" 1 "**Code-Review +1:** Ready.

> **Blocking**
> - x.

$checked"
expect fail "Blocking in a table under +1" 1 "**Code-Review +1:** Ready.

| **Blocking** |
| --- |
| x |

$checked"
expect fail "## Blocking in a quote" 1 "**Code-Review +1:** Ready.

> ## Blocking

$checked"
expect fail "# Blocking in a list item" 1 "**Code-Review +1:** Ready.

- # Blocking

$checked"
expect fail "unknown section" 1 "**Code-Review +1:** Ready.

**Evil**
- x.

$checked"
expect fail "unknown section in __bold__" 1 "**Code-Review +1:** Ready.

__Evil__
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
expect fail "an empty Checked section" 1 "**Code-Review +1:** Ready.

**Checked**

**Not blocking**
- a note."
expect fail "a Checked section whose bullet is a rule" 1 "**Code-Review +1:** Ready.

**Checked**
* * *"
expect fail "a Checked section of prose, no bullets" 1 "**Code-Review +1:** Ready.

**Checked**
Things held up."
expect fail "a -1 with no Blocking section" -1 "**Code-Review -1:** A bug.

$checked"

if [ "$failed" -gt 0 ]; then
  echo "$failed of $ran cases failed"
  exit 1
fi
echo "all $ran cases passed"
