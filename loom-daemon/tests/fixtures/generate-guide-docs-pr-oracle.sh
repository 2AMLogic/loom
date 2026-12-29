#!/usr/bin/env bash
# generate-guide-docs-pr-oracle.sh — freeze the RETIRED shell's answers for
# the two pure decisions of Guide Step 5 (issue #15851;
# defaults/docs/verification-recipes.md §6, "Freeze the answers, not the
# reference").
#
# `loom-daemon guide create-docs-pr` replaced `create_docs_pr()` and its
# helpers, which lived inline in defaults/.claude/commands/loom/guide.md.
# REV below is the last `main` commit that still carried them. This script
# reads the retired shell from that commit, enumerates the corpus (no PRNG:
# every case is a tuple of the input grammar), runs the shell over it and
# writes one JSON line per case. The replay test
# (`the_port_matches_the_frozen_shell_oracle`, in
# loom-daemon/src/cli/guide_docs_pr_tests.rs) runs the SAME corpus through
# the verb's functions and fails on any difference that is not one of the
# named divergence classes.
#
# Nothing re-runs the shell in CI: a shallow checkout has no REV, and the
# point of the oracle is that the answers survive the implementation.
#
# Usage:
#   bash loom-daemon/tests/fixtures/generate-guide-docs-pr-oracle.sh \
#       loom-daemon/tests/fixtures/guide_docs_pr_shell_oracle.jsonl
#
# Needs git history, bash, jq, GNU date. Not run by CI.

set -euo pipefail

REV=1eb1319ed3f656f208da79744c5b5c5f9b6547d7
ROLE_PATH=defaults/.claude/commands/loom/guide.md
OUT="${1:?usage: generate-guide-docs-pr-oracle.sh <out.jsonl>}"
# The same fixed "now" the replay test uses.
NOW=1800000000

for tool in jq git date; do
    command -v "$tool" >/dev/null 2>&1 || { echo "FATAL: $tool is required" >&2; exit 2; }
done
date -u -d "@$NOW" +%s >/dev/null 2>&1 || { echo "FATAL: GNU date is required" >&2; exit 2; }

if ! git cat-file -e "$REV^{commit}" 2>/dev/null; then
    echo "FATAL: commit $REV is not in this checkout (shallow clone?)" >&2
    exit 1
fi
OLD="$(git show "$REV:$ROLE_PATH")"
case "$OLD" in
    *"create_docs_pr() {"*) ;;
    *) echo "FATAL: $ROLE_PATH at $REV has no create_docs_pr(); REV is wrong" >&2; exit 1 ;;
esac

extract_fn() { awk -v n="$1" '$0 ~ "^"n"\\(\\) \\{" {p=1} p {print} p && /^}/ {exit}' <<<"$OLD"; }

