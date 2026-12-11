#!/usr/bin/env bash
# Tests the check that a review runs from an up-to-date checkout of main
# (gerrit.sh's review_on_main, through fetch.sh), and that fetching leaves no
# ref and no FETCH_HEAD behind. It builds a local origin with a main and a
# change ref, points REPO_URL at it, and needs bash and git, not the network.
#
#   .claude/skills/gerrit-review/tests/guard.sh
set -euo pipefail

scripts=$(cd "$(dirname "$0")/../scripts" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
failed=0 ran=0
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.com GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.com

# The origin: main with the review's rule files, and change 1234's patch set
# 1, a commit on top of it, at refs/changes/34/1234/1.
origin=$tmp/origin/go-valkyrie/vali-scheme
git init -q --bare -b main "$origin"
git init -q -b main "$tmp/seed"
(
  cd "$tmp/seed"
  mkdir -p .claude/skills/x docs/adr crates/a
  echo skill > .claude/skills/x/SKILL.md
  echo '{}' > .claude/settings.json
  echo agents > AGENTS.md
  echo claude > CLAUDE.md
  echo adr > docs/adr/0001.md
  echo code > crates/a/lib.rs
  printf '/target/\n' > .gitignore
  git add -A && git commit -q -m main
  git push -q "$origin" main
  echo change > crates/a/lib.rs
  git commit -q -am change
  git push -q "$origin" HEAD:refs/changes/34/1234/1
)
change=$(git -C "$tmp/seed" rev-parse HEAD)
export REPO_URL=file://$origin

# expect pass|fail NAME SETUP: clones main, runs SETUP in the clone, then
# fetch.sh 1234 1, and checks the outcome, the hash it prints, and that it
# left no ref and no FETCH_HEAD.
expect() {
  local want=$1 name=$2 setup=$3 got out dir=$tmp/c$ran
  ran=$((ran + 1))
  git clone -q "$origin" "$dir"
  (cd "$dir" && eval "$setup")
  if out=$(cd "$dir" && "$scripts/fetch.sh" 1234 1 2>&1); then got=pass; else got=fail; fi
  local why=
  [ "$got" = "$want" ] || why="it should $want, but it did $got"
  [ "$got" != pass ] || [ "$out" = "$change" ] || why="it printed $out, not $change"
  [ -z "$(git -C "$dir" for-each-ref refs/review-main refs/review-fetch)" ] || why="it left a ref behind"
  [ ! -e "$dir/.git/FETCH_HEAD" ] || why="it wrote FETCH_HEAD"
  if [ -n "$why" ]; then
    failed=$((failed + 1))
    echo "FAIL: $name: $why:"
    printf '%s\n' "$out" | sed 's/^/  /'
  fi
}

expect pass "an up-to-date, clean checkout of main" ":"
expect pass "an agent worktree and local settings" \
  "mkdir -p .claude/worktrees/w && echo x > .claude/worktrees/w/f && echo '{}' > .claude/settings.local.json"
expect pass "an edit to code" "echo edit > crates/a/lib.rs"
expect pass "a nested CLAUDE.md that .gitignore hides" "mkdir -p target && echo x > target/CLAUDE.md"
expect fail "a modified AGENTS.md" "echo edit > AGENTS.md"
expect fail "a modified CLAUDE.md" "echo edit > CLAUDE.md"
expect fail "a modified ADR" "echo edit > docs/adr/0001.md"
expect fail "a staged .claude/settings.json" "echo '{\"x\":1}' > .claude/settings.json && git add .claude/settings.json"
expect fail "an untracked skill" "mkdir -p .claude/skills/evil && echo x > .claude/skills/evil/SKILL.md"
expect fail "an ignored skill" \
  "mkdir -p .claude/skills/evil && echo x > .claude/skills/evil/SKILL.md && echo .claude/skills/evil/ >> .git/info/exclude"
expect fail "an untracked nested CLAUDE.md" "echo x > crates/a/CLAUDE.md"
expect fail "an untracked CLAUDE.local.md" "echo x > CLAUDE.local.md"
expect fail "an untracked .mcp.json" "echo '{}' > .mcp.json"
expect fail "a checkout behind main" \
  "(cd '$tmp/seed' && git checkout -q main && echo new > AGENTS.md && git commit -q -am new && git push -q '$origin' main)"

# Main out of reach: refused, saying the check needs the network.
if out=$(cd "$tmp/c0" && REPO_URL=file://$tmp/nowhere/go-valkyrie/vali-scheme "$scripts/fetch.sh" 1234 1 2>&1) ||
  [[ $out != *"needs the network"* ]]; then
  failed=$((failed + 1))
  echo "FAIL: an unreachable main isn't refused as one: $out"
fi
ran=$((ran + 1))

if [ "$failed" -gt 0 ]; then
  echo "$failed of $ran cases failed"
  exit 1
fi
echo "all $ran cases passed"
