#!/usr/bin/env bash
set -euo pipefail

fail() {
  echo "::error::$*" >&2
  exit 1
}

revision="$(git rev-parse HEAD)"
[[ "$revision" == "$GITHUB_SHA" ]] || fail "Checkout differs from the release commit"

# The GitHub App bot is the only author whose release branch can enter this lane.
pr="$(gh api "repos/$GITHUB_REPOSITORY/commits/$revision/pulls" --paginate --slurp |
  jq -c --arg repo "$GITHUB_REPOSITORY" --arg revision "$revision" '
    [.[][] | select(.merged_at != null and .merge_commit_sha == $revision and
      .base.ref == "main" and .head.repo.full_name == $repo and
      .user.id == 267229870 and (.head.ref | startswith("release-plz/")))] | first // empty
  ')"
if [[ -z "$pr" ]]; then
  [[ "${1:-}" == "--allow-ordinary-push" ]] || fail "No merged release PR for $revision"
  echo "ready=false" >> "$GITHUB_OUTPUT"
  exit 0
fi

number="$(jq -er '.number' <<< "$pr")"
head="$(jq -er '.head.sha' <<< "$pr")"
branch="$(jq -er '.head.ref' <<< "$pr")"
merged_by_type="$(gh api "repos/$GITHUB_REPOSITORY/pulls/$number" --jq '.merged_by.type')"
[[ "$merged_by_type" == "User" ]] || fail "Release PR #$number must be merged by a person"

# On the PR, the build verifies the tested merge tree matches the PR head.
# Comparing trees here binds the published source to that run across a squash.
tested_tree="$(gh api "repos/$GITHUB_REPOSITORY/git/commits/$head" --jq '.tree.sha')"
[[ "$tested_tree" == "$(git rev-parse HEAD^{tree})" ]] ||
  fail "Release commit differs from the tested tree of PR #$number"

run="$(gh api "repos/$GITHUB_REPOSITORY/actions/workflows/behavior-live.yml/runs" \
  --method GET -f event=pull_request -f head_sha="$head" -f branch="$branch" \
  --paginate --slurp |
  jq -c --arg repo "$GITHUB_REPOSITORY" --arg sha "$head" --arg branch "$branch" '
    [.[].workflow_runs[] | select(.head_repository.full_name == $repo and
      .head_sha == $sha and .head_branch == $branch and .event == "pull_request")] |
    sort_by(.created_at, .id) | last // empty
  ')"
[[ -n "$run" ]] && jq -e '.conclusion == "success"' <<< "$run" > /dev/null ||
  fail "Release PR #$number needs a successful Release PR tests run on $head"
run_id="$(jq -er '.id' <<< "$run")"
gh api "repos/$GITHUB_REPOSITORY/actions/runs/$run_id/jobs" --paginate --slurp |
  jq -e '
    [.[].jobs[] | select(.conclusion == "success") | .name] |
    index("cargo package --workspace") != null and index("behavior-live") != null
  ' > /dev/null ||
  fail "Release PR #$number needs successful packaging and behavior-live jobs"

echo "Verified release PR #$number with Actions run $run_id"
echo "ready=true" >> "$GITHUB_OUTPUT"
