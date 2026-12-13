#!/usr/bin/env bash
set -euo pipefail

repository=${GITHUB_REPOSITORY:?repository}
release_commit=${GITHUB_SHA:?release commit}
platform=${PLATFORM:?CLI platform}

# WHY: A release can start while main is still building. The CLI artifacts
# become usable as soon as they upload, even if the runtime job is still busy.
for attempt in {1..40}; do
    if [[ "$attempt" -gt 1 ]]; then
        sleep 15
    fi
    # An API failure leaves availability unknown until a later poll succeeds.
    if ! runs=$(gh api --method GET "repos/$repository/actions/workflows/build-artifacts.yml/runs" \
        -f "head_sha=$release_commit" -f branch=main); then
        continue
    fi
    candidates=$(jq -r --arg repository "$repository" --arg commit "$release_commit" '
        .workflow_runs[]
        | select(.head_repository.full_name == $repository and .head_sha == $commit)
        | select(.event == "push" or .event == "workflow_dispatch")
        | [.id, .status] | @tsv
    ' <<< "$runs")
    pending=false
    while IFS=$'\t' read -r run_id run_status; do
        [[ -n "$run_id" ]] || continue
        if ! artifacts=$(gh api "repos/$repository/actions/runs/$run_id/artifacts"); then
            pending=true
            continue
        fi
        if jq -e --arg platform "$platform" '
            [.artifacts[] | select(.expired | not) | .name] as $names
            | ("rua-cli-" + $platform | IN($names[]))
                and ("rua-cli-wheel-" + $platform | IN($names[]))
        ' <<< "$artifacts" > /dev/null; then
            printf 'run_id=%s\n' "$run_id" >> "$GITHUB_OUTPUT"
            exit 0
        fi
        if [[ "$run_status" != completed ]]; then
            pending=true
        fi
    done <<< "$candidates"
    if [[ "$pending" == false && ( -n "$candidates" || "$attempt" -ge 3 ) ]]; then
        break
    fi
done

echo "Matching CLI artifacts are unavailable for $release_commit ($platform)."
