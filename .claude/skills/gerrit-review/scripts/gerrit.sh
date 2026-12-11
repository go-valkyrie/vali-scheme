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
# the settings and hooks), .mcp.json, AGENTS.md, every CLAUDE.md and
# CLAUDE.local.md, nested ones included, and the ADRs under docs/adr, which
# the review holds a change to. They are compared with main's current tip,
# with no untracked file among them, ignored ones included (a nested
# CLAUDE.md that .gitignore hides is the one exception: finding those would
# mean walking target/). The review holds a change to main's rules, which only
# works when those are the copies it runs, so it runs from an up-to-date
# checkout of main. This catches a review run from the wrong checkout; a
# change that rewrites this check, run from its own checkout, rewrites the
# check too. .claude/worktrees (agent worktrees) and
# .claude/settings.local.json are this machine's, not the review's rules.
# Main goes to a ref of this process's own, and not to FETCH_HEAD, which a
# review running beside this one in the same checkout may be reading.
review_on_main() {
  local ref=refs/review-main/$$ differ=false untracked
  local rules=(':(top).claude' ':(top).mcp.json' ':(top)AGENTS.md' ':(top)docs/adr'
    ':(top,glob)**/CLAUDE.md' ':(top,glob)**/CLAUDE.local.md')
  local mine=(':(top,exclude).claude/worktrees' ':(top,exclude).claude/settings.local.json')
  git fetch -q --no-tags --no-write-fetch-head "$repo_url" "+refs/heads/main:$ref" 2> /dev/null || {
    git update-ref -d "$ref" 2> /dev/null || true
    echo "$(basename "$0"): can't fetch main to check this checkout's review rules (it needs the network)" >&2
    exit 1
  }
  git diff --quiet "$ref" -- "${rules[@]}" || differ=true
  git update-ref -d "$ref"
  untracked=$({
    git ls-files --others -- "${rules[@]:0:4}" ':(top)CLAUDE.md' ':(top)CLAUDE.local.md' "${mine[@]}"
    git ls-files --others --exclude-standard -- "${rules[@]:4}"
  } | sort -u)
  if $differ || [ -n "$untracked" ]; then
    echo "$(basename "$0"): this checkout's review rules (.claude, .mcp.json, AGENTS.md, CLAUDE.md, docs/adr) differ from main's current tip${untracked:+ (untracked: $(printf '%s' "$untracked" | tr '\n' ' '))}: review from an up-to-date checkout of main" >&2
    exit 1
  fi
}

# A change number, or nothing.
change_arg() {
  case "${1:-}" in
    "" | *[!0-9]*) echo "usage: $(basename "$0") CHANGE${2:+ $2}" >&2; exit 2 ;;
  esac
}
