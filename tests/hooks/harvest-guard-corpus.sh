#!/usr/bin/env bash
# harvest-guard-corpus.sh — regenerate the test-suite section of the guard
# parity corpus from the guard-destructive suites (#17181).
#
# Runs every tests/hooks/test-guard-*.sh suite that sources
# lib/guard-destructive-harness.sh with GUARD_CORPUS_RECORD set (the harness
# then logs each assert_* call), turns the records into corpus rows in the
# shared fixture tree's terms ({{REPO}}, {{WT}}, ...), drops what the corpus
# cannot express, and keeps only rows whose asserted verdict REPRODUCES in the
# shared fixture. Rows that do not reproduce depend on a suite-specific
# fixture (files the suite created, a stub guard, session ids); they are
# counted per suite, not kept.
#
# Usage: tests/hooks/harvest-guard-corpus.sh [--jobs N] [--work DIR] > section.tsv
#   --work DIR  keep intermediate files in DIR; if DIR/rec/ already holds
#               records, reuse them instead of re-running the suites
# The per-suite counts go to stderr. Paste the output over the
# "--- test suites" section of fixtures/guard-engine-compat-corpus.tsv.
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
JOBS=4 KEEP=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        --jobs) JOBS="${2:-4}"; shift 2 ;;
        --work) KEEP="${2:-}"; shift 2 ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
done
command -v jq >/dev/null 2>&1 || { echo "jq is required" >&2; exit 2; }

if [[ -n "$KEEP" ]]; then
    WORK="$KEEP"; mkdir -p "$WORK"
else
    WORK="$(mktemp -d)"; trap 'rm -rf "$WORK"' EXIT
