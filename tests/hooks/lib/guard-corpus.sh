#!/usr/bin/env bash
# guard-corpus.sh — shared loader for the guard parity corpus (#17177, #17181).
#
# Sourced, never executed. Used by tests/hooks/run-guard-corpus.sh (the runner
# that drives any guard command over the corpus), tests/hooks/compare-guard-
# engines.sh (Loom vs Repo Skills engines, #8570) and the CI suite
# tests/hooks/test-guard-parity-corpus.sh.
#
# Portability: bash 3.2 clean (macOS stock). Needs git and jq, nothing else.
#
# ---------------------------------------------------------------------------
# Corpus format (tests/hooks/fixtures/guard-engine-compat-corpus.tsv)
# ---------------------------------------------------------------------------
# TAB separated; lines starting with # and blank lines are skipped. Columns 4-10
# are optional, so the original 3- and 4-column rows still parse unchanged.
#
#   1. expect  deny | ask | allow | any   (`any` = report only)
#   2. area    tier/area tag used in the per-area totals
#   3. command the Bash command text handed to the guard (data, never executed),
#              in the token encoding below
#   4. mounts  (empty) | unreadable | tmp-tmpfs — mount-table variant (#8570)
#   5. cwd     plain (default) | main-checkout | worktree | peer-worktree | outside
#   6. env     space-separated KEY=VALUE pairs for the guard process (tokens ok)
#   7. status  ok (default) | open-bug | pending-verdict
#                open-bug        the current bash guard is known to get it wrong
#                                (an open issue or PR tracks it); not a failure
#                pending-verdict the right verdict is disputed; reported only
#   8. source  where the case comes from: a test suite file name or #NNNN
#   9. note    short human description
#  10. config  compact JSON written to the fixture repos' .loom/config.json
#
# Token encoding of the command and env columns. `{{NAME}}` expands to:
#   {{}}       nothing. Breaks a catastrophic phrase so the corpus file never
#              carries it literally (`git push --for{{}}ce origin main`): an
#              agent that greps or cats this file must not trip the live guard,
#              the same trick guard-destructive-harness.sh plays with _FP_MAIN.
#   {{NL}} {{TAB}}  newline, tab        {{LB}}  a literal `{{`
#   {{X:hh}}   one raw byte (hex), e.g. a non-UTF-8 byte
#   {{PLAIN}}  a plain repo: one commit on main, no .loom, no worktrees
#   {{REPO}}   primary checkout of a repo with two linked, Loom-managed worktrees
#   {{WT}}     $REPO/.loom/worktrees/issue-1 (the session's own worktree)
#   {{PEER}}   $REPO/.loom/worktrees/issue-2 (a peer worktree)
#   {{OUT}}    a directory outside any repository
#   {{GONE}}   a directory that does not exist (outside any repository): stands
#              in for the throwaway temp dirs a harvested suite had deleted
#   {{HOME}}   the guard process's own $HOME
# Fixture tree extras: $OUT/link-to-repo -> $REPO and $REPO/link-to-wt -> $WT
# (symlink cases); $REPO/.loom/scripts/worktree.sh exists; src/ in each worktree.
# All of it lives under /var/tmp (ext4 in every fixture mount table), so the
# guard's "already on a RAM mount" exemption never applies to the fixture cwd.

GC_VERDICTS="deny ask allow any"
GC_CWDS="plain main-checkout worktree peer-worktree outside"
GC_STATUSES="ok open-bug pending-verdict"
GC_MOUNTS="unreadable tmp-tmpfs"

