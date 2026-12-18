#!/usr/bin/env bash
# shellcheck source-path=SCRIPTDIR
# The jq filters name jq's variables ($t, $m, ...), not the shell's.
# shellcheck disable=SC2016
# Builds a review answer one command at a time, checking each as it goes, so
# no one writes the answer's JSON by hand. The answer is what gets posted to
# Gerrit: {review, codeReview, comments}, in .review/answer.json at the
# repository's root (REVIEW_DIR moves it).
#
#   review.sh init [--force] CHANGE PATCHSET [REV]   (or CHANGE,PATCHSET)
#                                          start an answer; fetches REV if needed,
#                                          and main, so it needs the network
#   review.sh threads                      the earlier threads, numbered
#   review.sh reply N [--resolved | --unresolved]   message on stdin
#   review.sh comment PATH LINE|- [--resolved | --unresolved]   message on stdin
#   review.sh drop K                       remove comment K (as `show` numbers it)
#   review.sh vote -1|0|1
#   review.sh verdict                      the verdict's one sentence, on stdin
#   review.sh opening                      a re-review's opening line, on stdin
#   review.sh add SECTION                  one line under SECTION, on stdin:
#                                          blocking, disagreements, checked
#                                          or not-blocking
#   review.sh remove SECTION K             remove line K of SECTION
#   review.sh show                         the answer as it stands
#   review.sh check [FILE]                 is it complete and well formed
#
# review.sh writes the summary (`review`) from the vote, the verdict, the
# opening and the sections' lines, so its Markdown is right by construction.
#
# A reply goes on the thread's latest comment, on that comment's patch set,
# file and line; a new comment goes on this patch set. Without a flag, a
# reply leaves the thread as it is and a new comment opens one (unresolved).
# shellcheck source=gerrit.sh
. "$(dirname "$0")/gerrit.sh"

here=$(cd "$(dirname "$0")" && pwd)
dir=${REVIEW_DIR:-$(git rev-parse --show-toplevel 2> /dev/null || pwd)/.review}
context="$dir/context.json"
answer="$dir/answer.json"
max_message=8000
max_comments=100

die() { echo "review.sh: $*" >&2; exit 1; }
need() { [ -f "$context" ] && [ -f "$answer" ] || die "no answer started here: run \`review.sh init CHANGE PATCHSET\` first"; }
message() {
  [ -t 0 ] && die "give the message on stdin (a heredoc, say)"
  local text
  text=$(cat)
  [ -n "${text//[[:space:]]/}" ] || die "the message is empty"
  [ "${#text}" -le "$max_message" ] || die "the message is ${#text} characters; at most $max_message"
  printf '%s' "$text"
}
resolved_flag() {
  case "${1:-}" in
    --resolved) echo true ;;
    --unresolved) echo false ;;
    "") echo "$2" ;;
    *) die "unknown flag $1: use --resolved or --unresolved" ;;
  esac
}
# The summary, written from the answer's parts: the opening, the verdict
# line, then each section that has lines, in SKILL.md's order.
sections='["Blocking", "Disagreements", "Checked", "Not blocking"]'
render='def render: .review = ([
    (.opening | select(. != "")),
    (select(.codeReview != null and .verdict != "")
      | "**Code-Review \(if .codeReview == 1 then "+1" else .codeReview end):** \(.verdict)"),
    (.sections as $s | '"$sections"'[] | . as $name | $s[$name]
      | select(length > 0) | "**\($name)**\n" + (map("- " + .) | join("\n")))
  ] | join("\n\n"));'
