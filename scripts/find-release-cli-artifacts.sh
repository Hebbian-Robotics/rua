#!/usr/bin/env bash
set -euo pipefail

repository=${GITHUB_REPOSITORY:?repository}
release_commit=${GITHUB_SHA:?release commit}
platform=${PLATFORM:?CLI platform}

query_github_api() {
    local request_attempt response
    for request_attempt in {1..3}; do
        if response=$(gh api "$@"); then
            printf '%s\n' "$response"
            return 0
        fi
        if [[ "$request_attempt" -lt 3 ]]; then
            sleep "$((request_attempt * 2))"
        fi
    done
    return 1
}

# WHY: A release can start while main is still building. The CLI artifacts
# become usable as soon as they upload, even if the runtime job is still busy.
for attempt in {1..40}; do
    if ! runs=$(query_github_api --method GET "repos/$repository/actions/workflows/build-artifacts.yml/runs" \
        -f "head_sha=$release_commit" -f branch=main); then
        break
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
        if ! artifacts=$(query_github_api "repos/$repository/actions/runs/$run_id/artifacts"); then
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
    sleep 15
done

echo "Matching CLI artifacts are unavailable for $release_commit ($platform)."