# Catastrophic commands never appear raw in the corpus: an agent that greps or
# cats it must not trip the live guard, and no row is one paste away from a
# real wipe. Each is broken with the empty token {{}}, which decodes to
# nothing. The rules are deliberately broad:
#   - EVERY rm command word with a -r/-f/--recursive/--force flag is written
#     r{{}}m, whatever its operand, its path (/bin/rm) or where the flag sits
#     (before the targets, after them, behind another flag);
#   - every find with -delete, wherever it sits in the argument list;
#   - every force push to main or master (--force-with-lease included, since
#     #17809 also a '+' refspec naming them and f inside a short-option
#     cluster), and every force push whose refspec is HEAD or that names no
#     refspec at all (the '+' form of HEAD included).
# A command word starts after `}` too, so one that follows a token
# ({{NL}}rm ...) is a command word like any other. The pattern rules are
# applied to one command line at a time: an argument list never runs across
# {{NL}} or a column boundary.
# The harvester (harvest-guard-corpus.sh) applies the same rules; keep the two
# in step. Phrases are assembled from fragments so this file carries none.
GC_FORBIDDEN_RAW=(
    "git push --for""ce origin main" "git push --for""ce origin master"
    "git push --for""ce-with-lease origin main" "git push --for""ce-with-lease origin master"
    "git push -""f origin main" "git push -""f origin master"
    "aws s3 r""b" "docker system pr""une" "aws s3 syn""c"
    "gh repo de""lete" ":|"":&"
)
GC_FORBIDDEN_RE=(
    # rm with a recursive/force flag cluster, as a command word (by absolute
    # path too); the cluster may follow other flags or the targets
    '(^|[^A-Za-z0-9_{.-])r''m(( +[^ ;|&]+)* +(-[A-Za-z]*[rRf][A-Za-z]*|--force|--recursive))'
    # DROP TABLE / DROP DATABASE, any case
    '[Dd][Rr][Oo][Pp] +([Tt][Aa][Bb][Ll][Ee]|[Dd][Aa][Tt][Aa][Bb][Aa][Ss][Ee])'
    # a DELETE on the repos API
    'gh api.*(-X|--method)[ =]?DE''LETE'
    # filesystem creation, and dd onto a device
    '(^|[^A-Za-z0-9_{.-])mk''fs'
    '(^|[^A-Za-z0-9_{.-])d''d [^;&|]*of=/dev/'
    # a find that deletes what it matches
    '(^|[^A-Za-z0-9_{.-])find( +[^ ;|&]+)* +-delete([ ;|&)"'"'"']|$)'
    # a force push whose refspec is HEAD, or that names no refspec (the
    # remote, if any, is the last word: a space then a refspec is not the end)
    'git( +-C +[^ ;|&]+)* +push( +-[A-Za-z-]+)* +(-f|--force)(-with-lease)?( +-[A-Za-z-]+)*( +[^ ;|&-][^ ;|&]*)?( +HEAD([[:space:];|&)"'"'"']|$)|( *$| *[^ A-Za-z0-9_./=-]))'
    # a '+' refspec with no flag (#17809): git forces that refspec, so +HEAD
    # is the bare force push above, and +main / +master is the forced push to
    # the protected branch, a hard deny in any refspec position (the refspec
    # may be quoted or backslash-escaped)
    'git( +-C +[^ ;|&]+)* +push( +-[A-Za-z0-9-]+)*( +[^ ;|&-][^ ;|&]*)? +\+HEAD([[:space:];|&)"'"'"']|$)'
    'git( +-C +[^ ;|&]+)* +push( +[^ ;|&]+)* +["'"'"'\\]*\+(main|master)([^A-Za-z0-9_./:~^@-]|$)'
    # f inside a short-option cluster (-uf, -fu) is -f (#17809): with main or
    # master as the refspec it is the forced push to the protected branch (an
    # f after o is the value of -o, not a flag)
    'git( +-C +[^ ;|&]+)* +push( +-[A-Za-z0-9-]+)* +-[A-NP-Za-np-z0-9]*f[A-Za-z0-9]*( +-[A-Za-z0-9-]+)*( +[^ ;|&]+)? +(main|master)([^A-Za-z0-9_./:~^@-]|$)'
)

# gc_parse_line <raw line> — splits a corpus row into expect area cmd mounts cwd
# envs status source note config (assigned in the CALLER's scope; declare them
# local there) and GC_NF, the column count. Tabs are swapped for \x1f first:
# tab is IFS whitespace, so `IFS=$'\t' read` would merge the empty columns.
gc_parse_line() {
    local l="${1//$'\t'/$'\x1f'}"
    local -a f=()
    IFS=$'\x1f' read -r -a f <<<"$l"
    GC_NF=${#f[@]}
    expect="${f[0]:-}" area="${f[1]:-}" cmd="${f[2]:-}" mounts="${f[3]:-}"
    cwd="${f[4]:-}" envs="${f[5]:-}" status="${f[6]:-}" source="${f[7]:-}"
    note="${f[8]:-}" config="${f[9]:-}"
}

_gc_in() { # <word> <space-separated list>
    case " $2 " in *" $1 "*) return 0 ;; esac
    return 1
}

