#!/usr/bin/env bash
# version-bump-notify-failure.sh — open or update a single deduplicated tracking
# issue when `.github/workflows/version-bump-on-merge.yml` fails (#16320).
#
# Why it exists: a broken version-bump pipeline can fail dozens of times in a
# day without blocking PR merges, leaving releases silently stalled. Raising one
# issue per failure streak (deduplicated by a fixed HTML comment marker in the
# issue body) makes the outage human-visible without turning 47 failed runs into
# 47 duplicate issues.
#
# Why shell (not a loom-daemon subcommand): runs in the hosted `notify-failure`
# job, which builds no binary — the same bootstrap rationale as
# `scripts/version-bump-gate.sh` and `scripts/ci-daily-classify.sh`.
#
# Why REST `gh api` directly (not `create-issue.sh`): `gh issue create` is
# GraphQL-backed, and `create-issue.sh` also wants a local checkout, a host
# filing lock, and `loom-daemon duplicate-scan`. Here the open-issue marker
# lookup IS the exact deduplication, and plain REST `gh api` works directly with
# the job's `GITHUB_TOKEN` (`issues: write`, `actions: read`).
#
# Inputs (environment):
#   GITHUB_REPOSITORY  owner/repo (required)
#   GITHUB_RUN_ID      workflow run id (required)
#   GITHUB_SERVER_URL  forge base URL (default: https://github.com)
#   EVENT_NAME         triggering event name (default: unknown)
#   TRACKING_LABEL     intake label applied on create (default: loom:triage)
#   MARKER             fixed body marker used for dedup
#                      (default: <!-- loom:version-bump-failing -->)
#   GH_TOKEN           GitHub token (inherited by `gh`)
#
# Exit codes:
#   0  issue created or existing open issue commented on
#   2  missing required environment variables
#   *  non-zero on unexpected forge write failure

set -euo pipefail

REPO="${GITHUB_REPOSITORY:-}"
RUN_ID="${GITHUB_RUN_ID:-}"
SERVER_URL="${GITHUB_SERVER_URL:-https://github.com}"
EVENT_NAME="${EVENT_NAME:-unknown}"
TRACKING_LABEL="${TRACKING_LABEL:-loom:triage}"
MARKER="${MARKER:-<!-- loom:version-bump-failing -->}"
TITLE="Version Bump on Merge is failing"

if [[ -z "$REPO" ]]; then
    echo "ERROR: GITHUB_REPOSITORY is required" >&2
    exit 2
fi
if [[ -z "$RUN_ID" ]]; then
    echo "ERROR: GITHUB_RUN_ID is required" >&2
    exit 2
fi

RUN_URL="${SERVER_URL%/}/${REPO}/actions/runs/${RUN_ID}"

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/vb-notify.XXXXXX")"
trap 'rm -rf "$TMP_DIR"' EXIT

# Best-effort lookup of the failed job and its last ERROR: line. A failure to
# read logs must never suppress opening or updating the tracking issue itself.
failed_job_id=""
failed_job_name=""
failed_job_url=""
last_error=""

jobs_json="$(
    gh api --paginate "repos/${REPO}/actions/runs/${RUN_ID}/jobs?per_page=100" \
        --jq '.jobs[] | select(.conclusion == "failure") | {id, name, html_url}' \
        2>/dev/null \
    | jq -s 'last // empty' 2>/dev/null
)" || jobs_json=""

if [[ -n "$jobs_json" ]]; then
    failed_job_id="$(jq -r '.id // empty' <<<"$jobs_json")"
    failed_job_name="$(jq -r '.name // empty' <<<"$jobs_json")"
    failed_job_url="$(jq -r '.html_url // empty' <<<"$jobs_json")"
fi