READ_FN="$(extract_fn read_work_plan_receipt_field)"
PPF_FN="$(extract_fn pool_pressure_fraction)"
LDME_FN="$(extract_fn last_docs_maintenance_merge_epoch)"
SDFPP_FN="$(extract_fn should_defer_for_pool_pressure)"
EXCLUDE="$(grep -m1 '^GUIDE_DOCS_PR_EXCLUDE=' <<<"$OLD")"
EXCLUDE="${EXCLUDE#GUIDE_DOCS_PR_EXCLUDE=}"
EXCLUDE="${EXCLUDE#\'}"
EXCLUDE="${EXCLUDE%\'}"
# The heredoc and the receipt splice that follows it, verbatim, from the
# first line of the body assignment to the splice assignment.
BODY_BLOCK="$(awk '/^  DOCS_PR_BODY="\$\(cat <<'"'"'PRBODY'"'"'$/{f=1} f {print} f && /DOCS_PR_BODY="\$\{DOCS_PR_BODY\/"@@WORK_PLAN_RECEIPT_LINE@@"/ {exit}' <<<"$OLD")"

for piece in "READ_FN" "PPF_FN" "LDME_FN" "SDFPP_FN" "BODY_BLOCK" "EXCLUDE"; do
    if [[ -z "${!piece}" ]]; then
        echo "FATAL: could not extract $piece from $ROLE_PATH at $REV" >&2
        exit 1
    fi
done

WORK="$(mktemp -d "${TMPDIR:-/tmp}/guide-docs-pr-oracle.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT

# ---------------------------------------------------------------------------
# body: the docs-PR body the retired splice renders for a receipt file.
# $1 = a file holding the receipt content, or "-" for no receipt file.
# The receipt line's timestamp is elided; it is the one input neither side
# controls.
# ---------------------------------------------------------------------------
body_oracle() {
    local dir="$WORK/body"
    rm -rf "$dir"
    git init -q "$dir"
    if [[ "$1" != "-" ]]; then
        mkdir -p "$dir/.git/info"
        cp "$1" "$dir/.git/info/.loom-work-plan-receipt"
    fi
    {
        printf '%s\n' "$READ_FN"
        echo 'body() {'
        printf '%s\n' "$BODY_BLOCK"
        echo '}'
        echo 'unset WORK_PLAN_RECEIPT WORK_PLAN_RENDER_HASH'
        echo 'DOCS_WT="$1"'
        echo 'body'
        echo 'printf "%s" "$DOCS_PR_BODY"'
    } > "$dir/run.sh"
    bash "$dir/run.sh" "$dir" \
        | sed -E 's/, [0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z\)$/, <UTC>)/'
}

# ---------------------------------------------------------------------------
# verdict: what the retired should_defer_for_pool_pressure() prints and
# returns. $1 = the pressure reading's stdout, $2 = its exit status, $3 =
# threshold text, $4 = max-defer secs, $5 = seconds since the last
# docs-maintenance PR merged ("-" for none ever). Prints "defer|message".
# ---------------------------------------------------------------------------
verdict_oracle() { # sets REPLY to "<rc>|<message>"
    local reading="$1" reading_rc="$2" threshold="$3" max_defer="$4" offset="$5"
    local merged_at=""
    if [[ "$offset" != "-" ]]; then
        merged_at="$(date -u -d "@$((NOW - offset))" +%Y-%m-%dT%H:%M:%SZ)"
    fi
    local out rc=0
    out="$(
        cd "$WORK/repo" &&
            PATH="$WORK/stub:$PATH" STUB_OUT="$reading" STUB_RC="$reading_rc" \
                MERGED_AT="$merged_at" GH_READ="$WORK/stub/forge-read" \
                GUIDE_DOCS_PR_EXCLUDE="$EXCLUDE" \
                LOOM_GUIDE_POOL_PRESSURE_THRESHOLD="$threshold" \
                LOOM_GUIDE_POOL_PRESSURE_MAX_DEFER_SECS="$max_defer" \
                LOOM_GUIDE_POOL_PRESSURE_NOW="$NOW" \
                bash -c "$PPF_FN
$LDME_FN
$SDFPP_FN
should_defer_for_pool_pressure" 2>/dev/null
    )" || rc=$?
    REPLY="$rc|$out"
}

# The stubs the retired helpers reach for: a `loom-daemon tokens pressure`
# that prints $STUB_OUT and exits $STUB_RC, and a forge reader that prints one
# merged docs PR at $MERGED_AT (none when empty) and honours `--jq` the way
# `gh pr list` does.
mkdir -p "$WORK/repo" "$WORK/stub"
git -C "$WORK/repo" init -q
cat > "$WORK/stub/loom-daemon" <<'STUB'
#!/usr/bin/env bash
[ -n "$STUB_OUT" ] && printf '%s\n' "$STUB_OUT"
exit "$STUB_RC"
STUB
cat > "$WORK/stub/forge-read" <<'STUB'
#!/usr/bin/env bash
if [ -n "$MERGED_AT" ]; then
    payload='[{"number":1,"title":"docs: Guide document maintenance update","mergedAt":"'"$MERGED_AT"'","headRefName":"docs/guide-update-20260101-000000"}]'
else
    payload='[]'
fi
expr=""
prev=""
for arg in "$@"; do
    [ "$prev" = "--jq" ] && expr="$arg"
    prev="$arg"
done
if [ -n "$expr" ]; then
    printf '%s\n' "$payload" | jq -r "$expr"
else
    printf '%s\n' "$payload"
fi
STUB
chmod +x "$WORK/stub/"*