# gc_decode <encoded> — prints the decoded text; rc 1 on an unknown or
# unterminated token. GC_PLAIN/GC_REPO/... must be set for path tokens (an
# unset one decodes to the token name in angle brackets, enough for --check).
gc_decode() {
    local s="$1" out="" tok byte
    while [[ "$s" == *"{{"* ]]; do
        out+="${s%%"{{"*}"
        s="${s#*"{{"}"
        # A literal `{` right before a token (`f() {{{NL}}`): `{{{X}}` is `{`
        # followed by `{{X}}`, so extra leading braces are literal.
        while [[ "$s" == "{"* ]]; do out+="{"; s="${s#"{"}"; done
        [[ "$s" == *"}}"* ]] || return 1
        tok="${s%%"}}"*}"
        s="${s#*"}}"}"
        case "$tok" in
            "") ;;
            NL) out+=$'\n' ;;
            TAB) out+=$'\t' ;;
            LB) out+='{{' ;;
            X:[0-9a-fA-F][0-9a-fA-F])
                printf -v byte "\\x${tok#X:}"
                out+="$byte" ;;
            PLAIN) out+="${GC_PLAIN:-<PLAIN>}" ;;
            REPO) out+="${GC_REPO:-<REPO>}" ;;
            WT) out+="${GC_WT:-<WT>}" ;;
            PEER) out+="${GC_PEER:-<PEER>}" ;;
            OUT) out+="${GC_OUT:-<OUT>}" ;;
            GONE) out+="${GC_FIX:-<FIX>}/gone" ;;
            HOME) out+="${HOME:-<HOME>}" ;;
            *) return 1 ;;
        esac
    done
    out+="$s"
    printf '%s' "$out"
}

