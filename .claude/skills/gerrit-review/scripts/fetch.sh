#!/usr/bin/env bash
# shellcheck source-path=SCRIPTDIR
# Fetches a patch set's commit, and its parent, into the current repository
# and prints the commit's hash. It leaves no ref behind: use the hash. It
# stops first if the review's own rules here aren't main's (gerrit.sh).
#
#   fetch.sh CHANGE PATCHSET
# shellcheck source=gerrit.sh
. "$(dirname "$0")/gerrit.sh"
change_arg "${1:-}" "PATCHSET"
case "${2:-}" in "" | *[!0-9]*) echo "usage: $(basename "$0") CHANGE PATCHSET" >&2; exit 2 ;; esac
review_on_main
nn=$(printf '%02d' $(($1 % 100)))
# A ref of this process's own, not FETCH_HEAD, which a review running beside
# this one in the same checkout may be reading; the fetch leaves FETCH_HEAD
# alone.
ref=refs/review-fetch/$$
# Fetches running side by side in one checkout can meet on .git/shallow.lock;
# that one failure is worth a retry.
for try in 1 2 3 4 5; do
  if err=$(git fetch -q --no-tags --no-write-fetch-head --depth=2 "$repo_url" \
    "+refs/changes/$nn/$1/$2:$ref" 2>&1); then
    break
  fi
  case $err in *shallow.lock*) [ "$try" -lt 5 ] && sleep "$try" && continue ;; esac
  git update-ref -d "$ref" 2> /dev/null || true
  printf '%s\n' "$err" >&2
  exit 1
done
rev=$(git rev-parse "$ref")
git update-ref -d "$ref"
echo "$rev"
