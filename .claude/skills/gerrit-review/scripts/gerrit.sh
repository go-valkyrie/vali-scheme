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

# Stops unless the review's own rules here are main's: everything under
# .claude (the gerrit-review skill and its scripts, the vali-review workflow,
# the settings and hooks), CLAUDE.md and AGENTS.md, compared with main's
# current tip, with no untracked file among them. The review holds a change
# to main's rules, which only works when those are the copies it runs, so it
# runs from an up-to-date checkout of main. This catches a review run from
# the wrong checkout; a change that rewrites this check, run from its own
# checkout, rewrites the check too. .claude/worktrees (agent worktrees) and
# .claude/settings.local.json are this machine's, not the review's rules.
# Main goes to a ref of this process's own, not FETCH_HEAD, which a review
# running beside this one in the same checkout may be writing.
review_on_main() {
  local ref=refs/review-main/$$ rules=(':(top)CLAUDE.md' ':(top)AGENTS.md' ':(top).claude') differ=false untracked
  git fetch -q --no-tags "$repo_url" "+refs/heads/main:$ref" 2> /dev/null || {
    git update-ref -d "$ref" 2> /dev/null || true
    echo "$(basename "$0"): can't fetch main to check this checkout's review rules (it needs the network)" >&2
    exit 1
  }
  git diff --quiet "$ref" -- "${rules[@]}" || differ=true
  untracked=$(git ls-files --others --exclude-standard -- "${rules[@]}" \
    ':(top,exclude).claude/worktrees' ':(top,exclude).claude/settings.local.json')
  git update-ref -d "$ref"
  if $differ || [ -n "$untracked" ]; then
    echo "$(basename "$0"): this checkout's .claude, CLAUDE.md or AGENTS.md differ from main's current tip${untracked:+ (untracked: $(printf '%s' "$untracked" | tr '\n' ' '))}: update this checkout to main and review from it" >&2
    exit 1
  fi
}

# A change number, or nothing.
change_arg() {
  case "${1:-}" in
    "" | *[!0-9]*) echo "usage: $(basename "$0") CHANGE${2:+ $2}" >&2; exit 2 ;;
  esac
}