fi
REUSE=0
ls "$WORK"/rec/*.jsonl >/dev/null 2>&1 && REUSE=1
mkdir -p "$WORK/rec"

# Suites that drive the destructive guard through the shared harness.
grep -l 'lib/guard-destructive-harness.sh' "$HERE"/test-guard-*.sh >"$WORK/suites"

# A clean environment: the record keeps exported LOOM_* variables as row env,
# so the caller's own session variables must not leak in.
[[ "$REUSE" -eq 1 ]] || xargs -P "$JOBS" -I{} sh -c '
    s="$1"; out="$2/rec/$(basename "$s" .sh).jsonl"
    env -i HOME="$HOME" PATH="$PATH" TMPDIR="${TMPDIR:-/tmp}" \
        GUARD_CORPUS_RECORD="$out" bash "$s" >/dev/null 2>&1 || true
' _ {} "$WORK" <"$WORK/suites"

cat "$WORK"/rec/*.jsonl 2>/dev/null >"$WORK/all.jsonl"

# Records -> rows. Catastrophic phrases are broken with {{}} (fragments here,
# so this file does not carry them either); paths become fixture tokens.
jq -r --arg fp1 "git push --for" --arg fp2 "ce origin " --arg fs1 "git push -" --arg fs2 "f origin " \
      --arg fb1 ":|" --arg fb2 ":&" --arg s31 "aws s3 r" --arg s32 "b" \
      --arg gr1 "gh repo del" --arg gr2 "ete" --arg dl1 "DEL" --arg dl2 "ETE" --arg home "$HOME" --arg user "~$(id -un)" --arg dp1 "docker system pr" --arg dp2 "une" --arg sy1 "aws s3 syn" --arg sy2 "c" '
    def brk($a; $b): split($a + $b) | join($a + "{{}}" + $b);
    # lb runs BEFORE the path tokens go in, enc after.
    def lb: gsub("\\{\\{"; "{{LB}}");
    def enc:
        gsub("\n"; "{{NL}}") | gsub("\t"; "{{TAB}}")
        | brk($fp1; $fp2) | brk($fs1; $fs2)
        | brk($s31; $s32) | brk($dp1; $dp2) | brk($sy1; $sy2) | brk($gr1; $gr2)
        | brk($fb1; $fb2)
        # The pattern rules of GC_FORBIDDEN_RE in lib/guard-corpus.sh: every rm
        # with a -r/-f flag cluster, DROP TABLE/DATABASE (any case), mkfs, dd
        # onto a device, and a DELETE on the repos API.
        | gsub("(?<a>^|[^A-Za-z0-9_{}./-])r" + "m(?<b> +-[A-Za-z-]*[rRf])"; "\(.a)r{{}}m\(.b)")
        | gsub("(?<a>[Dd][Rr])(?<b>[Oo][Pp] +([Tt][Aa][Bb][Ll][Ee]|[Dd][Aa][Tt][Aa][Bb][Aa][Ss][Ee]))"; "\(.a){{}}\(.b)")
        | gsub("(?<a>^|[^A-Za-z0-9_{}./-])mk" + "fs"; "\(.a)mk{{}}fs")
        | gsub("(?<a>^|[^A-Za-z0-9_{}./-])d" + "(?<b>d [^;&|]*of=/dev/)"; "\(.a)d{{}}\(.b)")
        | gsub("(?<a>gh api.*(-X|--method)[ =]?)" + $dl1 + $dl2; "\(.a)" + $dl1 + "{{}}" + $dl2);
    # Run-specific values, so a regeneration is byte-stable (#17219 review):
    # mktemp suffixes (tmp.<10 chars>) become per-row ordinals; PIDs and other
    # 3+-digit runs in loom-* temp names become N; a generated commit SHA a fixed one;
    # a long ../ escape (its depth follows the fixture path) a fixed 16 levels,
    # which reaches / from any fixture.
    def stable:
        . as $s
        | ([match("tmp\\.[A-Za-z0-9]{10}(?![A-Za-z0-9])"; "g").string]
           | reduce .[] as $m ([]; if index([$m]) then . else . + [$m] end)) as $ms
        | reduce range(0; $ms | length) as $i ($s; split($ms[$i]) | join("tmp.t\($i + 1)"))
        | reduce ([match("loom-[A-Za-z0-9._-]*[0-9]{3,}[A-Za-z0-9._-]*"; "g").string] | unique)[] as $m
            (.; split($m) | join($m | gsub("[0-9]{3,}"; "N")))
        | gsub("(?<![0-9a-f])[0-9a-f]{40}(?![0-9a-f])"; "0123456789abcdef0123456789abcdef01234567")
        | gsub("(\\.\\./){6,}"; "../../../../../../../../../../../../../../../../");
    def rep($from; $to): if $from == "" then . else split($from) | join($to) end;
    def both($from; $to): rep($from; $to) | rep($from | sub("^/private"; ""); $to);
    # Leftover throwaway temp dirs (macOS $TMPDIR or Linux /tmp/tmp.*) and $HOME
    # become host-independent tokens.
    def host: gsub("(/private)?/var/folders/[^/ ]+/[^/ ]+/T/"; "{{GONE}}/")
              | gsub("(?<a>^|[^A-Za-z0-9_.])/tmp/tmp\\."; "\\(.a){{GONE}}/tmp.")
              | rep($home; "{{HOME}}");
    def host_first($r):
        if ($r.kind | test("worktree|main-checkout")) then
            both($r.base + "/.loom/worktrees/issue-1"; "{{WT}}")
            | both($r.base + "/.loom/worktrees/issue-2"; "{{PEER}}")
            | both($r.base; "{{REPO}}") | both($r.plain; "{{PLAIN}}")
        elif $r.kind == "outside" then both($r.base; "{{OUT}}") | both($r.plain; "{{PLAIN}}")
        else both($r.base; "{{PLAIN}}") | both($r.plain; "{{PLAIN}}") end;
    def paths($r): host_first($r) | host;
    . as $r
    | select(.passed and .sid == "")
    | select(all(.env[]; test(" |\n|\t") | not))
    | (try (if .config == "" then "" else (.config | fromjson | tojson) end) catch null) as $cfg
    | select($cfg != null)
    | [ .expect,
        (.suite | sub("^test-guard-(destructive-)?"; "") | sub("\\.sh$"; "")),
        (.cmd | lb | paths($r) | enc),
        "",
        (if .kind == "plain" then "" else .kind end),
        ([.env[] | lb | paths($r) | enc] | join(" ")),
        "",
        .suite,
        (.desc | gsub("[\t\n]"; " ") | .[0:110] | lb | enc),
        $cfg ]
    | join("\t") | stable
    # Still host-bound after the tokens (a temp dir inside the cwd base, a
    # ~user path): not portable, so not kept.
    | select((test("/var/folders/[^/ ]+/[^/ ]+/T") or contains($user)) | not)' "$WORK/all.jsonl" >"$WORK/rows.raw"

# De-duplicate on everything but source and note; a key asserted with two
# different verdicts (by suites using different fixtures) is ambiguous: drop it.
awk -F'\t' '{ k = $2 FS $3 FS $4 FS $5 FS $6 FS $10
              if (!(k in v)) { v[k] = $1; row[k] = $0; order[++n] = k }
              else if (v[k] != $1) bad[k] = 1 }
            END { for (i = 1; i <= n; i++) if (!(order[i] in bad)) print row[order[i]] }' \
    "$WORK/rows.raw" >"$WORK/rows.tsv"

"$HERE/run-guard-corpus.sh" --corpus "$WORK/rows.tsv" --jobs 8 --quiet \
    --results "$WORK/results" >"$WORK/run.log" 2>&1
[[ -s "$WORK/results" ]] || { echo "runner produced no results:" >&2; tail -20 "$WORK/run.log" >&2; exit 1; }
awk -F'\t' '$1 == "pass"' "$WORK/results" | cut -f2- >"$WORK/kept"

{
    printf '# %-48s %8s %8s %8s\n' suite asserts unique kept
    while IFS= read -r s; do
        b="$(basename "$s")"
        a=$(grep -c . "$WORK/rec/${b%.sh}.jsonl" 2>/dev/null || true)
        u=$(awk -F'\t' -v s="$b" '$8 == s' "$WORK/rows.tsv" | grep -c . || true)
        k=$(awk -F'\t' -v s="$b" '$8 == s' "$WORK/kept" | grep -c . || true)
        printf '# %-48s %8s %8s %8s\n' "$b" "${a:-0}" "$u" "$k"
    done <"$WORK/suites"
} >&2
cat "$WORK/kept"