# ---------------------------------------------------------------------------
# The corpus.
# ---------------------------------------------------------------------------
mkdir -p "$WORK/corpus"
i=0
receipt_case() { # $1 = printf %b escapes
    i=$((i + 1))
    printf '%b' "$1" > "$WORK/corpus/$(printf 'r%02d' "$i")"
}
receipt_case ''
receipt_case 'receipt=written\nrender_hash=6c47a827e98f\n'
receipt_case 'render_hash=abc123def456\nreceipt=current\n'
receipt_case 'receipt=debounced (elapsed 300s < window 3600s)\nrender_hash=\n'
receipt_case 'receipt=\nrender_hash=x\n'
receipt_case 'receipt=write-failed\n'
receipt_case 'receipt=written\r\nrender_hash=6c47a827e98f\r\n'
receipt_case 'receipt=first\nreceipt=second\nrender_hash=111111111111\nrender_hash=222222222222\n'
receipt_case 'other=k\nreceipt=provenance-refused\n'
receipt_case 'receipt=inventory-unreadable (render <plan> "quoted" '"'"'single'"'"' $dollar a\\b *glob ?q [b])\nrender_hash=abcdef012345\n'
receipt_case 'receipt=  spaced  \nrender_hash= has spaces \n'
receipt_case 'receipt=a/b\nrender_hash=\n'
receipt_case 'receipt=written\nrender_hash=6c47a827e98f'
receipt_case 'receipt=inventory-unreadable\nrender_hash=000000000000\n\n\n'
receipt_case 'receipt=written \nrender_hash=6c47a827e98f\n'
receipt_case 'RECEIPT=written\nrender_hash=6c47a827e98f\n'
receipt_case 'receipt==twice\nrender_hash=\n'
receipt_case 'receipt=tab\there\nrender_hash=\n'
receipt_case 'receipt=written\nrender_hash=\n\n'
receipt_case 'receipt=closed #5\nrender_hash=feedfacefeed\n'

emit_body() { # $1 = receipt file ("-" = none)
    local receipt_json body
    if [[ "$1" == "-" ]]; then
        receipt_json=null
    else
        receipt_json="$(jq -Rs . <"$1")"
    fi
    body="$(body_oracle "$1")"
    jq -cn --argjson receipt "$receipt_json" --arg body "$body" \
        '{kind: "body", receipt: $receipt, body: $body}'
}

emit_verdict() { # reading, rc, threshold, max_defer, offset
    local rc message
    verdict_oracle "$@"
    rc="${REPLY%%|*}"
    message="${REPLY#*|}"
    jq -cn --arg reading "$1" --argjson reading_rc "$2" --arg threshold "$3" \
        --argjson max_defer "$4" --arg last_offset "$5" --argjson now "$NOW" \
        --argjson rc "$rc" --arg message "$message" \
        '($last_offset == "-") as $none |
         {kind: "verdict", reading: $reading, reading_rc: $reading_rc,
          threshold: $threshold, max_defer: $max_defer,
          last_offset: (if $none then null else ($last_offset | tonumber) end),
          now: $now, defer: ($rc == 0), rc: $rc, message: $message}'
}

{
    jq -cn --arg rev "$REV" --arg role_path "$ROLE_PATH" --arg generated "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
        '{
           _meta: {
             what: "Guide Step 5, retired shell answers (issue #15851)",
             reference: ("defaults/.claude/commands/loom/guide.md as of " + $rev),
             rev: $rev,
             generator: "loom-daemon/tests/fixtures/generate-guide-docs-pr-oracle.sh",
             replay: "loom-daemon/src/cli/guide_docs_pr_tests.rs, the_port_matches_the_frozen_shell_oracle",
             generated: $generated,
             method: "every case is a tuple of the input grammar; no PRNG, nothing random to re-seed",
             frozen: "Never edit below the _meta line. To extend, re-run the generator against the same rev, confirm every earlier record reproduces byte for byte, then append with its own _meta record."
           }
         }'
    emit_body "-"
    for receipt in "$WORK/corpus"/r*; do
        emit_body "$receipt"
    done
    # Reading x exit status x threshold x ceiling x merge-clock offset. The
    # readings are every output shape `loom-daemon tokens pressure` can
    # produce plus every non-reading shape the retired function classified.
    for reading in "0" "0.0000" "0.6999" "0.7" "0.7500" "1" "1.0000" "" "unavailable" "0.7.5" ".5" "5." "." "warning: no pool"; do
        for threshold in "0.7" "0.70" "0.7500" "0"; do
            for max_defer in 14400 60; do
                for offset in - 0 300 14399 14400 14401; do
                    emit_verdict "$reading" 0 "$threshold" "$max_defer" "$offset"
                done
            done
        done
    done
    # A daemon without the verb (non-zero exit) is the one non-reading shape
    # the port cannot reproduce: it no longer spawns a daemon.
    for offset in - 300 14401; do
        emit_verdict "error: unrecognized subcommand" 2 "0.7" 14400 "$offset"
    done
} > "$OUT"

echo "wrote $(wc -l <"$OUT") records to $OUT (reference: $REV)"
