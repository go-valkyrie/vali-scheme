#!/usr/bin/env bash
# shellcheck source-path=SCRIPTDIR
# What PATCHSET changed since the last patch set a review voted on (or the
# one before it, if none was): for following up earlier threads, after
# you've reviewed the whole change. Writes the diff to a file and prints
# which patch set it compares with, where the file is, and a summary of the
# files changed.
#
# When both patch sets sit on the same parent the diff is a plain one;
# when PATCHSET was rebased, it's a `git range-diff` of the two commits, so
# what the rebase brought in from main doesn't show up as the change's.
#
#   interdiff.sh CHANGE PATCHSET
# shellcheck source=gerrit.sh
. "$(dirname "$0")/gerrit.sh"
change_arg "${1:-}" "PATCHSET"
case "${2:-}" in "" | *[!0-9]*) echo "usage: $(basename "$0") CHANGE PATCHSET" >&2; exit 2 ;; esac
change=$1 new_ps=$2

if [ "$new_ps" -le 1 ]; then
  echo "Patch set 1 is the first: there is nothing to compare it with."
  exit 0
fi

# The latest earlier patch set with a review vote. An upload message lists
# the votes it copied ("Copied Votes: * Code-Review-1"), so only a message
# that starts with the vote counts.
messages=$(gerrit "changes/$project_id~$change/messages")
old_ps=$(jq -r --argjson new "$new_ps" '
  [.[] | select(._revision_number < $new)
       | select(.message | test("^Patch Set [0-9]+:[^\n]*Code-Review[-+]?[0-9]"))
       | ._revision_number] | max // empty' <<< "$messages")
how="the last patch set a review voted on"
if [ -z "$old_ps" ]; then
  old_ps=$((new_ps - 1))
  how="the one before; no earlier patch set has a review vote"
fi

fetch() { "$(dirname "$0")/fetch.sh" "$change" "$1"; }
old=$(fetch "$old_ps")
new=$(fetch "$new_ps")

out=$(mktemp -d)/interdiff-$change-$old_ps-$new_ps.diff
if [ "$(git rev-parse "$old^")" = "$(git rev-parse "$new^")" ]; then
  kind="diff"
  git diff "$old" "$new" > "$out"
  stat=$(git diff --stat "$old" "$new")
else
  kind="range-diff (patch set $new_ps was rebased)"
  git range-diff --no-color "$old^!" "$new^!" > "$out"
  # A stat between the two commits would count what the rebase brought in
  # from main as the patch set's, so name the files instead.
  stat="Files either patch set touches (the range-diff says which changed):
$({ git diff --name-only "$old^" "$old"; git diff --name-only "$new^" "$new"; } | sort -u | sed 's/^/ /')"
fi

echo "Patch set $new_ps against patch set $old_ps, $how."
echo "The $kind is in $out ($(wc -l < "$out" | tr -d ' ') lines); read the parts you need."
echo
echo "$stat"