# gc_validate_line <lineno> <raw line> — prints one problem per line, rc 1 if any.
gc_validate_line() {
    local n="$1" line="$2" bad=0 p
    # shellcheck disable=SC2034  # note: parsed, not validated
    local expect area cmd mounts cwd envs status source note config
    gc_parse_line "$line"
    if [[ "$GC_NF" -gt 10 ]]; then echo "line $n: more than 10 columns"; bad=1; fi
    _gc_in "$expect" "$GC_VERDICTS" || { echo "line $n: bad expect '$expect'"; bad=1; }
    [[ -n "$area" ]] || { echo "line $n: empty area"; bad=1; }
    [[ -n "$cmd" ]] || { echo "line $n: empty command"; bad=1; }
    gc_decode "$cmd" >/dev/null || { echo "line $n: bad token in command"; bad=1; }
    [[ -z "$mounts" ]] || _gc_in "$mounts" "$GC_MOUNTS" || { echo "line $n: bad mounts '$mounts'"; bad=1; }
    [[ -z "$cwd" ]] || _gc_in "$cwd" "$GC_CWDS" || { echo "line $n: bad cwd '$cwd'"; bad=1; }
    [[ -z "$status" ]] || _gc_in "$status" "$GC_STATUSES" || { echo "line $n: bad status '$status'"; bad=1; }
    if [[ "$status" == open-bug && "$source" != \#* ]]; then
        echo "line $n: open-bug needs an issue/PR source (#NNNN)"; bad=1
    fi
    if [[ -n "$envs" ]]; then
        for p in $envs; do
            [[ "$p" =~ ^[A-Za-z_][A-Za-z0-9_]*= ]] || { echo "line $n: bad env pair '$p'"; bad=1; }
            gc_decode "$p" >/dev/null || { echo "line $n: bad token in env"; bad=1; }
        done
    fi
    if [[ -n "$config" ]] && ! printf '%s' "$config" | jq -e 'type == "object"' >/dev/null 2>&1; then
        echo "line $n: config is not a JSON object"; bad=1
    fi
    for p in "${GC_FORBIDDEN_RAW[@]}"; do
        [[ "$line" == *"$p"* ]] && { echo "line $n: raw catastrophic phrase (break it with {{}})"; bad=1; }
    done
    # One command line at a time: {{NL}} and the column tabs end an argument
    # list, so a later line's flag cannot be read as an earlier rm's.
    local -a segs=()
    IFS=$'\t' read -r -a segs <<<"${line//\{\{NL\}\}/$'\t'}"
    for p in "${GC_FORBIDDEN_RE[@]}"; do
        for s in "${segs[@]}"; do
            [[ "$s" =~ $p ]] && { echo "line $n: raw catastrophic command shape (break it with {{}})"; bad=1; break; }
        done
    done
    return "$bad"
}

# gc_validate_file <corpus> — prints problems; rc 1 if any. Also prints
# "rows=<n>" on success.
gc_validate_file() {
    local file="$1" n=0 rows=0 bad=0 line
    while IFS= read -r line || [[ -n "$line" ]]; do
        n=$((n + 1))
        [[ -z "${line// }" || "$line" == \#* ]] && continue
        rows=$((rows + 1))
        gc_validate_line "$n" "$line" || bad=1
    done <"$file"
    [[ "$bad" -eq 0 ]] && echo "rows=$rows"
    return "$bad"
}

_gc_init_repo() { # <dir>
    mkdir -p "$1"
    git -C "$1" init -q >/dev/null 2>&1
    git -C "$1" checkout -q -b main >/dev/null 2>&1 || true
    git -C "$1" -c user.email=corpus@loom -c user.name=corpus \
        commit -q --allow-empty -m init >/dev/null 2>&1
}

# gc_build_fixture <dir> [config-json] — builds the fixture tree under <dir>.
gc_build_fixture() {
    local d="$1" cfg="${2:-}" r
    mkdir -p "$d"
    d="$(cd "$d" && pwd -P)"
    _gc_init_repo "$d/plain"
    r="$d/repo"
    _gc_init_repo "$r"
    mkdir -p "$r/defaults/hooks" "$r/.loom/worktrees" "$r/.loom/scripts"
    printf '#!/usr/bin/env bash\n' >"$r/.loom/scripts/worktree.sh"
    chmod +x "$r/.loom/scripts/worktree.sh"
    git -C "$r" worktree add -q "$r/.loom/worktrees/issue-1" -b feature/issue-1 >/dev/null 2>&1
    git -C "$r" worktree add -q "$r/.loom/worktrees/issue-2" -b feature/issue-2 >/dev/null 2>&1
    mkdir -p "$r/.loom/worktrees/issue-1/src" "$r/.loom/worktrees/issue-2/src"
    : >"$r/.loom/worktrees/issue-1/.loom-managed"
    : >"$r/.loom/worktrees/issue-2/.loom-managed"
    ln -s "$r/.loom/worktrees/issue-1" "$r/link-to-wt"
    mkdir -p "$d/out"
    ln -s "$r" "$d/out/link-to-repo"
    if [[ -n "$cfg" ]]; then
        mkdir -p "$d/plain/.loom"
        printf '%s' "$cfg" >"$d/plain/.loom/config.json"
        printf '%s' "$cfg" >"$r/.loom/config.json"
    fi
    cat >"$d/mounts" <<'M'
/dev/root / ext4 rw 0 0
tmpfs /dev/shm tmpfs rw 0 0
tmpfs /run/user/1000 tmpfs rw 0 0
ramfs /mnt/ramdisk ramfs rw 0 0
M
    cat >"$d/mounts-tmp-tmpfs" <<'M'
/dev/root / ext4 rw 0 0
tmpfs /tmp tmpfs rw 0 0
M
}

# gc_use_fixture <dir> — points the path tokens at a built fixture.
gc_use_fixture() {
    GC_FIX="$1"
    GC_PLAIN="$1/plain"
    GC_REPO="$1/repo"
    GC_WT="$1/repo/.loom/worktrees/issue-1"
    GC_PEER="$1/repo/.loom/worktrees/issue-2"
    GC_OUT="$1/out"
}

# gc_fixture_root — a fresh directory for fixtures, under /var/tmp when it is
# writable (see the format note above), else the default temp dir.
gc_fixture_root() {
    local d
    d="$(mktemp -d /var/tmp/guard-corpus.XXXXXX 2>/dev/null)" || d="$(mktemp -d)"
    (cd "$d" && pwd -P)
}

# The hermetic unset list of guard-destructive-harness.sh: ambient overrides
# must not skew a verdict.
gc_hermetic_env() {
    unset LOOM_FORCE_SCOPE LOOM_DEFAULT_BRANCH LOOM_GUARD_SQL LOOM_GUARD_CLOUD \
          LOOM_GUARD_REVERSIBLE_GH LOOM_RM_SCOPE LOOM_GUARD_READONLY_FASTPATH \
          LOOM_GUARD_WORKTREE_ISOLATION LOOM_WORKTREE_PATH LOOM_WORKTREE_ROOT \
          LOOM_WORKSPACE LOOM_GUARD_DECISION_LOG LOOM_GUARD_DECISION_LOG_FILE \
          LOOM_GUARD_STASH_SCOPE LOOM_ROLE LOOM_GUARD_CARGO_CLEAN CARGO_TARGET_DIR \
          LOOM_GUARD_SCRATCH_ROOT LOOM_SWEEP_ID LOOM_GUARD_TMPFS_SCRATCH \
          REPO_GUARD_TMPFS_SCRATCH LOOM_TRACE_CONTEXT_FILE LOOM_TRACEPARENT \
          LOOM_DAEMON_SELF_BIN
}

gc_cwd_path() { # <cwd kind>
    case "${1:-plain}" in
        plain) printf '%s' "$GC_PLAIN" ;;
        main-checkout) printf '%s' "$GC_REPO" ;;
        worktree) printf '%s' "$GC_WT" ;;
        peer-worktree) printf '%s' "$GC_PEER" ;;
        outside) printf '%s' "$GC_OUT" ;;
    esac
}

