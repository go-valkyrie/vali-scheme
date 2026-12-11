# shellcheck shell=bash
# Sourced by the other scripts: where Gerrit is, and a reader for its REST
# API. GerritHub answers these reads without credentials. REPO_URL is the
# project's URL on Gerrit; it defaults to Vali's.
set -euo pipefail

repo_url=${REPO_URL:-https://review.gerrithub.io/go-valkyrie/vali-scheme}
project=${repo_url#*://*/}
host=${repo_url%"/$project"}
# The scripts that source this use it.
# shellcheck disable=SC2034
project_id=${project//\//%2F}

# GET a path under the host, without Gerrit's ")]}'" guard line.
gerrit() {
  curl -fsS --retry 2 "$host/$1" | tail -c +5
}

# Stops unless the review's own rules here are main's: the gerrit-review
# skill and its scripts, the vali-review workflow and AGENTS.md. The review
# holds a change to main's rules, which only works when those are the
# copies it runs, so it runs from a checkout of main.
review_on_main() {
  git fetch -q --no-tags "$repo_url" main
  git diff --quiet FETCH_HEAD -- ':/.claude/skills/gerrit-review' ':/.claude/workflows/vali-review.js' ':/AGENTS.md' || {
    echo "$(basename "$0"): this checkout's review skill, workflow or AGENTS.md differ from main's: review from a checkout of main" >&2
    exit 1
  }
}

# A change number, or nothing.
change_arg() {
  case "${1:-}" in
    "" | *[!0-9]*) echo "usage: $(basename "$0") CHANGE${2:+ $2}" >&2; exit 2 ;;
  esac
}
