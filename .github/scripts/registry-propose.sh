#!/usr/bin/env bash
# Fresh-run conditional updates to the managed sync proposal.
# https://git-scm.com/docs/git-push#Documentation/git-push.txt---force-with-leaseltrefnamegtltexpectgt
set -euo pipefail
current_base="$(git ls-remote origin "refs/heads/$REGISTRY_BASE" | awk '{print $1}')"
current_proposal="$(git ls-remote origin "refs/heads/$REGISTRY_BRANCH" | awk '{print $1}')"
if [ "$current_base" != "$REGISTRY_BASE_SHA" ] || [ "$current_proposal" != "$REGISTRY_PROPOSAL_SHA" ]; then
  echo '::error::Registry base or proposal changed during fetch; rerun with fresh observations.'
  exit 1
fi
pr="$(gh pr list --base "$REGISTRY_BASE" --head "$REGISTRY_BRANCH" --json number,headRefOid --jq '.[0] // {}')"
pr_number="$(jq -r '.number // empty' <<< "$pr")"
if [ -n "$pr_number" ] && [ "$(jq -r .headRefOid <<< "$pr")" != "$REGISTRY_PROPOSAL_SHA" ]; then
  echo '::error::Proposal PR changed; rerun with fresh observations.'
  exit 1
fi
if [ -n "$REGISTRY_PROPOSAL_SHA" ]; then
  while IFS= read -r commit; do
    identities="$(git show -s --format='%ae %ce' "$commit")"
    expected='267229870+bitrouter-automation[bot]@users.noreply.github.com'
    if [ "$identities" != "$expected $expected" ]; then
      echo '::error::Managed proposal contains human edits; resolve manually before sync.'
      exit 1
    fi
    while IFS= read -r path; do
      case "$path" in registry/*|dist/registry/*|apps/bitrouter/registry-dist/*) ;;
        *) echo '::error::Proposal contains unrelated changes; manual review required.'; exit 1 ;;
      esac
    done < <(git diff-tree --no-commit-id --name-only -r "$commit")
  done < <(git rev-list "$REGISTRY_BASE_SHA..$REGISTRY_PROPOSAL_SHA")
fi
paths=(registry dist/registry apps/bitrouter/registry-dist)
git add "${paths[@]}"
if git diff --cached --quiet -- "${paths[@]}"; then
  if [ -n "$pr_number" ]; then
    gh pr close "$pr_number"
    echo 'Closed superseded registry proposal; accepted content is restored.'
  else
    echo 'Registry content unchanged; no commit or PR needed.'
  fi
  exit 0
fi
if [ -n "$pr_number" ] && [ -n "$REGISTRY_PROPOSAL_SHA" ] && git diff --cached --quiet "$REGISTRY_PROPOSAL_SHA" -- "${paths[@]}"; then
  echo 'Registry proposal content unchanged; no commit or PR update needed.'
  exit 0
fi
jq -r '
  "Refresh Registry v1 from explicitly configured provider feeds.\n\nCanonical name check: " + .audit.outcome
  + "\n\nmodels.dev names: " + .identities.outcome
  + "\n\nNew names:\n"
  + ([.identities.added[]? | select(.new_name) | "- " + (.canonical_id | @json)] | join("\n"))
  + "\n\nOffers bound to a name: \(.identities.added // [] | length). Pending human review: \(.identities.pending // [] | length)."
  + "\n\nRequired feed outcomes:\n"
  + ([.feeds[] | "- " + .provider + "/" + .feed + ": " + .outcome] | join("\n"))
  + "\n\nThe workflow run summary lists every binding and pending offer. The complete sanitized report and public catalog response are attached to the run."
' target/registry-sync.json > "$RUNNER_TEMP/registry-sync-pr.md"
title='chore: sync registry catalog'
git config user.name 'bitrouter-automation[bot]'
git config user.email '267229870+bitrouter-automation[bot]@users.noreply.github.com'
git add "${paths[@]}"
git commit -m 'chore: sync registry catalog'
# Recheck the accepted source immediately before the conditional branch write.
if [ "$(git ls-remote origin "refs/heads/$REGISTRY_BASE" | awk '{print $1}')" != "$REGISTRY_BASE_SHA" ]; then
  echo '::error::Registry accepted source changed; rerun with fresh observations.'
  exit 1
fi
git push --force-with-lease="refs/heads/$REGISTRY_BRANCH:$REGISTRY_PROPOSAL_SHA" origin "HEAD:refs/heads/$REGISTRY_BRANCH"
if [ -n "$pr_number" ]; then
  gh pr edit "$pr_number" --title "$title" --body-file "$RUNNER_TEMP/registry-sync-pr.md"
else
  gh pr create --base "$REGISTRY_BASE" --head "$REGISTRY_BRANCH" --title "$title" --body-file "$RUNNER_TEMP/registry-sync-pr.md"
fi