# Applies a jq filter, its last argument, to the answer, and writes the
# summary again.
update() {
  local tmp filter=${*: -1}
  tmp=$(mktemp "$dir/answer.XXXXXX")
  jq "${@:1:$#-1}" "$render ($filter) | render" "$answer" > "$tmp" && mv "$tmp" "$answer"
}
# One line of the summary, on stdin.
line() {
  local text
  # In a command substitution errexit is off, so stop on message's refusal.
  text=$(message) || exit 1
  case $text in *$'\n'* | *$'\r'*) die "give $1 as one line" ;; esac
  printf '%s' "$text"
}
section_name() {
  case "${1:-}" in
    blocking) echo Blocking ;;
    disagreements) echo Disagreements ;;
    checked) echo Checked ;;
    not-blocking) echo "Not blocking" ;;
    *) die "SECTION is blocking, disagreements, checked or not-blocking" ;;
  esac
}
room() {
  [ "$(jq '.comments | length' "$answer")" -lt "$max_comments" ] || die "the answer has $max_comments comments already, Gerrit's limit"
}

cmd=${1:-}
[ $# -gt 0 ] && shift
case "$cmd" in
  init)
    force=false
    if [ "${1:-}" = --force ]; then force=true; shift; fi
    # CHANGE,PATCHSET, as the skill is given it, or CHANGE PATCHSET.
    case "${1:-}" in
      *,*) set -- "${1%%,*}" "${1#*,}" "${@:2}" ;;
    esac
    change_arg "${1:-}" "PATCHSET [REV]"
    case "${2:-}" in "" | *[!0-9]*) die "usage: review.sh init CHANGE,PATCHSET [REV], or CHANGE PATCHSET [REV]" ;; esac
    rev=${3:-}
    fetched=
    if [ -z "$rev" ] || ! git cat-file -e "$rev^{commit}" 2> /dev/null; then
      fetched=$("$here/fetch.sh" "$1" "$2")
      [ -z "$rev" ] || [ "$fetched" = "$(git rev-parse "$rev" 2> /dev/null || echo "$rev")" ] ||
        [ "$fetched" = "$rev" ] || die "patch set $1,$2 is $fetched, not $rev"
      rev=$fetched
    fi
    rev=$(git rev-parse "$rev^{commit}")
    # fetch.sh checked this when it ran; a commit already here skips it.
    [ -n "${fetched:-}" ] || review_on_main
    mkdir -p "$dir"
    if ! $force && [ -f "$answer" ] &&
      jq -e '.review != "" or .codeReview != null or (.comments | length) > 0' "$answer" > /dev/null 2>&1; then
      die "an answer is already in progress here (\`review.sh show\`); run \`review.sh init --force ...\` to start over"
    fi
    # The files the change has at REV, with their line counts; deleted files
    # can't take a comment on this side.
    files='{}'
    while IFS= read -r path; do
      lines=$(git show "$rev:$path" 2> /dev/null | wc -l | tr -d ' ') || continue
      files=$(jq --arg p "$path" --argjson n "$lines" '. + {($p): $n}' <<< "$files")
    done < <(git diff --name-only --diff-filter=d "$rev^" "$rev")
    # Threads, numbered by when they started, so the numbers stay the same
    # as new threads are added after them.
    if ! history=$("$here/history.sh" "$1"); then
      echo "review.sh: couldn't fetch the earlier review; starting with no threads. Say so in the summary." >&2
      history='{"comments": [], "messages": [], "unavailable": true}'
    fi
    jq --argjson change "$1" --argjson patchset "$2" \
      --arg rev "$rev" --argjson files "$files" '
      # history.sh numbers the threads; group by its numbers, so there is
      # one numbering, the one every script shows.
      (.comments | group_by(.thread) | map(sort_by(.updated)) | sort_by(.[0].thread)) as $threads
      | {change: $change, patchset: $patchset, rev: $rev, files: $files,
         threads: [$threads | to_entries[] | .value as $t | ($t | last) as $l
           | {number: $t[0].thread, patch_set: $l.patch_set, path: $l.path, line: $l.line,
              started_on: $t[0].patch_set, latest: $l.id, unresolved: $l.unresolved, comments: ($t | length),
              author: $t[0].author, first: $t[0].message, last: $l.message}],
         history_unavailable: (.unavailable // false)}' <<< "$history" > "$context"
    jq -n --argjson s "$sections" \
      '{review: "", codeReview: null, verdict: "", opening: "", sections: ($s | map({(.): []}) | add), comments: []}' > "$answer"
    jq -r '"Started an answer to \(.change),\(.patchset) at \(.rev[0:12]): \(.files | length) files, \(.threads | length) earlier threads (`review.sh threads`)."' "$context"
    ;;

  threads)
    need
    jq -r '.threads[] | "\(.number)\t\(if .unresolved then "unresolved" else "resolved" end)\tpatch set \(.patch_set)\t\(.path)\(if .line then ":\(.line)" else "" end)\t\(.comments) comment\(if .comments == 1 then "" else "s" end), started by \(.author)\n\t\(.first | split("\n")[0] | .[0:160])\(if .comments > 1 then "\n\tlast: \(.last | split("\n")[0] | .[0:160])" else "" end)"' "$context"
    if jq -e .history_unavailable "$context" > /dev/null; then
      echo "the earlier review couldn't be fetched: review without it, and say so in the summary"
    elif [ "$(jq '.threads | length' "$context")" -eq 0 ]; then
      echo "no earlier threads: this is the change's first review"
    fi
    ;;

  reply)
    need
    case "${1:-}" in "" | *[!0-9]*) die "usage: review.sh reply N [--resolved | --unresolved] < message" ;; esac
    n=$1; shift
    thread=$(jq --argjson n "$n" '.threads[] | select(.number == $n)' "$context")
    [ -n "$thread" ] || die "no thread $n: \`review.sh threads\` lists them"
    resolved=$(resolved_flag "${1:-}" null)
    text=$(message)
    room
    update --argjson t "$thread" --arg m "$text" --argjson r "$resolved" \
      '.comments += [{path: $t.path, line: $t.line, message: $m, inReplyTo: $t.latest, patchSet: $t.patch_set, resolved: $r}]'
    echo "Replied to thread $n ($(jq -r '"\(.path)\(if .line then ":\(.line)" else "" end)"' <<< "$thread"))."
    ;;

  comment)
    need
    [ $# -ge 2 ] || die "usage: review.sh comment PATH LINE|- [--resolved | --unresolved] < message"
    path=$1 line=$2; shift 2
    lines=$(jq -r --arg p "$path" '.files[$p] // empty' "$context")
    [ -n "$lines" ] || die "$path isn't a file this patch set changes, so Gerrit won't take a comment on it: put the finding on the changed line that causes it, or in the summary. Changed: $(jq -r '.files | keys | join(", ")' "$context")"
    if [ "$line" = - ]; then
      line=null
    else
      case "$line" in "" | *[!0-9]*) die "LINE is a line number, or - for the whole file" ;; esac
      [ "$line" -ge 1 ] && [ "$line" -le "$lines" ] || die "$path has $lines lines at this patch set; line $line isn't one of them"
    fi
    resolved=$(resolved_flag "${1:-}" false)
    text=$(message)
    room
    update --arg p "$path" --argjson l "$line" --arg m "$text" --argjson r "$resolved" \
      '.comments += [{path: $p, line: $l, message: $m, inReplyTo: null, patchSet: null, resolved: $r}]'
    echo "Commented on $path$( [ "$line" = null ] || echo ":$line")."
    ;;

  drop)
    need
    case "${1:-}" in "" | *[!0-9]*) die "usage: review.sh drop K" ;; esac
    [ "$1" -ge 1 ] && [ "$1" -le "$(jq '.comments | length' "$answer")" ] || die "no comment $1: \`review.sh show\` numbers them"
    update --argjson k "$1" 'del(.comments[$k - 1])'
    echo "Dropped comment $1."
    ;;

  vote)
    need
    case "${1:-}" in -1 | 0 | 1) ;; *) die "the vote is -1, 0 or 1" ;; esac
    update --argjson v "$1" '.codeReview = $v'
    echo "Vote: $1."
    ;;

  verdict)
    need
    text=$(line "the verdict")
    update --arg t "$text" '.verdict = $t'
    echo "Verdict set."
    ;;

  opening)
    need
    text=$(line "the opening")
    update --arg t "$text" '.opening = $t'
    echo "Opening set."
    ;;

  add)
    need
    name=$(section_name "${1:-}")
    text=$(line "each line of $name")
    update --arg n "$name" --arg t "$text" '.sections[$n] += [$t]'
    echo "Added to $name ($(jq --arg n "$name" '.sections[$n] | length' "$answer") lines)."
    ;;

  remove)
    need
    name=$(section_name "${1:-}")
    case "${2:-}" in "" | *[!0-9]*) die "usage: review.sh remove SECTION K" ;; esac
    [ "$2" -ge 1 ] && [ "$2" -le "$(jq --arg n "$name" '.sections[$n] | length' "$answer")" ] ||
      die "$name has no line $2: \`review.sh show\` shows the summary"
    update --arg n "$name" --argjson k "$2" 'del(.sections[$n][$k - 1])'
    echo "Removed line $2 of $name."
    ;;

  show)
    need
    jq -r '"Vote: \(.codeReview // "not set")\n\nSummary:\n\(if .review == "" then "(not written)" else .review end)\n",
      (.sections | to_entries[] | select(.value | length > 0) | .key as $n
       | "\($n) lines: " + ([.value | to_entries[] | "\(.key + 1). \(.value[0:60])"] | join("; "))),
      "\nComments (\(.comments | length)):",
      (.comments | to_entries[] | .key as $k | .value
       | "\($k + 1). \(if .inReplyTo then "reply on patch set \(.patchSet)," else "new," end) \(.path)\(if .line then ":\(.line)" else "" end)\(if .resolved == true then ", resolved" elif .resolved == false then ", unresolved" else "" end)\n   \(.message | gsub("\n"; "\n   "))")' "$answer"
    ;;

  check)
    file=${1:-$answer}
    [ -f "$file" ] || die "no answer at $file"
    jq -e --argjson max "$max_comments" --argjson len "$max_message" '
      (.review | type == "string")
      and (.codeReview | IN(-1, 0, 1))
      and (.verdict | type == "string") and (.opening | type == "string")
      and (.sections | type == "object" and ([.[][] | type == "string"] | all))
      and (.comments | type == "array" and length <= $max)
      and all(.comments[];
        (.path | type == "string" and length > 0)
        and (.line == null or (.line | type == "number" and . >= 1 and floor == .))
        and (.message | type == "string" and length > 0 and length <= $len)
        and ((.inReplyTo == null and .patchSet == null)
             or ((.inReplyTo | type == "string" and test("^[0-9a-f]{8}_[0-9a-f]{8}$"))
                 and (.patchSet | type == "number" and . >= 1)))
        and (.resolved == null or (.resolved | type == "boolean")))' "$file" > /dev/null ||
      die "$file isn't a complete answer: it needs a vote (\`review.sh vote\`) and well-formed comments"
    # What SKILL.md's Review format asks of the summary's parts; review.sh
    # writes the Markdown itself, so a summary it didn't write is refused.
    missing=$(jq -r "$render"' .sections as $s | .codeReview as $v
      | if .verdict == "" then "a verdict (`review.sh verdict`)"
        elif ($s.Blocking | length) > 0 and $v != -1 then "no Blocking lines, since the vote is not -1"
        elif ($s.Blocking | length) == 0 and $v == -1 then "a Blocking line for each finding behind the -1 (`review.sh add blocking`)"
        elif ($s.Checked | length) == 0 then "a Checked line on what you verified (`review.sh add checked`)"
        elif .review != (render | .review) then "the summary review.sh wrote: build it with review.sh, not by hand"
        else "" end' "$file")
    [ -z "$missing" ] || die "the answer needs $missing"
    echo "The answer is complete: vote $(jq '.codeReview' "$file"), $(jq '.comments | length' "$file") comments."
    echo "This file is the answer as it is. Post it with post.sh only if whoever asked for the review told you to."
    ;;

  "" | -h | --help | help)
    sed -n '/^# Builds/,/^[^#]/p' "$0" | grep '^#' | grep -v '^# shellcheck' | sed 's/^# \{0,1\}//'
    ;;
  *)
    die "unknown command $cmd: run \`review.sh help\`"
    ;;
esac
