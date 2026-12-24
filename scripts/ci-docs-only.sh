#!/usr/bin/env bash
# CI: is this pull request or push documentation only? Writes `docs_only=true|false` to
# $GITHUB_OUTPUT. Every job of .github/workflows/ci.yml that builds Rust runs it, so all
# of them take the same fast path. Reads EVENT_NAME, BASE_SHA, HEAD_SHA, BEFORE_SHA and
# GITHUB_SHA; needs the full git history.
set -euo pipefail
zero=0000000000000000000000000000000000000000
base='' head=''
case "$EVENT_NAME" in
  pull_request) base="$BASE_SHA"; head="$HEAD_SHA" ;;
  push)         head="$GITHUB_SHA"; [[ "$BEFORE_SHA" == "$zero" ]] || base="$BEFORE_SHA" ;;
esac

full_run() {
  echo "full checks: ${*:-unspecified reason}"
  echo "docs_only=false" >> "$GITHUB_OUTPUT"
  exit 0
}
# A new branch (all-zero `before`), a force push or a missing base
# object has no reliable base commit; run the full checks.
[[ -n "$base" ]] || full_run 'no base commit (new branch or unsupported event)'
git cat-file -e "$base^{commit}" 2>/dev/null || full_run "base commit $base is not present locally (force-pushed away?)"
if [[ "$EVENT_NAME" == push ]]; then
  git merge-base --is-ancestor "$base" "$head" 2>/dev/null || full_run "base commit $base is not an ancestor of the pushed commit (force push)"
fi
# --no-renames so a renamed path also lists its old name: a code file
# renamed to .md must not slip onto the fast path via the new name alone.
changed=$(git diff --name-only --no-renames "$base...$head" 2>/dev/null) || full_run 'diff against the base commit failed'

# Docs-only = every changed path is documentation. Why each pattern is
# safe to skip the Rust build for:
#   *.md                            Markdown anywhere (README, AGENTS, docs/*.md, ...)
#   docs/* except docs/plugins.md   prose, benchmark data and screenshots;
#     the exception is a test fixture: crates/plugin-api/tests/api.rs
#     embeds docs/plugins.md verbatim and asserts on it under cargo test
#   LICENSE*                        root license texts
#   .github/ISSUE_TEMPLATE/*        issue form templates
#   .github/PULL_REQUEST_TEMPLATE*  pull request templates (file or directory)
docs_only=true
while IFS= read -r path; do
  [[ -n "$path" ]] || continue
  case "$path" in
    docs/plugins.md) docs_only=false ;;
    docs/*) ;;
    *.md) ;;
    LICENSE*) ;;
    .github/ISSUE_TEMPLATE/*) ;;
    .github/PULL_REQUEST_TEMPLATE*|.github/pull_request_template*) ;;
    *) docs_only=false ;;
  esac
done <<<"$changed"

if [[ "$docs_only" == true ]]; then
  echo 'docs-only change; running the docs checks only:'
else
  echo 'not docs-only; running the full checks:'
fi
printf '%s\n' "$changed"
echo "docs_only=$docs_only" >> "$GITHUB_OUTPUT"