if [[ -n "$failed_job_id" ]]; then
    raw_log="$TMP_DIR/job.log"
    log_ok=0
    # `gh api` refuses (exit 1, empty body) a log containing terminal escape
    # sequences unless --allow-escape-sequences is passed. A gh that predates
    # the flag rejects it as unknown; key the fallback on that text, not a
    # version probe (same pattern as loom-daemon ci_telemetry get_document).
    if gh api --allow-escape-sequences "repos/${REPO}/actions/jobs/${failed_job_id}/logs" \
        >"$raw_log" 2>"$TMP_DIR/log.err"; then
        log_ok=1
    elif grep -qiE 'allow-escape-sequences' "$TMP_DIR/log.err" \
        && grep -qiE 'unknown (flag|command)' "$TMP_DIR/log.err"; then
        if gh api "repos/${REPO}/actions/jobs/${failed_job_id}/logs" >"$raw_log" 2>/dev/null; then
            log_ok=1
        fi
    fi
    if [[ "$log_ok" -eq 1 ]]; then
        # Strip ANSI escapes, CRLF and leading GitHub Actions UTC timestamps before matching.
        sed -E 's/\x1b\[[0-9;]*[A-Za-z]//g; s/\r$//; s/^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9:.]+Z[[:space:]]+//' "$raw_log" \
            >"$TMP_DIR/clean.log"
        last_error="$(grep -aE '(^|[[:space:]])ERROR:' "$TMP_DIR/clean.log" | tail -n 1 || true)"
        if [[ -z "$last_error" ]]; then
            last_error="$(grep -aE '^reason=' "$TMP_DIR/clean.log" | tail -n 1 || true)"
        fi
        if [[ -z "$last_error" ]]; then
            last_error="$(grep -aE '^##\[error\]' "$TMP_DIR/clean.log" | tail -n 1 || true)"
        fi
        if [[ -n "$last_error" ]]; then
            last_error="$(printf '%s' "$last_error" | tr '\r\n' '  ' | cut -c1-500)"
        fi
    fi
fi

# Find an existing OPEN issue carrying $MARKER via REST (never GraphQL).
# `-X GET` is load-bearing: `gh api` switches to POST as soon as `-f` is given.
# `/issues` returns PRs too, so drop anything with `pull_request != null`.
# Deliberately NOT filtered by label so relabeling during triage never orphans
# the open issue and causes duplicates.
existing_number="$(
    gh api --paginate -X GET "repos/${REPO}/issues" \
        -f state=open -f per_page=100 -f sort=created -f direction=asc \
        --jq '.[] | select(.pull_request == null) | {number, body}' \
    | jq -rs --arg marker "$MARKER" \
        'map(select((.body // "") | contains($marker))) | (.[0].number // empty)'
)"

payload="$TMP_DIR/payload.json"

if [[ -n "$existing_number" ]]; then
    # One-line comment per subsequent failure in the same streak.
    if [[ -n "$failed_job_name" ]]; then
        comment="Still failing (\`${EVENT_NAME}\`, job \`${failed_job_name}\`): ${RUN_URL}"
    else
        comment="Still failing (\`${EVENT_NAME}\`): ${RUN_URL}"
    fi
    if [[ -n "$last_error" ]]; then
        comment+=" — ${last_error}"
    fi

    jq -n --arg body "$comment" '{body: $body}' >"$payload"
    gh api -X POST "repos/${REPO}/issues/${existing_number}/comments" --input "$payload" >/dev/null

    echo "Commented on existing failure tracking issue #${existing_number}"
    if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
        echo "Updated existing tracking issue #${existing_number} for failed run ${RUN_URL}." >>"$GITHUB_STEP_SUMMARY"
    fi
else
    body="The \`.github/workflows/version-bump-on-merge.yml\` workflow failed; merges will accumulate without a version bump until this is resolved."$'\n\n'
    body+="- **Event**: \`${EVENT_NAME}\`"$'\n'
    body+="- **Run**: ${RUN_URL}"$'\n'
    if [[ -n "$failed_job_name" && -n "$failed_job_url" ]]; then
        body+="- **Failed job**: [${failed_job_name}](${failed_job_url})"$'\n'
    elif [[ -n "$failed_job_name" ]]; then
        body+="- **Failed job**: \`${failed_job_name}\`"$'\n'
    fi
    if [[ -n "$last_error" ]]; then
        body+=$'\n'"Last error line:"$'\n\n'"\`\`\`"$'\n'"${last_error}"$'\n'"\`\`\`"$'\n'
    fi
    body+=$'\n'"Subsequent failed runs will add a one-line comment here while this issue stays open. Close this issue once bumping is healthy so a future outage opens a fresh one."$'\n\n'
    body+="${MARKER}"

    jq -n \
        --arg title "$TITLE" \
        --arg tracking_label "$TRACKING_LABEL" \
        --arg body "$body" \
        '{title: $title, labels: [$tracking_label], body: $body}' >"$payload"

    new_number="$(gh api -X POST "repos/${REPO}/issues" --input "$payload" --jq '.number')"
    echo "Opened failure tracking issue #${new_number}"
    if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
        echo "Opened failure tracking issue #${new_number} for failed run ${RUN_URL}." >>"$GITHUB_STEP_SUMMARY"
    fi
fi