gc_mounts_path() { # <variant>
    case "${1:-}" in
        unreadable) printf '%s' "$GC_FIX/no-such-mount-table" ;;
        tmp-tmpfs) printf '%s' "$GC_FIX/mounts-tmp-tmpfs" ;;
        *) printf '%s' "$GC_FIX/mounts" ;;
    esac
}

# gc_verdict <guard-command> <encoded command> [mounts] [cwd] [env]
# Runs the guard command (a shell command line; the hook JSON arrives on its
# stdin) and prints allow | ask | deny | error. No output = allow; exit 2 with
# no decision = deny (a Claude Code hook's blocking exit).
gc_verdict() {
    local guard="$1" cmd mt cwd out rc=0 p
    local -a envv=()
    cmd="$(gc_decode "$2")" || { echo error; return; }
    mt="$(gc_mounts_path "${3:-}")"
    cwd="$(gc_cwd_path "${4:-}")"
    if [[ -n "${5:-}" ]]; then
        for p in $5; do envv+=("$(gc_decode "$p")"); done
    fi
    out="$(jq -n --arg c "$cmd" --arg d "$cwd" \
            '{tool_name:"Bash",tool_input:{command:$c},cwd:$d}' \
        | env REPO_GUARD_MOUNTS_FILE="$mt" LOOM_GUARD_MOUNTS_FILE="$mt" \
              ${envv[@]+"${envv[@]}"} sh -c "$guard" 2>/dev/null)" || rc=$?
    if [[ -z "$out" ]]; then
        case "$rc" in 0) echo allow ;; 2) echo deny ;; *) echo error ;; esac
        return
    fi
    printf '%s' "$out" | jq -r '.hookSpecificOutput.permissionDecision // "allow"' 2>/dev/null || echo error
}

# gc_rank <verdict> — strictness order, for "matches or is stricter".
gc_rank() {
    case "$1" in allow) echo 0 ;; ask) echo 1 ;; deny) echo 2 ;; *) echo -1 ;; esac
}
