#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — rm scope.
#
# One slice of the former monolithic tests/hooks/test-guard-destructive.sh,
# split per #7741. Shared fixtures, assertions and catastrophic-phrase payloads
# live in tests/hooks/lib/guard-destructive-harness.sh.
#
# Usage: ./tests/hooks/test-guard-destructive-rm-scope.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

echo -e "${YELLOW}--- Repo-scoped rm guard (guards.rmScope / LOOM_RM_SCOPE) (#3610, #3628) ---${NC}"
# =========================================================================
#
# As of #3628 (ADR Option B) the guard ships with rmScope REPO by default:
# catastrophic top-level targets deny in every mode, AND an outside-repo deep
# path is DENIED unless it is under the repo/worktree areas or on the built-in
# ephemeral allowlist (system temp dirs + the Claude scratchpad). The legacy
# permissive behaviour (allow every deeper subpath, including outside-repo) is
# now an explicit opt-out via guards.rmScope:"off"/"permissive" or
# LOOM_RM_SCOPE=off. The 8-case matrix from the issue is asserted in BOTH
# states, plus worktree-root and env-override cases.
#
# NB: normalize_abs_path() is LEXICAL (no symlink resolution), so the allowlist
# lists both /tmp and /private/tmp (and the /var/tmp, /var/folders pairs). These
# temp-root cases pass in both toggle states — under OFF because a deep subpath
# is always allowed, under repo because they are on the ephemeral allowlist.

# ---- Matrix in the DEFAULT state: repo semantics (safe-by-default, #3628). ----
# rmScope absent → repo. Uses the real REPO_ROOT (loom checkout) as cwd.
assert_allow "rmScope default: rm -f /tmp/x/foo.tsv allowed (ephemeral)" \
    "rm -f /tmp/x/foo.tsv" "$REPO_ROOT"
assert_allow "rmScope default: rm -rf scratchpad path allowed (ephemeral)" \
    "rm -rf /private/tmp/claude-501/-Users-x/abc/scratchpad/z" "$REPO_ROOT"
assert_allow "rmScope default: rm -rf \$TMPDIR /var/folders path allowed (ephemeral)" \
    "rm -rf /var/folders/ab/cd/T/tmp.123" "$REPO_ROOT"
assert_deny "rmScope default: rm -rf bare /tmp still denied (top-level rule)" \
    "rm -rf /tmp" "$REPO_ROOT"
assert_deny "rmScope default: rm -rf / still denied (catastrophic rule)" \
    "rm -rf /" "$REPO_ROOT"
# The key behaviour-change rows: outside-repo deep paths are now DENIED by default.
assert_deny "rmScope default: rm -rf outside-repo /opt path denied (NEW default)" \
    "rm -rf /opt/some-vendor/important" "$REPO_ROOT"
assert_deny "rmScope default: rm -rf outside-repo /Users path denied (NEW default)" \
    "rm -rf /Users/someone/important" "$REPO_ROOT"
assert_allow "rmScope default: rm -rf under repo root allowed" \
    "rm -rf $REPO_ROOT/.loom/tmp/x" "$REPO_ROOT"

# ---- Explicit opt-out block: guards.rmScope:"off"/"permissive" restores the
# ---- OLD permissive behaviour (outside-repo deep rm allowed again). ----
RMSCOPE_OFF_REPO=$(make_sql_repo '{"guards":{"rmScope":"off"}}')
assert_allow "rmScope config-off: outside-repo path allowed again (opt-out)" \
    "rm -rf /opt/some-vendor/important" "$RMSCOPE_OFF_REPO"
assert_allow "rmScope config-off: outside-repo /Users path allowed again (opt-out)" \
    "rm -rf /Users/someone/important" "$RMSCOPE_OFF_REPO"
assert_deny "rmScope config-off: bare /tmp still denied (catastrophic rule holds)" \
    "rm -rf /tmp" "$RMSCOPE_OFF_REPO"
assert_deny "rmScope config-off: / still denied (catastrophic rule holds)" \
    "rm -rf /" "$RMSCOPE_OFF_REPO"

# "permissive" is a recognized synonym for "off".
RMSCOPE_PERM_REPO=$(make_sql_repo '{"guards":{"rmScope":"permissive"}}')
assert_allow "rmScope config-permissive: outside-repo path allowed (synonym for off)" \
    "rm -rf /opt/some-vendor/important" "$RMSCOPE_PERM_REPO"
assert_deny "rmScope config-permissive: bare /tmp still denied" \
    "rm -rf /tmp" "$RMSCOPE_PERM_REPO"

# Env opt-out: LOOM_RM_SCOPE=off / permissive restore permissive behaviour even
# with no config key present (default would otherwise be repo).
assert_allow_env "rmScope env-off: outside-repo path allowed (env opt-out)" \
    "LOOM_RM_SCOPE=off" "rm -rf /opt/some-vendor/important" "$REPO_ROOT"
assert_allow_env "rmScope env-permissive: outside-repo path allowed (env synonym)" \
    "LOOM_RM_SCOPE=permissive" "rm -rf /opt/some-vendor/important" "$REPO_ROOT"
assert_deny_env "rmScope env-off: bare /tmp still denied (catastrophic rule holds)" \
    "LOOM_RM_SCOPE=off" "rm -rf /tmp" "$REPO_ROOT"

# ---- Matrix in the repo (on) state, driven by the env toggle. ----
assert_allow_env "rmScope repo: rm -f /tmp/x/foo.tsv allowed (ephemeral)" \
    "LOOM_RM_SCOPE=repo" "rm -f /tmp/x/foo.tsv" "$REPO_ROOT"
assert_allow_env "rmScope repo: scratchpad path allowed (ephemeral)" \
    "LOOM_RM_SCOPE=repo" "rm -rf /private/tmp/claude-501/-Users-x/abc/scratchpad/z" "$REPO_ROOT"
assert_allow_env "rmScope repo: \$TMPDIR /var/folders path allowed (ephemeral)" \
    "LOOM_RM_SCOPE=repo" "rm -rf /var/folders/ab/cd/T/tmp.123" "$REPO_ROOT"
assert_deny_env "rmScope repo: bare /tmp denied (top-level rule)" \
    "LOOM_RM_SCOPE=repo" "rm -rf /tmp" "$REPO_ROOT"
assert_deny_env "rmScope repo: / denied (catastrophic rule)" \
    "LOOM_RM_SCOPE=repo" "rm -rf /" "$REPO_ROOT"
# The new row: an outside-repo deep path is now DENIED under repo mode.
assert_deny_env "rmScope repo: outside-repo path denied (NEW)" \
    "LOOM_RM_SCOPE=repo" "rm -rf /opt/some-vendor/important" "$REPO_ROOT"
assert_deny_env "rmScope repo: outside-repo /Users path denied (NEW)" \
    "LOOM_RM_SCOPE=repo" "rm -rf /Users/someone/important" "$REPO_ROOT"
assert_allow_env "rmScope repo: under repo root allowed" \
    "LOOM_RM_SCOPE=repo" "rm -rf $REPO_ROOT/.loom/tmp/x" "$REPO_ROOT"
assert_allow_env "rmScope repo: relative subpath under repo allowed" \
    "LOOM_RM_SCOPE=repo" "rm -rf build-artifacts/tmp/x" "$REPO_ROOT"

# ---- #6814: a QUOTED absolute rm target must classify the same as its
# ---- unquoted twin -- quoting alone must never flip DENY into ALLOW.
#
# extract_rm_targets() emits tokens with quote characters preserved verbatim
# (qsplit's contract), so a quoted absolute target ('/opt/evil', "/opt/evil")
# starts with a quote character rather than `/`. Without unquoting the target
# first (mirroring the write-confinement fix, #4926), the `= /*` classification
# test wrongly calls it RELATIVE and cwd-joins it into
# "$REPO_ROOT/'/opt/evil'", which lexically starts with $REPO_ROOT and so
# wrongly passes the IN_SCOPE prefix check -- admitting an out-of-repo rm by
# simply quoting it.
for _q6814 in "'" '"'; do
    assert_deny_env "rmScope repo (#6814): ${_q6814}-quoted out-of-repo absolute rm target denies" \
        "LOOM_RM_SCOPE=repo" "rm -rf ${_q6814}/opt/some-vendor/important${_q6814}" "$REPO_ROOT"
done
unset _q6814

# Control: a quoted IN-repo absolute path still allows -- unquoting changes
# only the absolute/relative classification, never the containment test.
assert_allow_env "rmScope repo (#6814): double-quoted in-repo absolute rm target still allows" \
    "LOOM_RM_SCOPE=repo" "rm -rf \"$REPO_ROOT/.loom/tmp/x\"" "$REPO_ROOT"

# Control: a quoted /tmp path still allows via the ephemeral allowlist.
assert_allow_env "rmScope repo (#6814): single-quoted /tmp path still allows (ephemeral allowlist)" \
    "LOOM_RM_SCOPE=repo" "rm -rf '/tmp/x/foo'" "$REPO_ROOT"

# Edge case: an unbalanced/unterminated quote. strip_target_quoting() reports
# failure and the caller falls back to the raw, quote-preserved token -- i.e.
# today's (pre-#6814) verdict for this exact shape, never a NEW widening. The
# raw token still starts with `'`, not `/`, so it is still misclassified as
# relative and cwd-joined into $REPO_ROOT, which is in scope -- the same
# ALLOW this command already produced before this fix. Per
# strip_target_quoting()'s documented contract, an unbalanced quote may only
# ever keep today's verdict, never widen a deny into an allow (and, by the
# same token, never narrow an existing allow into a deny either).
assert_allow_env "rmScope repo (#6814): unbalanced leading quote in out-of-repo target keeps pre-fix verdict (allow)" \
    "LOOM_RM_SCOPE=repo" "rm -rf '/opt/some-vendor/important" "$REPO_ROOT"

# Prefix-boundary precision: /tmpfoo is NOT admitted by the /tmp/ allowlist
# entry (the trailing slash prevents a name-prefix sibling from slipping in).
assert_deny_env "rmScope repo: /tmpfoo/x denied (not the /tmp/ allowlist prefix)" \
    "LOOM_RM_SCOPE=repo" "rm -rf /tmpfoo/x" "$REPO_ROOT"

# ---- Worktree-root cases (configured external volume + env override). ----
# Configured worktree.root in .loom/config.json admits its subtree. The temp
# repo's basename namespaces the resolved root (mirrors loom_worktree_root()).
RMSCOPE_WT_REPO=$(make_sql_repo '{"guards":{"rmScope":"repo"},"worktree":{"root":"/Volumes/scratch/loom-wt"}}')
RMSCOPE_WT_BN=$(basename "$RMSCOPE_WT_REPO")
assert_allow "rmScope repo: configured external worktree.root subtree allowed" \
    "rm -rf /Volumes/scratch/loom-wt/$RMSCOPE_WT_BN/issue-5/foo" "$RMSCOPE_WT_REPO"
assert_deny "rmScope repo: path outside configured worktree.root still denied" \
    "rm -rf /Volumes/other/loom-wt/$RMSCOPE_WT_BN/issue-5/foo" "$RMSCOPE_WT_REPO"

# LOOM_WORKTREE_ROOT env override wins over config default. Config enables
# rmScope; the single env slot carries the worktree-root override.
RMSCOPE_ENVWT_REPO=$(make_sql_repo '{"guards":{"rmScope":"repo"}}')
RMSCOPE_ENVWT_BN=$(basename "$RMSCOPE_ENVWT_REPO")
assert_allow_env "rmScope repo: LOOM_WORKTREE_ROOT env override admits external worktree" \
    "LOOM_WORKTREE_ROOT=/Volumes/ext/wt" "rm -rf /Volumes/ext/wt/$RMSCOPE_ENVWT_BN/issue-9/x" "$RMSCOPE_ENVWT_REPO"

# ---- Env-overrides-config for the toggle itself. ----
RMSCOPE_ON_REPO=$(make_sql_repo '{"guards":{"rmScope":"repo"}}')
# Config repo + no env → outside-repo denied.
assert_deny "rmScope config-on: outside-repo path denied" \
    "rm -rf /opt/some-vendor/important" "$RMSCOPE_ON_REPO"
# LOOM_RM_SCOPE=off overrides config repo → back to permissive (outside allowed).
assert_allow_env "rmScope: LOOM_RM_SCOPE=off overrides config repo (outside allowed)" \
    "LOOM_RM_SCOPE=off" "rm -rf /opt/some-vendor/important" "$RMSCOPE_ON_REPO"

# ---- Malformed config falls through to REPO (the safe default, #3628). ----
# The jq parse failure is caught by the `|| mode=repo` fallback, so a broken
# config now resolves to repo — outside-repo deep rm is denied, not allowed.
RMSCOPE_BAD_REPO=$(make_sql_repo '{ this is not valid json ')
assert_deny "rmScope malformed-config: outside-repo path denied (falls through to repo)" \
    "rm -rf /opt/some-vendor/important" "$RMSCOPE_BAD_REPO"
# The malformed config must still not trip the ERR trap or weaken other guards.
assert_deny "rmScope malformed-config: bare /tmp still denied" \
    "rm -rf /tmp" "$RMSCOPE_BAD_REPO"

# ---- Repo mode must NOT weaken unrelated guards. ----
assert_deny_env "rmScope repo: force-push to main still blocked" \
    "LOOM_RM_SCOPE=repo" "git push --force origin main" "$REPO_ROOT"
assert_deny_env "rmScope repo: gh repo delete still blocked" \
    "LOOM_RM_SCOPE=repo" "gh repo delete myrepo --yes" "$REPO_ROOT"

# ---- Unresolved-variable fail-closed branch (rjwalters/repo#244, fixing
# ---- #239; issue #5928). A target whose PATH ROOT is an unexpanded shell
# ---- variable cannot be classified against $REPO_ROOT by the string-prefix
# ---- scope check — `$CWD/$target` concatenation would build a literal
# ---- string that lexically starts with $REPO_ROOT regardless of what the
# ---- variable actually expands to at runtime — so it must fail closed
# ---- instead of falling through to that check.
assert_deny_env "rmScope repo: rm -rf \"\$p\" (double-quoted var, whole target) denies" \
    "LOOM_RM_SCOPE=repo" 'rm -rf "$p"' "$REPO_ROOT"
assert_deny_env "rmScope repo: rm -f \"\$TMP\" denies" \
    "LOOM_RM_SCOPE=repo" 'rm -f "$TMP"' "$REPO_ROOT"
assert_deny_env "rmScope repo: sudo rm -f \"\$DROPIN\" denies" \
    "LOOM_RM_SCOPE=repo" 'sudo rm -f "$DROPIN"' "$REPO_ROOT"
assert_deny_env "rmScope repo: rm -rf \$p (bare/unquoted var) denies" \
    "LOOM_RM_SCOPE=repo" 'rm -rf $p' "$REPO_ROOT"
# #239's exact regression shape: the variable is assigned in the SAME
# command to a value outside the repo, then rm'd unexpanded by this guard —
# must still deny (the guard cannot see the assignment, only the literal
# rm argument text).
assert_deny_env "rmScope repo: #239 regression — p=<outside-repo path>; rm -rf \"\$p\" denies" \
    "LOOM_RM_SCOPE=repo" 'p=/opt/vendor/important; rm -rf "$p"' "$REPO_ROOT"
# Deliberately NOT denied: a `$` only in the FINAL path component is a known
# directory with an unresolved filename — out of scope for this branch (the
# existing string-prefix scope check still classifies it correctly).
assert_allow_env "rmScope repo: rm -rf ./build/out-\$STAMP.log (var in final component only) allowed" \
    "LOOM_RM_SCOPE=repo" 'rm -rf ./build-artifacts/out-$STAMP.log' "$REPO_ROOT"
# Deliberately NOT denied: a LITERAL `$` (single-quoted) is a real file named
# `$p` under the repo, not an unresolved variable — quoting must not be
# treated as an expansion.
assert_allow_env "rmScope repo: rm -rf './\$p' (literal filename, single-quoted) allowed" \
    "LOOM_RM_SCOPE=repo" "rm -rf './\$p'" "$REPO_ROOT"
# The opt-out (guards.rmScope=off/permissive) must remain byte-for-byte
# permissive — the new branch lives entirely inside the rm_scope_repo_enabled()
# gate and must not fire when that gate is off.
assert_allow_env "rmScope off: rm -rf \"\$p\" allowed (unresolved-var check does not apply)" \
    "LOOM_RM_SCOPE=off" 'rm -rf "$p"' "$REPO_ROOT"
RMSCOPE_UNRESOLVED_PERM_REPO=$(make_sql_repo '{"guards":{"rmScope":"permissive"}}')
assert_allow "rmScope config-permissive: rm -rf \"\$p\" allowed (unresolved-var check does not apply)" \
    'rm -rf "$p"' "$RMSCOPE_UNRESOLVED_PERM_REPO"
[[ -n "$RMSCOPE_UNRESOLVED_PERM_REPO" && "$RMSCOPE_UNRESOLVED_PERM_REPO" != "/" && -d "$RMSCOPE_UNRESOLVED_PERM_REPO/.loom" ]] && rm -rf "$RMSCOPE_UNRESOLVED_PERM_REPO"

# ---- #15221: an rm hidden behind a function-definition header or a leading
# ---- group/subshell opener is scored exactly like its top-level twin.
# ---- extract_rm_targets() keys the rm on the segment COMMAND WORD, and
# ---- qsplit() breaks only on ;/&/| — so `probe() { rm -f "$X/y"; }` kept
# ---- the rm mid-segment behind the header and EVERY rm-scope check skipped
# ---- it, while the identical rm at top level (or after any earlier ;
# ---- statement in the body) denied. The scan now strips `name() {`,
# ---- `name() (`, `function name [()] {` headers and leading `{ `/`( `
# ---- openers before the ^rm test (mirroring the extract_write_targets()
# ---- cd-tracker opener strip, #12082). `do`/`then`/`else`/`if` openers are
# ---- deliberately out of scope (#15221; see the #9323/#9601 block comment
# ---- at the loop-variable resolver for that measurement bar).
# Rows 2/3/4/7 of the issue: same deny, same reason, as the top-level twin.
assert_deny_reason_matches "rmScope default (#15221): rm as only statement of a function body denies unresolved-var (issue row 2)" \
    'WT="$(echo /tmp)"; probe() { rm -f "$WT/.probe-receipt"; }; probe' 'is an unexpanded shell variable from the path root down' "$REPO_ROOT"
assert_deny_reason_matches "rmScope default (#15221): two-var function-body rm target denies (issue row 3)" \
    'WT="$(echo /tmp)"; NAME=".probe-receipt"; probe() { rm -f "$WT/$NAME"; }; probe' 'is an unexpanded shell variable from the path root down' "$REPO_ROOT"
assert_deny_reason_matches "rmScope default (#15221): never-assigned root in function body denies (issue row 4)" \
    'probe() { rm -f "$NOPE/.probe-receipt"; }; probe' 'is an unexpanded shell variable from the path root down' "$REPO_ROOT"
assert_deny_reason_matches "rmScope default (#15221): \$HOME-rooted unresolvable target in function body denies (issue row 7)" \
    'X="$HOME/probe"; probe() { rm -rf "$X/dir"; }; probe' 'is an unexpanded shell variable from the path root down' "$REPO_ROOT"
# Grouping openers in the same segment, and the other definition spellings.
assert_deny_reason_matches "rmScope default (#15221): { rm … } group denies unresolved-var" \
    '{ rm -f "$NOPE/.p"; }' 'is an unexpanded shell variable from the path root down' "$REPO_ROOT"
assert_deny_reason_matches "rmScope default (#15221): ( rm … ) subshell denies unresolved-var" \
    '( rm -f "$NOPE/.p" )' 'is an unexpanded shell variable from the path root down' "$REPO_ROOT"
assert_deny_reason_matches "rmScope default (#15221): function keyword body denies unresolved-var" \
    'function probe { rm -f "$NOPE/.p"; }; probe' 'is an unexpanded shell variable from the path root down' "$REPO_ROOT"
assert_deny_reason_matches "rmScope default (#15221): function keyword + parens body denies unresolved-var" \
    'function probe() { rm -f "$NOPE/.p"; }; probe' 'is an unexpanded shell variable from the path root down' "$REPO_ROOT"
assert_deny_reason_matches "rmScope default (#15221): space before parens, name () { rm … } denies unresolved-var" \
    'probe () { rm -f "$NOPE/.p"; }; probe' 'is an unexpanded shell variable from the path root down' "$REPO_ROOT"
assert_deny_reason_matches "rmScope default (#15221): function keyword + space before parens denies unresolved-var" \
    'function probe () { rm -f "$NOPE/.p"; }; probe' 'is an unexpanded shell variable from the path root down' "$REPO_ROOT"
assert_deny_reason_matches "rmScope default (#15221): hyphenated bash function name my-probe() denies unresolved-var" \
    'my-probe() { rm -f "$NOPE/.p"; }; my-probe' 'is an unexpanded shell variable from the path root down' "$REPO_ROOT"
assert_deny_reason_matches "rmScope default (#15221): dotted bash function name my.probe() denies unresolved-var" \
    'my.probe() { rm -f "$NOPE/.p"; }; my.probe' 'is an unexpanded shell variable from the path root down' "$REPO_ROOT"
assert_deny_reason_matches "rmScope default (#15221): colon-namespaced bash function name ns:probe() denies unresolved-var" \
    'ns:probe() { rm -f "$NOPE/.p"; }; ns:probe' 'is an unexpanded shell variable from the path root down' "$REPO_ROOT"
assert_deny_reason_matches "rmScope default (#15221): function keyword + hyphenated bash name denies unresolved-var" \
    'function my-probe { rm -f "$NOPE/.p"; }; my-probe' 'is an unexpanded shell variable from the path root down' "$REPO_ROOT"
assert_deny_reason_matches "rmScope default (#15221): slash-namespaced bash function name pkg/clean() denies unresolved-var" \
    'pkg/clean() { rm -f "$NOPE/.p"; }; pkg/clean' 'is an unexpanded shell variable from the path root down' "$REPO_ROOT"
assert_deny_reason_matches "rmScope default (#15221): leading-dot bash function name .priv() denies unresolved-var" \
    '.priv() { rm -f "$NOPE/.p"; }; .priv' 'is an unexpanded shell variable from the path root down' "$REPO_ROOT"
assert_deny_reason_matches "rmScope default (#15221): subshell function body denies unresolved-var" \
    'probe() ( rm -f "$NOPE/.p" ); probe' 'is an unexpanded shell variable from the path root down' "$REPO_ROOT"
# A definition that is never invoked is scanned the same way — defining it is
# enough to make the rm visible to the tokenizer (fail closed).
assert_deny_reason_matches "rmScope default (#15221): never-invoked function definition denies unresolved-var" \
    'probe() { rm -f "$NOPE/.p"; }' 'is an unexpanded shell variable from the path root down' "$REPO_ROOT"
# The opener strip runs BEFORE the sudo strip, so a sudo inside a subshell
# resolves too.
assert_deny_reason_matches "rmScope default (#15221): ( sudo rm … ) denies unresolved-var" \
    '( sudo rm -f "$NOPE/.p" )' 'is an unexpanded shell variable from the path root down' "$REPO_ROOT"
# Controls: a literal in-scope or ephemeral target in a single-statement
# function body still allows, the same-command mktemp fast path (#6520) still
# resolves a function-body rm, and only OPENERS are stripped — an `echo`
# whose arguments merely contain the word rm stays invisible to the scan.
assert_allow "rmScope default (#15221): function-body rm on literal ephemeral path allows" \
    'probe() { rm -f /tmp/x/foo; }; probe' "$REPO_ROOT"
assert_allow "rmScope default (#15221): function-body rm on literal in-repo path allows" \
    "probe() { rm -rf $REPO_ROOT/.loom/tmp/x; }; probe" "$REPO_ROOT"
assert_allow_env "rmScope repo (#15221): function-body rm on same-command mktemp -d var still allows (#6520)" \
    "LOOM_RM_SCOPE=repo" 'D=$(mktemp -d); probe() { rm -rf "$D"; }; probe' "$REPO_ROOT"
# A subshell close is shell syntax, even when it touches the last operand.
assert_allow "rmScope default (#15221): spaced subshell close after an ephemeral target outside the repo cwd" \
    'cd /usr && finish() ( rm -f /tmp/x/foo ); finish' "$REPO_ROOT"
assert_allow "rmScope default (#15221): adjacent subshell close after a proven mktemp target" \
    'D=$(mktemp -d); finish() ( rm -rf "$D"); finish' "$REPO_ROOT"
assert_allow "rmScope default (#15221): nested subshell closes after a proven mktemp target" \
    'D=$(mktemp -d); function finish { ( ( rm -rf "$D") ); }; finish' "$REPO_ROOT"
assert_allow "rmScope default (#15221): redirection on the subshell body follows the rm operands" \
    'cd /usr && finish() ( rm -f /tmp/x/foo ) >/dev/null; finish' "$REPO_ROOT"
assert_allow "#15221: continued redirection follows the subshell close" \
    'cd /usr && finish() ( rm -f /tmp/x/foo ) \
        2>/dev/null; finish' "$REPO_ROOT"
assert_allow "#15221: continued AND-list follows the subshell close" \
    'cd /usr && finish() ( rm -f /tmp/x/foo ) \
        && finish' "$REPO_ROOT"
# Judge round 4: operands are what Bash passes to rm, and a function body's
# relative operand resolves in the directory of the CALL, not the definition.
assert_allow "#15221: quoted filename with spaces stays one operand in a function body" \
    'cd /usr && finish() { rm -f "/tmp/loom judge note"; }; finish' "$REPO_ROOT"
assert_allow "#15221: redirection attached to a function-body rm is not an operand" \
    'cd /usr && finish() { rm -f /tmp/loom-judge-note 2>/dev/null; }; finish' "$REPO_ROOT"
assert_allow "#15221: top-level quoted filename with spaces stays one operand" \
    'rm -f "/tmp/loom judge note"' "$REPO_ROOT"
assert_allow "#15221: top-level attached redirection is not an operand" \
    'rm -f /tmp/loom-judge-note 2>/dev/null' "$REPO_ROOT"
assert_allow "#15221: function defined under /usr but called after cd /tmp resolves in /tmp" \
    'cd /usr && finish() { rm -f local-note; }; cd /tmp && finish' "$REPO_ROOT"
assert_allow "#15221: same call-directory rule for a subshell body" \
    'cd /usr && finish() ( rm -f local-note ); cd /tmp && finish' "$REPO_ROOT"
assert_allow "#15221: same call-directory rule for the function keyword form" \
    'cd /usr && function finish { rm -f local-note; }; cd /tmp && finish' "$REPO_ROOT"
assert_deny_reason_matches "#15221: function called under /usr resolves its relative operand there" \
    'cd /usr && finish() ( rm -f local-note ) && finish' '/usr/local-note$' "$REPO_ROOT"
# #15463: bash requires `;` before the `}` of a brace body, and qsplit() makes
# that `;` a segment separator whose operator dropped the cd link before the
# call site — so the brace-bodied spelling of the row above ALLOWED while its
# subshell twin and the top-level `cd /usr && rm -f local-note` denied. A `}`
# closing a definition opened on the line now restores the directory state its
# header saw. The `;` AFTER the definition (the `;`-call rows) still breaks the
# link exactly as before (#15169), and a call from inside the repo still allows.
assert_deny_reason_matches "#15463: brace-bodied function called under /usr resolves its relative operand there" \
    'cd /usr && finish() { rm -f local-note; } && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#15463: same for the function keyword form" \
    'cd /usr && function finish { rm -f local-note; } && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#15463: same for the function keyword + parens form" \
    'cd /usr && function finish() { rm -f local-note; } && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#15463: same for the function keyword + space before parens" \
    'cd /usr && function finish () { rm -f local-note; } && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#15463: redirection on the brace body does not hide its closing brace" \
    'cd /usr && finish() { rm -f local-note; } 2>/dev/null && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#15463: nested brace-bodied definition keeps the call directory" \
    'cd /usr && outer() { finish() { rm -f local-note; }; } && finish' '/usr/local-note$' "$REPO_ROOT"
# Controls: the shell-expanded literal repo path, like the #15221 in-repo
# control above — a variable `cd "$REPO_ROOT"` is the unresolved-variable
# dimension (#15221/#15224), whose top-level twin `cd "$REPO_ROOT" && rm -f x`
# denies too.
assert_allow "#15463: brace body defined and called from inside the repo still allows" \
    "cd $REPO_ROOT && finish() { rm -f x; } && finish" "$REPO_ROOT"
assert_allow "#15463: function keyword brace body inside the repo still allows" \
    "cd $REPO_ROOT && function finish { rm -f x; } && finish" "$REPO_ROOT"
assert_allow "#15463: a brace body on an ephemeral target still allows" \
    'cd /usr && finish() { rm -f /tmp/x/foo; } && finish' "$REPO_ROOT"
# ---- #16365: two wrong verdicts of the fn_tok replay model, measured on main
# ---- @ 52299fb59 (dry run: each command piped to the hook as
# ---- tool_input.command JSON). A body rm is recorded per function NAME and
# ---- replayed at every later call of that name with the directory state of
# ---- the CALL. (1) A definition nested inside a body cd: `f` runs `cd /usr`
# ---- before it defines `g`, in the shell of the caller, so a later `g`
# ---- removes /usr/x — but `g` was recorded like any other function, and the
# ---- `;` before its call drops the link (#15169), so `x` replayed bare
# ---- against the session cwd (allow). The directory the ENCLOSING BODY put
# ---- in effect is now recorded on the nested name (define_fn) and stands in
# ---- for a call that has no linked directory of its own (replay_fn). (2) A
# ---- redefinition appended to the record instead of replacing it, so the
# ---- first body replayed at a call of the second (deny /usr/local-note).
# Row 1 (false allow): nested definition after a body cd.
assert_deny_reason_matches "#16365: nested definition after a body cd resolves its relative operand in the body directory" \
    'cd /usr && f() { cd /usr && g() { rm -f x; }; }; f; g' '/usr/x$' "$REPO_ROOT"
assert_deny_reason_matches "#16365: same with no top-level cd before the enclosing definition" \
    'f() { cd /usr && g() { rm -f x; }; }; f; g' '/usr/x$' "$REPO_ROOT"
assert_deny_reason_matches "#16365: same for the function keyword form of the nested definition" \
    'f() { cd /usr && function g { rm -f x; }; }; f; g' '/usr/x$' "$REPO_ROOT"
assert_deny_reason_matches "#16365: same for the function keyword form of the enclosing definition" \
    'function f { cd /usr && g() { rm -f x; }; }; f; g' '/usr/x$' "$REPO_ROOT"
assert_deny_reason_matches "#16365: the innermost body cd decides for a doubly nested definition" \
    'f() { cd /usr && g() { cd /opt && h() { rm -f x; }; }; }; f; g; h' '/opt/x$' "$REPO_ROOT"
# A body cd inside the repo is no deny.
assert_allow "#16365: a nested definition after an in-repo body cd still allows" \
    'f() { cd sub && g() { rm -f x; }; }; f; g' "$REPO_ROOT"
# Relative body changes start where the enclosing function is invoked.
assert_allow "#16365: a nested definition uses the installer call directory for a relative cd" \
    "cd /usr && f() { cd bin && g() { rm -f fixture-note; }; }; cd \"$REPO_ROOT/.loom\" && f; g" "$REPO_ROOT"
assert_allow "#16365: a wrapper resolves a relative cd when it calls a later-defined helper" \
    'cd /usr && f() { cd . && g; }; g() { rm -f fixture-note; }; cd /tmp && f' "$REPO_ROOT"
assert_allow "#16365: relative directory changes compose through a wrapper and nested definition" \
    "cd /usr && f() { { cd .loom; } && install_helper; }; install_helper() { cd bin && g() { rm -f fixture-note; }; }; cd \"$REPO_ROOT\" && f; g" "$REPO_ROOT"
assert_allow "#16365: calling the installer in a subshell preserves the parent helper directory" \
    "f() { cd bin && g() { rm -f fixture-note; }; }; cd \"$REPO_ROOT/.loom\" && f; (cd /usr && f); g" "$REPO_ROOT"
assert_deny_reason_matches "#16365: a nested helper reports the protected caller directory" \
    'cd /usr && f() { cd . && g() { rm -f fixture-note; }; }; cd /opt && f; g' '/opt/fixture-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16365: a wrapper reports the protected caller directory" \
    'cd /usr && f() { cd . && g; }; g() { rm -f fixture-note; }; cd /opt && f' '/opt/fixture-note$' "$REPO_ROOT"
# The call directory still decides when the call HAS one: the filer's
# false-deny guard. Recording the body directory must not turn the nested
# body into a static verdict (the rejected "inherit into nested frames").
assert_allow "#16365: nested definition called after cd /tmp resolves in /tmp (ephemeral)" \
    'f() { g() { rm -f x; }; }; f; cd /tmp && g' "$REPO_ROOT"
assert_allow "#16365: a linked cd at the call site decides over the enclosing body cd" \
    'f() { cd /usr && g() { rm -f x; }; }; f; cd /tmp && g' "$REPO_ROOT"
for group in '{ cd /tmp; }' '{ { cd /tmp; }; }' '{ cd /tmp; } && pwd >/dev/null'; do
    assert_allow "#16365: a linked group at the helper call site uses its final directory ($group)" \
        "f() { cd /usr && g() { rm -f fixture-note; }; }; f && $group && g" "$REPO_ROOT"
done
assert_allow "#16365: a skipped group keeps a linked call-site directory" \
    'f() { cd /usr && g() { rm -f fixture-note; }; }; f && { cd /tmp; } && true || { :; cd /usr; } && g' "$REPO_ROOT"
assert_deny_reason_matches "#16365: a linked group at the helper call site names the protected directory" \
    'f() { cd /tmp && g() { rm -f fixture-note; }; }; f && { cd /usr; } && g' '/usr/fixture-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16365: a linked out-of-repo cd at the call site names that directory, not the body one" \
    'f() { cd /usr && g() { rm -f x; }; }; f; cd /opt && g' '/opt/x$' "$REPO_ROOT"
# Only a cd in the enclosing BODY counts. A top-level cd before the enclosing
# definition is the call site business and keeps the #15169 `;`-call verdict
# (the nested twin of the rows below); a cd inside a `( … )` of the body
# that has closed again never moved the shell the nested function is
# defined in.
assert_allow "#16365: a top-level cd before the enclosing definition is not a body cd (; call keeps #15169)" \
    'cd /usr && outer() { finish() { rm -f local-note; }; }; finish' "$REPO_ROOT"
assert_allow "#16365: a cd inside a closed subshell of the enclosing body does not reach the nested definition" \
    'f() { (cd /usr) && g() { rm -f x; }; }; f; g' "$REPO_ROOT"
assert_allow "#16365: same with a top-level cd the subshell cd must not be mistaken for a body cd" \
    "cd /usr && f() { (cd /usr) && g() { rm -f x; }; }; cd $REPO_ROOT && f; g" "$REPO_ROOT"
# Plain groups share their enclosing frame; a subshell has its own directory.
assert_deny_reason_matches "#16365+#16191: a plain group inside the body preserves the nested definition directory" \
    'f() { cd /usr && { g() { rm -f x; }; }; }; f; g' '/usr/x$' "$REPO_ROOT"
assert_allow "#16365+#16191: a top-level plain group does not supply a function-body directory" \
    "cd /usr && { g() { rm -f x; }; }; cd \"$REPO_ROOT\"; g" "$REPO_ROOT"
assert_allow "#16365+#16191: a subshell-bodied function does not move the caller directory" \
    'g() { :; }; f() ( cd /usr && g() { rm -f x; }; ); f; g' "$REPO_ROOT"
assert_allow "#16365+#16191: a cd confined to a nested subshell does not move the enclosing body" \
    'g() { :; }; f() { (cd /usr && g() { rm -f x; }; :); }; f; g' "$REPO_ROOT"
# The calling shell keeps its binding until a replacement runs in it (judge
# finding on 61b7551ba): a header inside a body that is only defined, or
# inside a subshell, must not replace the caller operands.
assert_allow "#16365: a nested redefinition in a never-called body keeps the caller binding" \
    'g() { :; }; configure() { cd /usr && g() { rm -f fixture-note; }; }; g' "$REPO_ROOT"
assert_deny_reason_matches "#16365: the same redefinition takes effect once the body has been called" \
    'g() { :; }; configure() { cd /usr && g() { rm -f fixture-note; }; }; configure; g' '/usr/fixture-note$' "$REPO_ROOT"
assert_allow "#16365: a call of the old binding before the body runs stays harmless" \
    'g() { :; }; configure() { cd /usr && g() { rm -f fixture-note; }; }; g; cd /usr && g' "$REPO_ROOT"
assert_deny_reason_matches "#16365: a subshell redefinition leaves the parent binding in force" \
    'g() { rm -f a; }; (g() { :; }); cd /usr && g' '/usr/a$' "$REPO_ROOT"
assert_allow "#16365: a subshell redefinition does not reach the parent" \
    'g() { :; }; (g() { rm -f a; }); cd /usr && g' "$REPO_ROOT"
assert_deny_reason_matches "#16365: a call inside the subshell sees its own redefinition" \
    '( g() { rm -f a; }; cd /usr && g )' '/usr/a$' "$REPO_ROOT"
assert_allow "#16365: a builtin stays active until its enclosing definition runs" \
    'configure() { cd /usr && true() { rm -f fixture-note; }; }; true' "$REPO_ROOT"
assert_allow "#16365: a linked call directory still invokes the original builtin" \
    'configure() { cd /usr && true() { rm -f fixture-note; }; }; cd /opt && true' "$REPO_ROOT"
assert_deny_reason_matches "#16365: calling the installer replaces the builtin" \
    'configure() { cd /usr && true() { rm -f fixture-note; }; }; configure; true' '/usr/fixture-note$' "$REPO_ROOT"
assert_allow "#16365: calling an installer inside a subshell preserves the parent binding" \
    'g() { :; }; configure() { cd /usr && g() { rm -f fixture-note; }; }; ( configure; : ); g' "$REPO_ROOT"
# Pipelines isolate each stage. Backgrounding isolates the whole AND-OR list.
for job in 'configure | cat' ': | configure' 'configure |& cat' 'configure & wait' \
    'configure && : & wait' '{ configure; :; } | cat' $': |\nconfigure' $'configure &&\n: & wait'; do
    assert_allow "#16365: the parent keeps its binding after $job" \
        "g() { :; }; configure() { cd /usr && g() { rm -f fixture-note; }; }; $job; g" "$REPO_ROOT"
done
assert_deny_reason_matches "#16365: a later call in the same background job sees the installed binding" \
    'g() { :; }; configure() { cd /usr && g() { rm -f fixture-note; }; }; configure && g & wait' '/usr/fixture-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16365: calls in a grouped pipeline stage share bindings inside that stage" \
    'g() { :; }; configure() { cd /usr && g() { rm -f fixture-note; }; }; { configure; g; } | cat' '/usr/fixture-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16365: a redirected foreground installer still updates the parent" \
    'g() { :; }; configure() { cd /usr && g() { rm -f fixture-note; }; }; configure 2>&1; g' '/usr/fixture-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16365: an installer in the final stage can update the parent with lastpipe" \
    'shopt -s lastpipe; g() { :; }; configure() { cd /usr && g() { rm -f fixture-note; }; }; : | configure; g' '/usr/fixture-note$' "$REPO_ROOT"
# The final stage installs a binding only when the parent has enabled lastpipe.
pipeline_setup='g() { :; }; configure() { cd /usr && g() { rm -f fixture-note; }; };'
# A wrapper looks up each callee when it runs. The replacement may install a
# new function, change pipeline options, or do neither.
for job in 'run() { configure; }; configure() { :; }; run; g' \
    'configure() { configure; }; run() { configure; }; configure() { :; }; run; g' \
    'run() { configure; }; forward() { run; }; configure() { :; }; forward; g' \
    'enable() { shopt -s lastpipe; }; run() { enable; }; enable() { :; }; run; : | configure; g'; do
    assert_allow "#16365: the wrapper calls the current harmless definition in $job" \
        "$pipeline_setup $job" "$REPO_ROOT"
done
lastpipe_fixture="$pipeline_setup : | configure; g"
for pre in 'shopt -u lastpipe;' 'printf %s lastpipe >/dev/null;' \
    'echo shopt -s lastpipe >/dev/null;' 'printf "%s\n" shopt -s lastpipe >/dev/null;' \
    'printf "%s\n" '"'"'example; shopt -s lastpipe ; end'"'"' >/dev/null;' \
    'shopt -s lastpipe; shopt -u lastpipe;' \
    'unused() { shopt -s lastpipe; };' '(shopt -s lastpipe; :);' \
    'shopt -s lastpipe & wait;' '{ shopt -s lastpipe; } | cat;' \
    'enable() { shopt -s lastpipe; }; enable & wait;' \
    'enable() { shopt -s lastpipe; }; run() { sudo enable; }; run;' \
    ': | shopt -s lastpipe;' 'shopt -s lastpipe; : | shopt -u lastpipe;' \
    'settings() { : | shopt -u lastpipe; }; shopt -s lastpipe; settings;' \
    'shopt -s lastpipe; settings() { : | shopt -s lastpipe; }; shopt -u lastpipe; settings;'; do
    assert_allow "#16365: '$pre' does not make the final stage update the parent" \
        "$pre $lastpipe_fixture" "$REPO_ROOT"
done
for pre in 'enable() { shopt -s lastpipe; }; enable;' \
    '{ shopt -s lastpipe; };' 'shopt -s lastpipe; (shopt -u lastpipe; :);' \
    'shopt -s lastpipe; enable() { shopt -s lastpipe; }; shopt -u lastpipe; enable;'; do
    assert_deny_reason_matches "#16365: '$pre' leaves lastpipe enabled in the parent" \
        "$pre $lastpipe_fixture" '/usr/fixture-note$' "$REPO_ROOT"
done
# A pipeline in a function uses the shell options at the call.
for job in 'shopt -s lastpipe; run() { : | configure; }; shopt -u lastpipe; run' \
    'set -m; shopt -s lastpipe; : | configure' \
    'shopt -s lastpipe; run() { : | configure; }; set -o monitor; run' \
    'enable_jobs() { set -m; }; shopt -s lastpipe; enable_jobs; : | configure'; do
    assert_allow "#16365: the caller keeps its original binding after '$job'" \
        "$pipeline_setup $job; g" "$REPO_ROOT"
done
# Reverse the fixture so an executed installation leaves a harmless function.
clear_binding='g() { rm -f fixture-note; }; configure() { g() { :; }; };'
# A late-bound call can also make a new binding or option take effect.
for job in 'run() { install; }; install() { configure; }; run' \
    'enable() { :; }; run() { enable; }; enable() { shopt -s lastpipe; }; run; : | configure' \
    'run() { install; install() { configure; }; install; }; install() { :; }; run'; do
    assert_allow "#16365: the wrapper installs the current harmless replacement in $job" \
        "$clear_binding $job; cd /usr && g" "$REPO_ROOT"
done
for job in 'run() { : | configure; }; shopt -s lastpipe; run' \
    'shopt -s lastpipe; set -m; run() { : | configure; }; set +m; run' \
    'shopt -s lastpipe; set -o monitor; set +o monitor; : | configure' \
    'true && { configure; }' 'false && { :; } || configure'; do
    assert_allow "#16365: the foreground call installs its harmless replacement after '$job'" \
        "$clear_binding $job; cd /usr && g" "$REPO_ROOT"
done
# The option state is the one in effect when the pipeline runs, and separate
# flags still enable it.
assert_allow "#16365: lastpipe enabled AFTER the pipeline does not affect it" \
    "g() { :; }; configure() { cd /usr && g() { rm -f fixture-note; }; }; : | configure; g; shopt -s lastpipe" "$REPO_ROOT"
assert_deny_reason_matches "#16365: separate shopt flags enable lastpipe" \
    'shopt -s -q lastpipe; g() { :; }; configure() { cd /usr && g() { rm -f fixture-note; }; }; : | configure; g' '/usr/fixture-note$' "$REPO_ROOT"
# A call that a short-circuit operator provably skips installs nothing.
for job in 'false && configure' 'true || configure' ': || configure' 'false && : && configure' \
    'false && { configure; }' 'true || { configure; }' \
    'false && { :; { configure; }; }' 'true || { :; configure; } || configure'; do
    assert_allow "#16365: the parent keeps its binding after skipped '$job'" \
        "g() { :; }; configure() { cd /usr && g() { rm -f fixture-note; }; }; $job; g" "$REPO_ROOT"
done
assert_deny_reason_matches "#16365: a call that short-circuit may run still installs" \
    'g() { :; }; configure() { cd /usr && g() { rm -f fixture-note; }; }; true && configure; g' '/usr/fixture-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16365: a background installer cannot retire the original parent binding" \
    'g() { rm -f fixture-note; }; configure() { g() { :; }; }; configure & wait; cd /usr && g' '/usr/fixture-note$' "$REPO_ROOT"
assert_allow "#16365: restoring an installer restores its own pending definitions" \
    'g() { :; }; configure() { g() { :; }; }; ( configure() { cd /usr && g() { rm -f fixture-note; }; }; : ); configure; g' "$REPO_ROOT"
assert_allow "#16365: a later cd in the installer body decides the call directory" \
    'f() { cd /usr && g() { rm -f judge-fixture; } && cd /tmp; } && f && g' "$REPO_ROOT"
assert_allow "#16365: the final function call moves the installer into the cleanup directory" \
    'move() { cd /tmp; }; f() { cd /usr && g() { rm -f fixture-note; } && move; }; f && g' "$REPO_ROOT"
assert_allow "#16365: a relative cd propagates through two late-bound calls" \
    'f() { cd /usr && g() { rm -f fixture-note; } && forward; }; forward() { move; }; move() { cd ../tmp; }; f; g' "$REPO_ROOT"
assert_deny_reason_matches "#16365: a final brace-bodied call leaves a protected directory active" \
    'move() { cd /usr; }; f() { cd /tmp && g() { rm -f fixture-note; } && move; }; f && g' '/usr/fixture-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16365: a final subshell-bodied call preserves the installer directory" \
    'move() ( cd /tmp ); f() { cd /usr && g() { rm -f fixture-note; } && move; }; f && g' '/usr/fixture-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16365: an optional final move leaves the directory unresolved" \
    'move() { cd /tmp; }; f() { cd /usr && g() { rm -f fixture-note; } && { test -e flag || move; }; }; f && g' 'could not resolve' "$REPO_ROOT"
assert_allow "#16365: a cd in a plain group at the end of the installer body decides the call directory" \
    'f() { cd /usr && g() { rm -f judge-fixture; } && { cd /tmp; }; } && f && g' "$REPO_ROOT"
assert_allow "#16365: nested group closes preserve the final directory" \
    'f() { cd /usr && g() { rm -f judge-fixture; } && { { cd /tmp; }; }; } && f && g' "$REPO_ROOT"
assert_allow "#16365: a following successful pwd preserves the final group directory" \
    'f() { cd /usr && g() { rm -f judge-fixture; } && { cd /tmp; } && pwd >/dev/null; } && f && g' "$REPO_ROOT"
assert_deny_reason_matches "#16365: nested groups and a following pwd keep the protected directory" \
    'f() { cd /tmp && g() { rm -f judge-fixture; } && { { cd /usr; }; } && pwd >/dev/null; } && f && g' '/usr/judge-fixture$' "$REPO_ROOT"
assert_deny_reason_matches "#16365: a later unresolved cd supersedes the successful group cd" \
    'f() { cd /usr && g() { rm -f judge-fixture; } && { cd /tmp; } && cd "$next"; } && f && g' 'could not resolve' "$REPO_ROOT"
assert_deny_reason_matches "#16365: pushd after a group invalidates its directory" \
    'f() { cd /usr && g() { rm -f judge-fixture; } && { cd /tmp; } && pushd /opt; } && f && g' 'could not resolve' "$REPO_ROOT"
assert_deny_reason_matches "#16365: a group cd that is not last leaves the later directory judged" \
    'f() { cd /tmp && g() { rm -f a; } && { cd /usr; }; } && f && g' '/usr/a$' "$REPO_ROOT"
assert_deny_reason_matches "#16365: the directory the installer leaves active is the one judged" \
    'f() { cd /tmp && g() { rm -f a; } && cd /usr; } && f && g' '/usr/a$' "$REPO_ROOT"
# Row 2 (false deny): a second `name() { … }` header resets the record.
assert_allow "#16365: a redefined function does not replay the operands of its first body" \
    'f() { rm -f local-note; }; f() { echo x; }; cd /usr && f' "$REPO_ROOT"
assert_allow "#16365: function keyword redefinition resets the record" \
    'f() { rm -f local-note; }; function f { echo x; }; cd /usr && f' "$REPO_ROOT"
assert_allow "#16365: subshell-bodied redefinition resets the record" \
    'f() { rm -f local-note; }; f() ( echo x ); cd /usr && f' "$REPO_ROOT"
assert_allow "#16365: double redefinition replays only the last body" \
    'f() { rm -f a; }; f() { rm -f b; }; f() { echo x; }; cd /usr && f' "$REPO_ROOT"
# The reset must not drop the operands of the FIRST definition at a call
# that stands between the two definitions: it was replayed where it stood.
assert_deny_reason_matches "#16365: a call between the two definitions keeps the verdict of the first body" \
    'f() { rm -f a; }; cd /usr && f; f() { echo x; }' '/usr/a$' "$REPO_ROOT"
assert_deny_reason_matches "#16365: the second definition operands replay at a later call" \
    'f() { echo x; }; f() { rm -f a; }; cd /usr && f' '/usr/a$' "$REPO_ROOT"
assert_deny_reason_matches "#16365: double redefinition with a final rm body denies on that body alone" \
    'f() { rm -f a; }; f() { rm -f b; }; f() { rm -f c; }; cd /usr && f' '/usr/c$' "$REPO_ROOT"
# A redefinition drops the recorded body directory with the operands.
assert_allow "#16365: a nested function redefined at top level loses the body directory" \
    'f() { cd /usr && g() { rm -f x; }; }; g() { rm -f y; }; g' "$REPO_ROOT"
assert_allow "#16365: a nested function redefined inside the same body loses the first operands" \
    'f() { g() { rm -f a; }; g() { echo x; }; }; f; g' "$REPO_ROOT"
# Widened header spellings (#15246) meet the redefinition reset (#16365).
assert_allow "#16365+#15246: a redefined bang-named function does not replay its first body" \
    'probe!() { rm -f local-note; }; probe!() { echo x; }; cd /usr && probe!' "$REPO_ROOT"
assert_allow "#16365+#15246: a redefined spaced-paren function does not replay its first body" \
    'f ( ) { rm -f local-note; }; f ( ) { echo x; }; cd /usr && f' "$REPO_ROOT"
assert_deny_reason_matches "#16365+#15246: the redefined bang-named function replays its last body" \
    'probe!() { echo x; }; probe!() { rm -f a; }; cd /usr && probe!' '/usr/a$' "$REPO_ROOT"
# The `;`-call rows keep their verdicts: the `;` AFTER the definition is a real
# uncontinued separator and still drops the cd link (#15169).
assert_allow "#15463: semicolon call after a brace body still allows" \
    'cd /usr && finish() { rm -f local-note; }; finish' "$REPO_ROOT"
assert_allow "#15463: semicolon call after a function keyword brace body still allows" \
    'cd /usr && function finish { rm -f local-note; }; finish' "$REPO_ROOT"
assert_allow "#15463: semicolon call after a brace body with a redirection still allows" \
    'cd /usr && finish() { rm -f local-note; } 2>/dev/null; finish' "$REPO_ROOT"
# ---- #16191: the remaining shapes of the #15463 family, measured on main @
# ---- 00988ec2f and on the #15463 fix (dry run: each command piped to the
# ---- hook as tool_input.command JSON). (1) A body with more than one
# ---- statement: qsplit() makes `f() { echo hi; rm -f local-note; }` separate
# ---- segments and `fname` was reset per segment, so every statement after
# ---- the first was scanned as top-level text — neither attributed to the
# ---- function nor recorded in fn_tok for the call site — and a call after a
# ---- cd replayed nothing (allow) while `cd /usr && rm -f local-note` denied.
# ---- A frame per opener (push_fn/pop_fn) now carries `fname` across the
# ---- body's segments, for the brace and the subshell spelling alike. (3) A
# ---- `}` closing a plain `{ …; }` group is a restore point too unless a cd
# ---- ran inside it: `{ echo hi; }` cannot have moved the shell, so the `;`
# ---- before its `}` must not drop the link before a following `&&` (a group
# ---- that does cd keeps the #15169 rule). (Judge note on PR #16196) A
# ---- redirection may touch the brace: bash requires the space only when an
# ---- fd number or `{varname}` precedes the operator (`}2>/dev/null` and
# ---- `}{logfd}>x` are syntax errors), so only the bare-operator spellings
# ---- (`}>/dev/null`, `}>>log`, `} &>file`) gain the restore. Table rows 3-4
# ---- of the issue (`&>` after the body) went to #16203 for the qsplit()
# ---- half; the brace-body spelling is a restore-point question, covered
# ---- here. Item (2) of the issue is #16203's; see its block below.
# Rows 1-2: a multi-statement body, brace and subshell spelling.
assert_deny_reason_matches "#16191: multi-statement brace body called under /usr resolves its relative operand there" \
    'cd /usr && finish() { echo hi; rm -f local-note; } && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: multi-statement subshell body called under /usr resolves its relative operand there" \
    'cd /usr && finish() ( echo hi; rm -f local-note ) && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: same for the function keyword form" \
    'cd /usr && function finish { echo hi; rm -f local-note; } && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: same for the function keyword + parens form" \
    'cd /usr && function finish() { echo hi; rm -f local-note; } && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: same for the function keyword + parens subshell body" \
    'cd /usr && function finish() ( echo hi; rm -f local-note ) && finish' '/usr/local-note$' "$REPO_ROOT"
# Every operand of every statement is recorded and replayed at the call.
assert_deny_reason_matches "#16191: a second rm statement in the body is replayed too" \
    'cd /usr && finish() { echo hi; rm -f first-note; rm -f local-note; } && finish' '/usr/first-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: an rm after sudo in a later statement is replayed" \
    'cd /usr && finish() { echo hi; sudo rm -f local-note; } && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: a redirected rm in a later statement is replayed without its redirection" \
    'cd /usr && finish() { echo hi; rm -f local-note 2>/dev/null; } && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: a quoted-space operand in a later statement stays one word" \
    'cd /usr && finish() { echo hi; rm -f "local note"; } && finish' '/usr/local note$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: a ./-prefixed operand in a later statement is replayed" \
    'cd /usr && finish() { echo hi; rm -rf ./local-note; } && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: an rm in a nested subshell of the body runs in the call directory too" \
    'cd /usr && finish() { (echo hi; rm -f local-note); } && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: nested definition in a multi-statement body keeps the call directory" \
    'cd /usr && outer() { echo a; finish() { echo hi; rm -f local-note; }; } && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: a redirection on the multi-statement subshell body keeps the restore" \
    'cd /usr && finish() ( echo hi; rm -f local-note ) >/dev/null && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: a redirection touching the multi-statement subshell body keeps the restore" \
    'cd /usr && finish() ( echo hi; rm -f local-note )>/dev/null && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: a combined redirection on the multi-statement subshell body keeps the restore" \
    'cd /usr && finish() ( echo hi; rm -f local-note ) &>/dev/null && finish' '/usr/local-note$' "$REPO_ROOT"
assert_allow "#16191: an ephemeral operand in a multi-statement subshell body still allows" \
    'cd /usr && finish() ( echo hi; rm -f /tmp/x/foo ) &>/dev/null && finish' "$REPO_ROOT"
# A body defined without a cd is recorded all the same: the directory that
# matters is the one at the CALL (the #15221 rule, now for every statement).
assert_deny_reason_matches "#16191: multi-statement body defined without a cd, called under /usr" \
    'finish() { echo hi; rm -f local-note; }; cd /usr && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: a call through another function replays in the calling directory" \
    'cd /usr && finish() { echo hi; rm -f local-note; } && run() { finish; } && run' '/usr/local-note$' "$REPO_ROOT"
assert_allow "#16191: multi-statement body called from inside the repo still allows" \
    "finish() { echo hi; rm -f local-note; }; cd $REPO_ROOT && finish" "$REPO_ROOT"
assert_allow "#16191: multi-statement body defined under /usr but called after cd /tmp resolves in /tmp" \
    'cd /usr && finish() { echo hi; rm -f local-note; } && cd /tmp && finish' "$REPO_ROOT"
assert_allow "#16191: an ephemeral operand in a later statement still allows" \
    'cd /usr && finish() { echo hi; rm -f /tmp/x/foo; } && finish' "$REPO_ROOT"
# The `;`-call rows keep their verdicts (#15169): the `;` AFTER the
# definition still drops the cd link before the call.
assert_allow "#16191: semicolon call after a multi-statement brace body still allows" \
    'cd /usr && finish() { echo hi; rm -f local-note; }; finish' "$REPO_ROOT"
assert_allow "#16191: semicolon call after a multi-statement subshell body still allows" \
    'cd /usr && finish() ( echo hi; rm -f local-note ); finish' "$REPO_ROOT"
# A cd INSIDE the body decides where an rm after it lands, and the call site
# knows nothing about that: such an rm keeps its definition-time judgment
# alone (where the cd points, as for top-level text) and is never replayed.
# These are the verdicts main gave the same statements as top-level text.
assert_deny_reason_matches "#16191: a non-subshell body cd still moves a later rm (true positive)" \
    'cd /usr && finish() { cd /opt/vendor && echo hi && rm -f important; } && finish' '/opt/vendor/important$' "$REPO_ROOT"
assert_allow "#16191: a body cd to an ephemeral directory keeps the later rm allowed" \
    'cd /usr && finish() { cd /tmp && echo hi && rm -f local-note; } && finish' "$REPO_ROOT"
assert_allow "#16191: the same from a call inside the repo: the body cd, not the call, decides" \
    'finish() { cd /tmp && echo hi && rm -f local-note; }; finish' "$REPO_ROOT"
assert_deny_reason_matches "#16191: a subshell body cd still moves a later rm" \
    'cd /usr && finish() ( echo hi; cd /opt/vendor && rm -f important ) && finish' '/opt/vendor/important$' "$REPO_ROOT"
assert_allow "#16191: a cd inside a nested subshell that encloses the rm decides it (no replay at the call)" \
    'cd /usr && finish() { (cd /tmp && rm -f local-note); } && finish' "$REPO_ROOT"
assert_deny_reason_matches "#16191: a nested subshell cd that does NOT enclose the rm leaves it a call-directory one" \
    'cd /usr && finish() { (cd /tmp); rm -f local-note; } && finish' '/usr/local-note$' "$REPO_ROOT"
# Row 5: a plain `{ …; }` group. Its `}` is a restore point like a
# definition's: the group ran no cd, so the directory is exactly what its `{`
# saw, and the `&&` after it carries the earlier cd to the next command.
assert_deny_reason_matches "#16191: brace group before a brace-bodied definition keeps the call directory" \
    'cd /usr && { echo hi; } && finish() { rm -f local-note; } && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: a plain group before a top-level rm keeps the cd link" \
    'cd /opt/vendor && { echo hi; } && rm -rf important' '/opt/vendor/important$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: nested plain groups keep the cd link" \
    'cd /opt/vendor && { { echo hi; }; } && rm -rf important' '/opt/vendor/important$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: an operator between non-cd statements inside the group does not break the link" \
    'cd /opt/vendor && { echo hi | cat; } && rm -rf important' '/opt/vendor/important$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: a cd inside a nested subshell of the group does not leak, the link holds" \
    'cd /opt/vendor && { (cd /tmp); echo hi; } && rm -rf important' '/opt/vendor/important$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: a redirected group close is a restore point" \
    'cd /opt/vendor && { echo hi; } >/dev/null && rm -rf important' '/opt/vendor/important$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: a combined-redirect group close is a restore point" \
    'cd /opt/vendor && { echo hi; } &>/dev/null && rm -rf important' '/opt/vendor/important$' "$REPO_ROOT"
# A group that DID cd keeps the #15169 rule: its `}` is a `;` that breaks the
# link, exactly as before (the rm falls back to the session-cwd verdict), and
# the `;` / `||` / `&` / `|` after a group still drop the link as before.
assert_allow "#16191: a cd inside the group keeps the #15169 rule (link dropped at its close)" \
    'cd /opt/vendor && { cd /usr; } && rm -rf important' "$REPO_ROOT"
assert_allow "#16191: a cd inside a nested group keeps the #15169 rule" \
    'cd /opt/vendor && { { cd /usr; }; } && rm -rf important' "$REPO_ROOT"
assert_allow "#16191: semicolon after a group still drops the cd link" \
    'cd /opt/vendor && { echo hi; }; rm -rf important' "$REPO_ROOT"
assert_allow "#16191: background & after a group still drops the cd link" \
    'cd /opt/vendor && { echo hi; } & rm -rf important' "$REPO_ROOT"
assert_allow "#16191: || after a group still drops the cd link" \
    'cd /opt/vendor && { echo hi; } || rm -rf important' "$REPO_ROOT"
assert_allow "#16191: pipe after a group still drops the cd link" \
    'cd /opt/vendor && { echo hi; } | rm -rf important' "$REPO_ROOT"
# A group INSIDE a body: its `}` closes the group, not the enclosing
# definition. Before, that `}` popped the definition frame (#15463 accepted
# any `}` while a definition was open), so the statements after an inner
# group were judged against the header directory instead of the one the body
# had cd'd to — a false DENY when that cd went to an ephemeral directory and
# a false ALLOW when it went outside the repo. Measured on main @ 52299fb59:
# the first row denied (as /usr/local-note) and the second allowed; both now
# name the directory the rm really lands in.
assert_allow "#16191: an inner group does not reset a body cd to an ephemeral directory (was a false deny)" \
    'cd /usr && finish() { cd /tmp && { echo hi; } && rm -f local-note; } && finish' "$REPO_ROOT"
assert_deny_reason_matches "#16191: an inner group does not hide a body cd out of the repo (was a false allow)" \
    'finish() { cd /opt/vendor && { echo hi; } && rm -f important; }; finish' '/opt/vendor/important$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: after an inner group the body cd directory is the one named" \
    'cd /usr && finish() { cd /opt/vendor && { echo hi; } && rm -f important; } && finish' '/opt/vendor/important$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: a statement after an inner group in a body without a cd is replayed" \
    'cd /usr && finish() { { echo hi; }; rm -f local-note; } && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: an rm inside an inner group of a body is replayed" \
    'cd /usr && finish() { { echo hi; rm -f local-note; }; } && finish' '/usr/local-note$' "$REPO_ROOT"
# The redirection may touch the closing brace (Judge note on PR #16196). The
# spaced fd-number / {varname} forms are the #15463 rows above and unchanged.
assert_deny_reason_matches "#16191: redirection touching the brace body is a restore point" \
    'cd /usr && finish() { rm -f local-note; }>/dev/null && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: appending redirection touching the brace body is a restore point" \
    'cd /usr && finish() { rm -f local-note; }>>/dev/null && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: combined redirection touching the brace body is a restore point" \
    'cd /usr && finish() { rm -f local-note; }&>/dev/null && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: input redirection touching the brace body is a restore point" \
    'cd /usr && finish() { rm -f local-note; }</dev/null && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: combined redirection after the brace body is a restore point" \
    'cd /usr && finish() { rm -f local-note; } &>/dev/null && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: appending combined redirection after the brace body is a restore point" \
    'cd /usr && finish() { rm -f local-note; } &>>/dev/null && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16191: function keyword form with the redirection touching the brace" \
    'cd /usr && function finish { rm -f local-note; }>/dev/null && finish' '/usr/local-note$' "$REPO_ROOT"
assert_allow "#16191: an ephemeral operand before a touching redirection still allows" \
    'cd /usr && finish() { rm -f /tmp/x/foo; }>/dev/null && finish' "$REPO_ROOT"
assert_allow "#16191: semicolon call after a touching redirection still allows (#15169)" \
    'cd /usr && finish() { rm -f local-note; }>/dev/null; finish' "$REPO_ROOT"
# Documented allows that stay as they are: a `then`/`do` opener is still not
# stripped (#9323 family), so an rm written directly after one inside a body
# is invisible to the scan exactly as at top level.
assert_allow "#16191 (documented allow, #9323 family): a then-opener rm inside a multi-statement body" \
    'cd /usr && finish() { if true; then rm -f local-note; fi; } && finish' "$REPO_ROOT"
assert_allow "#16191 (documented allow, #9323 family): a do-opener rm inside a multi-statement body" \
    'cd /usr && finish() { for d in a; do rm -f local-note; done; } && finish' "$REPO_ROOT"
# Out of scope, pinned (issue acceptance criterion 5): a body that spans
# LINES. fdepth resets per line (#15463), so the statements of a multi-line
# body are attributed to no function — the rm is judged as top-level text on
# its own line, with the link broken by the newline (#15169), and nothing is
# recorded for the call. Covering it means carrying the frames across
# scan_rm_line() calls, which also makes a `}` on a later line a restore
# point across the newline; deliberately left for its own measurement.
assert_allow "#16191 (out-of-scope pin): multi-line brace body still allows today" \
    $'cd /usr && finish() {\n  rm -f local-note\n} && finish' "$REPO_ROOT"
assert_allow "#16191 (out-of-scope pin): multi-line subshell body still allows today" \
    $'cd /usr && finish() (\n  rm -f local-note\n) && finish' "$REPO_ROOT"
assert_deny_reason_matches "#15221: redirection after a quoted-space operand does not hide the real target" \
    'cd /usr && rm -f "local note" 2>/dev/null' '/usr/local note$' "$REPO_ROOT"
assert_deny_reason_matches "#15221: continued AND-list keeps the outer directory for the next rm" \
    'cd /usr && finish() ( rm -f /tmp/x/foo ) \
        && rm -f local-note' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#15221: a literal backslash at line end keeps the next rm separate" \
    'printf %s \\
rm -f /opt/loom-fixture' '/opt/loom-fixture$' "$REPO_ROOT"
for fd_redirect in '{logfd}>/dev/null' '{logfd}>>/dev/null' '{logfd}</dev/null'; do
    assert_allow "rmScope default (#15221): group redirection $fd_redirect follows the rm operands" \
        "cd /usr && finish() ( rm -f /tmp/x/foo ) $fd_redirect; finish" "$REPO_ROOT"
done
assert_allow "rmScope default (#15221): quoted \$(...) filename plus redirected subshell close" \
    "cd /usr && finish() ( rm -f '/tmp/loom-judge-15224-\$(template)' ) 2>/dev/null; finish" "$REPO_ROOT"
assert_allow "rmScope default (#15221): quoted \${VAR:-x} filename plus redirected subshell close" \
    'cd /usr && finish() ( rm -f "/tmp/loom-judge-15224-${USER:-unknown}" ) 2>/dev/null; finish' "$REPO_ROOT"
assert_deny_reason_matches "rmScope default (#15221): quoted closing paren belongs to the filename" \
    'finish() ( rm -f "/opt/loom-fixture)"); finish' '/opt/loom-fixture\)$' "$REPO_ROOT"
assert_deny_reason_matches "rmScope default (#15221): escaped closing paren belongs to the filename" \
    'finish() ( rm -f /opt/loom-fixture\)); finish' '/opt/loom-fixture\)$' "$REPO_ROOT"
assert_deny_reason_matches "rmScope default (#15221): an operand following a quoted paren is still checked" \
    "finish() ( rm -f '/tmp/loom-fixture)' /opt/loom-second ); finish" '/opt/loom-second$' "$REPO_ROOT"
assert_allow "rmScope default (#15221): rm as a bare WORD after a non-opener command word allows" \
    'probe() { echo rm -f "$NOPE/x"; }; probe' "$REPO_ROOT"
assert_allow "rmScope default (#15221): (( arithmetic )) is not a subshell opener" \
    'x=1; (( x++ )); rm -f /tmp/x/foo' "$REPO_ROOT"
# The opt-out stays byte-for-byte permissive for the newly visible shapes.
assert_allow_env "rmScope off (#15221): function-body unresolved rm allowed (unresolved-var check does not apply)" \
    "LOOM_RM_SCOPE=off" 'probe() { rm -f "$NOPE/.probe-receipt"; }; probe' "$REPO_ROOT"
# Out-of-scope openers keep their current verdicts (documented, not asserted
# as correct): `then`/`do` still allow today — pinned here so a future fix
# for #9323 flips these rows deliberately.
assert_allow "rmScope default (#15221, out-of-scope pin): then-opener rm still allows today (#9323 family)" \
    'if true; then rm -f "$NOPE/.p"; fi' "$REPO_ROOT"
assert_allow "rmScope default (#15221, out-of-scope pin): do-opener rm still allows today (#9323 family)" \
    'for d in a b; do rm -rf "$d"; done' "$REPO_ROOT"

# ---- #16203: `&>` / `&>>` are REDIRECTIONS (combined stdout+stderr), not
# ---- separators. qsplit() split on the `&` of `&>` and recorded a `&` op, so
# ---- the operator test in scan_rm_line() dropped the cd link exactly as for a
# ---- genuine background `&`: a relative rm after `&>/dev/null &&` was judged
# ---- against the session cwd, while the same command with a plain `>` redirect
# ---- denied. Both spellings (`&>`, `&>>`) are pinned for the subshell-bodied
# ---- definition (the `&&` twin of the #15221 deny row above) and the
# ---- plain-command shape. The brace-bodied `{ rm -f x; }` spelling is a
# ---- restore-point question (the `;` before `}` drops the link on its own),
# ---- pinned in the #16191 block above.
assert_deny_reason_matches "#16203: function definition redirected with &> keeps the cd link to the call site" \
    'cd /usr && finish() ( rm -f local-note ) &>/dev/null && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16203: function definition redirected with &>> keeps the cd link to the call site" \
    'cd /usr && finish() ( rm -f local-note ) &>>/dev/null && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16203: plain command redirected with &> keeps the cd link to the next rm" \
    'cd /usr && echo hi &>/dev/null && rm -f local-note' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16203: plain command redirected with &>> keeps the cd link to the next rm" \
    'cd /usr && echo hi &>>/dev/null && rm -f local-note' '/usr/local-note$' "$REPO_ROOT"
# Controls that already deny and must keep denying: `&&>` is an AND-list
# followed by a redirect-only command (the cd stays in the foreground shell),
# and an rm written BEFORE its own `&>` redirect already resolves in the
# cd'd directory.
assert_deny_reason_matches "#16203 (control): &&> is an AND-list then a redirect-only command, not a combined redirect" \
    'cd /usr && echo hi &&>/dev/null && rm -f local-note' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#16203 (control): rm written before its own &> redirect already denies" \
    'cd /usr && rm -f local-note &>/dev/null && echo done' '/usr/local-note$' "$REPO_ROOT"
# A genuine background `&` still splits: the cd'd list runs in a child shell,
# so the following rm resolves in the session cwd and allows. Only an `&`
# IMMEDIATELY followed by `>` is a redirection; a space (`& >`) or an fd-dup
# (`2>&1`, whose `&` is followed by `1`) leaves the real background `&` live.
assert_allow "#16203: bare background & still drops the cd link" \
    'cd /usr && echo hi & rm -f local-note' "$REPO_ROOT"
assert_allow '#16203: spaced `& >` is a background & then a redirect-only command, not &>' \
    'cd /usr && echo hi & >/dev/null && rm -f local-note' "$REPO_ROOT"
assert_allow "#16203: \`2>&1 &\` — the fd-dup & is not followed by >, the real background & still splits" \
    'cd /usr && echo hi 2>&1 & rm -f local-note' "$REPO_ROOT"
# The redirect now reaches rm_command_text() attached to the subshell close, so
# that "redirection after )" test must know it: otherwise `)` leaks in as a
# phantom operand, resolves under the cd'd directory and falsely denies an
# ephemeral target (its `>` twin is the #15221 "redirection on the subshell
# body" allow row above).
assert_allow "#16203: &> after a subshell close is a redirection, not a phantom ) operand" \
    'cd /usr && finish() ( rm -f /tmp/x/foo ) &>/dev/null && finish' "$REPO_ROOT"
assert_allow "#16203: &>> after a subshell close is a redirection, not a phantom ) operand" \
    'cd /usr && finish() ( rm -f /tmp/x/foo ) &>>/dev/null && finish' "$REPO_ROOT"
assert_allow "#16203: &> directly attached to a subshell close is a redirection, not a phantom ) operand" \
    'finish() (rm -f /tmp/x/foo)&>/dev/null; finish' "$REPO_ROOT"
assert_deny_reason_matches "#16203 (control): an out-of-repo operand before an attached close and &> is still checked" \
    'finish() (rm -f /opt/loom-fixture)&>/dev/null; finish' '/opt/loom-fixture$' "$REPO_ROOT"

# ---- #15246: the function-definition header must also be recognised when
# ---- the parens are spaced (`name ( ) {`, the spelling POSIX's own grammar
# ---- uses) and when the name holds a char outside the old allowlist (`!`,
# ---- `[`, `#`, `*`, `^`). The `\(\)` literal plus the name allowlist left
# ---- these eight spellings invisible to the scan: an rm that is the only
# ---- statement of such a body allowed where the identical top-level rm
# ---- denied. The header patterns now take any separator-free name and `( )`
# ---- with whitespace, so each row denies like its top-level twin. All eight
# ---- are valid bash 5.2 and delete when run. (`probe=x()` / `probe<>()` are
# ---- not valid bash and are deliberately not asserted.)
assert_deny_reason_matches "rmScope default (#15246): spaced parens, name ( ) { rm … } denies unresolved-var" \
    'probe ( ) { rm -f "$NOPE/.p"; }; probe' 'is an unexpanded shell variable from the path root down' "$REPO_ROOT"
assert_deny_reason_matches "rmScope default (#15246): wide-spaced parens, name (  ) { rm … } denies unresolved-var" \
    'probe (  ) { rm -f "$NOPE/.p"; }; probe' 'is an unexpanded shell variable from the path root down' "$REPO_ROOT"
assert_deny_reason_matches "rmScope default (#15246): function keyword + spaced parens denies unresolved-var" \
    'function probe( ) { rm -f "$NOPE/.p"; }; probe' 'is an unexpanded shell variable from the path root down' "$REPO_ROOT"
assert_deny_reason_matches "rmScope default (#15246): bang in bash function name probe!() denies unresolved-var" \
    'probe!() { rm -f "$NOPE/.p"; }; probe!' 'is an unexpanded shell variable from the path root down' "$REPO_ROOT"
assert_deny_reason_matches "rmScope default (#15246): bracket in bash function name probe[1]() denies unresolved-var" \
    'probe[1]() { rm -f "$NOPE/.p"; }; probe[1]' 'is an unexpanded shell variable from the path root down' "$REPO_ROOT"
assert_deny_reason_matches "rmScope default (#15246): glob char in bash function name pro*be() denies unresolved-var" \
    'pro*be() { rm -f "$NOPE/.p"; }; pro*be' 'is an unexpanded shell variable from the path root down' "$REPO_ROOT"
assert_deny_reason_matches "rmScope default (#15246): caret in bash function name pro^be() denies unresolved-var" \
    'pro^be() { rm -f "$NOPE/.p"; }; pro^be' 'is an unexpanded shell variable from the path root down' "$REPO_ROOT"
assert_deny_reason_matches "rmScope default (#15246): hash inside bash function name probe#x() denies unresolved-var" \
    'probe#x() { rm -f "$NOPE/.p"; }; probe#x' 'is an unexpanded shell variable from the path root down' "$REPO_ROOT"
# The stripped name selects the function binding for the call-site replay
# (#15221): a relative operand in these definitions resolves at the directory
# of the CALL only when the header strip extracted the name itself.
assert_deny_reason_matches "#15246: spaced-paren function called under /usr resolves its relative operand there" \
    'cd /usr && finish ( ) ( rm -f local-note ) && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#15246: function keyword + spaced parens, called under /usr resolves there" \
    'cd /usr && function finish( ) ( rm -f local-note ) && finish' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#15246: bracketed bash name called under /usr resolves its relative operand there" \
    'cd /usr && probe[1]() ( rm -f local-note ) && probe[1]' '/usr/local-note$' "$REPO_ROOT"
# Intersection with the #15463 cd-link shape (brace body => push_fn, not a
# subshell): the widened header spellings must keep the link across `}`.
assert_deny_reason_matches "#15246+#15463: spaced-paren brace body keeps the cd link" \
    'cd /usr && probe ( ) { rm -f local-note; } && probe' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#15246+#15463: function keyword + spaced parens brace body keeps the cd link" \
    'cd /usr && function probe( ) { rm -f local-note; } && probe' '/usr/local-note$' "$REPO_ROOT"
assert_deny_reason_matches "#15246+#15463: metacharacter name brace body keeps the cd link" \
    'cd /usr && probe[1]() { rm -f local-note; } && probe[1]' '/usr/local-note$' "$REPO_ROOT"
# Controls: the widened patterns still strip only OPENERS — a literal in-scope
# target in the body allows, the same-command mktemp fast path (#6520) still
# resolves, a word that merely contains rm stays invisible, and `((` is never
# a header or a subshell opener.
assert_allow "rmScope default (#15246): function-body rm on literal ephemeral path allows" \
    'probe() { rm -f /tmp/x/foo; }; probe' "$REPO_ROOT"
assert_allow "rmScope default (#15246): echo rm inside a function body stays invisible" \
    'probe() { echo rm -f "$NOPE/x"; }; probe' "$REPO_ROOT"
assert_allow "rmScope default (#15246): (( arithmetic )) is not a header or a subshell opener" \
    'x=1; (( x++ )); rm -f /tmp/x/foo' "$REPO_ROOT"
assert_allow "rmScope default (#15246): spaced-paren function-body rm on literal ephemeral path allows" \
    'probe ( ) { rm -f /tmp/x/foo; }; probe' "$REPO_ROOT"
assert_allow "rmScope default (#15246): non-allowlisted name function-body rm on literal ephemeral path allows" \
    'probe[1]() { rm -f /tmp/x/foo; }; probe[1]' "$REPO_ROOT"
assert_allow "rmScope default (#15246): function keyword + spaced parens body rm on literal ephemeral path allows" \
    'function probe( ) { rm -f /tmp/x/foo; }; probe' "$REPO_ROOT"
assert_allow_env "rmScope repo (#15246): spaced-paren function-body rm on same-command mktemp -d var still allows (#6520)" \
    "LOOM_RM_SCOPE=repo" 'D=$(mktemp -d); finish ( ) { rm -rf "$D"; }; finish' "$REPO_ROOT"
# The opt-out stays byte-for-byte permissive for the newly visible shapes.
assert_allow_env "rmScope off (#15246): spaced-paren function-body unresolved rm allowed (unresolved-var check does not apply)" \
    "LOOM_RM_SCOPE=off" 'probe ( ) { rm -f "$NOPE/.p"; }; probe' "$REPO_ROOT"

# ---- Same-command mktemp resolution (#6520) — a NARROW escape hatch inside
# ---- the unresolved-var branch above: when the rm target variable is
# ---- assigned earlier in the SAME command via the plain, default-rooted
# ---- `$(mktemp -d)`/`$(mktemp)` form, its value is provably /tmp-or-$TMPDIR
# ---- rooted, so it resolves and allows instead of failing closed.
assert_allow_env "rmScope repo (#6520): tmpdir=\$(mktemp -d) same-command rm -rf \"\$tmpdir\" allows" \
    "LOOM_RM_SCOPE=repo" 'tmpdir=$(mktemp -d) && cd "$tmpdir" && git init -q . ; rm -rf "$tmpdir"' "$REPO_ROOT"
assert_allow_env "rmScope repo (#6520): f=\$(mktemp) same-command rm -f \"\$f\" allows" \
    "LOOM_RM_SCOPE=repo" 'f=$(mktemp) && rm -f "$f"' "$REPO_ROOT"
# Control: the variable is instead assigned from a non-mktemp command
# substitution — still unresolved, must still deny.
assert_deny_env "rmScope repo (#6520): x=\$(cat foo) same-command rm -rf \"\$x\" still denies (non-mktemp)" \
    "LOOM_RM_SCOPE=repo" 'x=$(cat foo.txt) && rm -rf "$x"' "$REPO_ROOT"

# ---- #9322: `$(cat <literal-path>)` is DENIED BY DESIGN, not merely
# ---- not-yet-implemented. The control directly above happens to use a
# ---- RELATIVE operand, so on its own it could be read as "a literal absolute
# ---- path would have resolved". These three close that reading for each
# ---- spelling of the shape. Resolving any of them requires the guard to
# ---- EXECUTE `cat` at hook-evaluation time, which no other fast path in this
# ---- family does; see the "WHERE THE rm-scope FAST-PATH FAMILY STOPS" block
# ---- comment in defaults/hooks/guard-destructive-generic.sh for the four
# ---- reasons and the bar for reopening. If that decision is ever reversed,
# ---- these are NARROWED (given contents that fail closed), never deleted.
assert_deny_env "rmScope repo (#9322): V=\$(cat /abs/path) same-command rm -rf \"\$V\" denies by design" \
    "LOOM_RM_SCOPE=repo" 'CARGO_TARGET_DIR=$(cat /tmp/cargo_target_dir_9322.txt); rm -rf "$CARGO_TARGET_DIR"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9322): inline rm -rf \"\$(cat /abs/path)\" denies by design" \
    "LOOM_RM_SCOPE=repo" 'rm -rf "$(cat /tmp/loom-fixture-path-9322)"' "$REPO_ROOT"
# The reason the resolution cannot be made safe, as an executable case: the
# same command WRITES the file first, so a hook-time `cat` would read the
# pre-write contents while the shell deletes what the write puts there. No
# race is involved — it is reachable from the command's own text.
assert_deny_env "rmScope repo (#9322): same-command write then \$(cat) denies by design (hook-time read != runtime value)" \
    "LOOM_RM_SCOPE=repo" 'printf / > /tmp/loom-9322-p && rm -rf "$(cat /tmp/loom-9322-p)"' "$REPO_ROOT"

# Control: the mktemp-assigned variable is REASSIGNED by a second, non-mktemp
# assignment in the same command — ambiguity must fail closed, not resolve
# through the first (safe) assignment.
assert_deny_env "rmScope repo (#6520): tmpdir reassigned after mktemp still denies (ambiguous)" \
    "LOOM_RM_SCOPE=repo" 'tmpdir=$(mktemp -d) && tmpdir=/opt/vendor/important && rm -rf "$tmpdir"' "$REPO_ROOT"
# Edge case: a custom template/prefix flag on mktemp could point output
# outside the default temp root — excluded from the fast path (fail closed),
# per #6520's own scope note.
assert_deny_env "rmScope repo (#6520): mktemp -d with a custom template excluded from fast path, still denies" \
    "LOOM_RM_SCOPE=repo" 'tmpdir=$(mktemp -d /opt/other/XXXXXX) && rm -rf "$tmpdir"' "$REPO_ROOT"
# The ONE chained exception to the ambiguity rule asserted just above — a
# second assignment of the exact `NAME=$(cd "$NAME" && pwd -P)` /
# `NAME=$(realpath "$NAME")` canonicalization form (#7986) — is covered in its
# own suite alongside the identical write-confinement half:
# tests/hooks/test-guard-destructive-mktemp-canon.sh.

# ---- #8221: the ambiguity-counting awk scan only recognized a bare `NAME=`
# ---- assignment segment, so a SECOND rebinding of the same name via any
# ---- other shell mechanism (a declaration keyword, or one of the three
# ---- `=`-free rebindings) was invisible to the counter and the fast path
# ---- incorrectly fired anyway. Every row is the exact reproduction from the
# ---- issue; each must now deny.
assert_deny_env "rmScope repo (#8221): tmp=\$(mktemp -d); export tmp=/ still denies (export rebind)" \
    "LOOM_RM_SCOPE=repo" 'tmp=$(mktemp -d); export tmp=/; rm -rf "$tmp"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#8221): tmp=\$(mktemp -d); export tmp=<outside path> still denies (export rebind)" \
    "LOOM_RM_SCOPE=repo" 'tmp=$(mktemp -d); export tmp=/Users/someone/important; rm -rf "$tmp"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#8221): tmp=\$(mktemp -d); declare tmp=/ still denies (declare rebind)" \
    "LOOM_RM_SCOPE=repo" 'tmp=$(mktemp -d); declare tmp=/; rm -rf "$tmp"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#8221): tmp=\$(mktemp -d); printf -v tmp \"%s\" / still denies (printf -v rebind)" \
    "LOOM_RM_SCOPE=repo" 'tmp=$(mktemp -d); printf -v tmp "%s" /; rm -rf "$tmp"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#8221): tmp=\$(mktemp -d); read tmp < /etc/passwd still denies (read rebind)" \
    "LOOM_RM_SCOPE=repo" 'tmp=$(mktemp -d); read tmp < /etc/passwd; rm -rf "$tmp"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#8221): tmp=\$(mktemp -d); for tmp in / still denies (for-in rebind)" \
    "LOOM_RM_SCOPE=repo" 'tmp=$(mktemp -d); for tmp in /; do :; done; rm -rf "$tmp"' "$REPO_ROOT"
# Controls (regression check) — confirm the ambiguity rule was already
# working for these shapes and must keep working after the fix above.
assert_deny_env "rmScope repo (#8221 control): export tmp=/ with no mktemp assignment still denies" \
    "LOOM_RM_SCOPE=repo" 'export tmp=/; rm -rf "$tmp"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#8221 control): bare tmp=/ with no mktemp assignment still denies" \
    "LOOM_RM_SCOPE=repo" 'tmp=/; rm -rf "$tmp"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#8221 control): a real second bare NAME= reassignment still denies" \
    "LOOM_RM_SCOPE=repo" 'tmp=$(mktemp -d); tmp=/; rm -rf "$tmp"' "$REPO_ROOT"
# Non-regression: the plain single-assignment fast path itself must still allow.
assert_allow_env "rmScope repo (#8221 regression): plain single-assignment mktemp fast path still allows" \
    "LOOM_RM_SCOPE=repo" 'tmp=$(mktemp -d); rm -rf "$tmp"' "$REPO_ROOT"

# ---- Same-command LITERAL-path resolution (#6676) — a SIBLING fast path to
# ---- the mktemp one above: a same-command `NAME=<literal absolute path>`
# ---- assignment resolves the rm target instead of denying unconditionally —
# ---- unlike the mktemp form, the resolved literal is still judged by the
# ---- normal repo/worktree/tmp scope check (so it can allow OR deny).
# ---- Exact repro from the issue report.
assert_allow_env "rmScope repo (#6676): FARM=/tmp/nofile-bin-6662; rm -rf \"\$FARM\" allows (literal repro)" \
    "LOOM_RM_SCOPE=repo" 'FARM=/tmp/nofile-bin-6662; rm -rf "$FARM"; mkdir -p "$FARM"' "$REPO_ROOT"
assert_allow_env "rmScope repo (#6676): FARM=/tmp/x; rm -rf \"\$FARM\" allows" \
    "LOOM_RM_SCOPE=repo" 'FARM=/tmp/x; rm -rf "$FARM"' "$REPO_ROOT"
# Double- and single-quoted literal RHS forms must resolve identically
# (record_assign()'s own DQ/SQ-aware one-layer quote stripping, reused here).
assert_allow_env "rmScope repo (#6676): FARM=\"/tmp/x\" (double-quoted RHS) allows" \
    "LOOM_RM_SCOPE=repo" 'FARM="/tmp/x"; rm -rf "$FARM"' "$REPO_ROOT"
assert_allow_env "rmScope repo (#6676): FARM='/tmp/x' (single-quoted RHS) allows" \
    "LOOM_RM_SCOPE=repo" "FARM='/tmp/x'; rm -rf \"\$FARM\"" "$REPO_ROOT"
# A literal absolute path inside the repo itself must also resolve and allow.
assert_allow_env "rmScope repo (#6676): literal RHS resolving inside the repo allows" \
    "LOOM_RM_SCOPE=repo" "FARM=\"$REPO_ROOT/scratch-dir\"; rm -rf \"\$FARM\"" "$REPO_ROOT"
# A literal RHS that resolves OUTSIDE /tmp/the repo must still fail closed via
# the NORMAL scope check (this fix must not blanket-allow arbitrary
# same-command literal assignments) — acceptance criterion #3.
assert_deny_env "rmScope repo (#6676): FARM=/etc/foo; rm -rf \"\$FARM\" still denies (outside scope)" \
    "LOOM_RM_SCOPE=repo" 'FARM=/etc/foo; rm -rf "$FARM"' "$REPO_ROOT"
# A conflicting same-command re-assignment to the same variable name must
# still fail closed (AMBIG), mirroring the mktemp fast path's existing rule —
# acceptance criterion #4.
assert_deny_env "rmScope repo (#6676): FARM reassigned to a second literal still denies (ambiguous)" \
    "LOOM_RM_SCOPE=repo" 'FARM=/tmp/a; FARM=/tmp/b; rm -rf "$FARM"' "$REPO_ROOT"
# A literal-looking RHS assignment followed by a DIFFERENT-shaped reassignment
# (mirrors the existing #6520 mktemp-then-reassign control) — ambiguity must
# still fail closed, not resolve through the first (safe-looking) assignment.
assert_deny_env "rmScope repo (#6676): FARM=/tmp/a then FARM=\$(cat foo) still denies (ambiguous, mixed shapes)" \
    "LOOM_RM_SCOPE=repo" 'FARM=/tmp/a; FARM=$(cat foo.txt); rm -rf "$FARM"' "$REPO_ROOT"
# A RHS that still carries an unresolved expansion (not a pure literal) must
# NOT be trusted by the literal fast path — fails closed, same as before.
assert_deny_env "rmScope repo (#6676): FARM=\"\$OTHER/sub\" (RHS itself unresolved) still denies" \
    "LOOM_RM_SCOPE=repo" 'FARM="$OTHER/sub"; rm -rf "$FARM"' "$REPO_ROOT"
# The existing $(mktemp -d)/$(mktemp) same-command fast path (#6520) must
# continue to work UNCHANGED — this is an additive extension, not a
# replacement. (Regression guard; duplicates the #6520 assertions above with
# an explicit #6676 label so a future refactor that narrows the mktemp path
# is caught here too.)
assert_allow_env "rmScope repo (#6676 regression): mktemp fast path (#6520) still allows unchanged" \
    "LOOM_RM_SCOPE=repo" 'tmpdir=$(mktemp -d) && rm -rf "$tmpdir"' "$REPO_ROOT"

# ---- Same-command literal resolution through a LITERAL SUFFIX (#6805) —
# ---- #6676 above only accepted a BARE `$NAME` rm target, so the two most
# ---- frequent real shapes in .loom/logs/guard-decisions.log —
# ---- `rm -f "$WORKTREE_ABS"/.merge_file_*` and `rm -rf "$WT/.snapshots"` —
# ---- still fell through to the catastrophic-tier `rm-scope-unresolved-var`
# ---- deny even though the variable was assigned a literal, in-scope path in
# ---- the very same command. The resolver now carries the literal suffix
# ---- through (mirroring resolve_var()'s `rest` handling in the sibling
# ---- write-confinement guard, #4881/#6152) and the RESOLVED path is judged
# ---- by the normal scope check — so this is a false-positive refinement,
# ---- not a relaxation.
WT_LITERAL_6805="$REPO_ROOT/.loom/worktrees/pr-6742"
# Exact repro #1 from the issue report (quote closes before the suffix).
assert_allow_env "rmScope repo (#6805): WORKTREE_ABS=<literal>; rm -f \"\$WORKTREE_ABS\"/.merge_file_* allows" \
    "LOOM_RM_SCOPE=repo" \
    "WORKTREE_ABS=\"$WT_LITERAL_6805\"
rm -f \"\$WORKTREE_ABS\"/.merge_file_*
git -C \"\$WORKTREE_ABS\" rebase --skip 2>&1" "$REPO_ROOT"
# Exact repro #2 from the issue report (unquoted RHS, suffix inside the quotes).
assert_allow_env "rmScope repo (#6805): WT=<literal>; rm -rf \"\$WT/.snapshots\" allows" \
    "LOOM_RM_SCOPE=repo" \
    "WT=$REPO_ROOT/.loom/worktrees/issue-6334; rm -rf \"\$WT/.snapshots\"" "$REPO_ROOT"
# Same shape, /tmp-rooted literal (ephemeral allowlist).
assert_allow_env "rmScope repo (#6805): WT=/tmp/x; rm -rf \"\$WT/sub\" allows" \
    "LOOM_RM_SCOPE=repo" 'WT=/tmp/x; rm -rf "$WT/sub"' "$REPO_ROOT"
# Braced reference with a suffix must resolve identically to the bare form.
assert_allow_env "rmScope repo (#6805): \${WT}/sub braced reference with suffix allows" \
    "LOOM_RM_SCOPE=repo" 'WT=/tmp/x; rm -rf "${WT}/sub"' "$REPO_ROOT"
# Unquoted target with a suffix normalizes to the same shape (quoting must not
# change the verdict in either direction).
assert_allow_env "rmScope repo (#6805): unquoted \$WT/sub target allows" \
    "LOOM_RM_SCOPE=repo" 'WT=/tmp/x; rm -rf $WT/sub' "$REPO_ROOT"
# NOT A RELAXATION — the resolved path is still scope-checked: an out-of-repo
# literal with the identical suffix shape must STILL deny.
assert_deny_env "rmScope repo (#6805): WT=/etc/foo; rm -rf \"\$WT/.snapshots\" still denies (outside scope)" \
    "LOOM_RM_SCOPE=repo" 'WT=/etc/foo; rm -rf "$WT/.snapshots"' "$REPO_ROOT"
# ... and the catastrophic top-level deny still fires on the RESOLVED path, so
# a suffix cannot be used to launder a system-directory target.
assert_deny_env "rmScope repo (#6805): WT=/; rm -rf \"\$WT/usr\" still denies (resolves to a top-level dir)" \
    "LOOM_RM_SCOPE=repo" 'WT=/; rm -rf "$WT/usr"' "$REPO_ROOT"
# A `..` inside the suffix is collapsed by normalize_abs_path() BEFORE the
# scope check, so it cannot climb out of the resolved literal unnoticed.
# NB: the climb count must not assume a checkout depth (#8013). Hard-coding
# six `../` only escapes when the suite runs from a depth-3 checkout: from a
# linked worktree (.loom/worktrees/issue-N adds three components) the same six
# climbs can resolve INSIDE the repo — and for /private-tmp-rooted checkouts
# onto the ephemeral temp allowlist — yielding an allow where deny is asserted.
# Build the climb instead: three `../` return from $WT to $REPO_ROOT, then one
# per component of $REPO_ROOT itself, so the resolved target is always
# /etc/foo — genuinely outside the repo at ANY checkout depth.
_rm_scope_up=""
for (( _rm_scope_i = 0; _rm_scope_i < 3; _rm_scope_i++ )); do _rm_scope_up+="../"; done
_rm_scope_rest="${REPO_ROOT#/}"
while [[ $_rm_scope_rest == */* ]]; do
    _rm_scope_up+="../"
    _rm_scope_rest="${_rm_scope_rest#*/}"
done
_rm_scope_up+="../"    # the final component (no trailing slash to strip)
unset _rm_scope_rest _rm_scope_i
assert_deny_env "rmScope repo (#6805): suffix with ../ escaping the repo still denies" \
    "LOOM_RM_SCOPE=repo" "WT=$REPO_ROOT/.loom/worktrees/issue-1; rm -rf \"\$WT/${_rm_scope_up}etc/foo\"" "$REPO_ROOT"
unset _rm_scope_up
# A suffix that itself carries a SECOND unresolved expansion is not a literal —
# fail closed.
assert_deny_env "rmScope repo (#6805): suffix containing another unresolved var still denies" \
    "LOOM_RM_SCOPE=repo" 'WT=/tmp/x; rm -rf "$WT/$SUB"' "$REPO_ROOT"
# A suffix that does not begin at a path boundary names a SIBLING of the
# resolved path — excluded from the fast path rather than guessed.
assert_deny_env "rmScope repo (#6805): non-path-boundary suffix (\"\$WT\".bak) still denies" \
    "LOOM_RM_SCOPE=repo" 'WT=/tmp/x; rm -rf "$WT".bak' "$REPO_ROOT"
# The ambiguity rule inherited from #6520/#6676 still applies with a suffix.
assert_deny_env "rmScope repo (#6805): conflicting reassignment with a suffix still denies (ambiguous)" \
    "LOOM_RM_SCOPE=repo" 'WT=/tmp/a; WT=/tmp/b; rm -rf "$WT/sub"' "$REPO_ROOT"
# An UNASSIGNED variable with a literal suffix is still completely unresolvable
# — the pre-#6805 fail-closed deny is untouched.
assert_deny_env "rmScope repo (#6805): unassigned \$WT with a suffix still denies (no same-command assignment)" \
    "LOOM_RM_SCOPE=repo" 'rm -rf "$WT/.snapshots"' "$REPO_ROOT"
# A SINGLE-quoted `$` is literal data (a file genuinely named `$WT`), not an
# expansion — mark_expandable_dollars() must not route it into the resolver,
# so it keeps behaving exactly like the existing `rm -rf './$p'` case above
# (an ordinary in-repo relative path) even though a same-command assignment to
# that very name exists.
assert_allow_env "rmScope repo (#6805): single-quoted literal '\$WT/sub' is not resolved as a variable" \
    "LOOM_RM_SCOPE=repo" "WT=/etc/foo; rm -rf './\$WT/sub'" "$REPO_ROOT"

# ---- #9331: THE FULL BASH REBINDING SET POISONS THE LITERAL FAST PATH -------
# ---- #6676/#6805's resolver counted only a segment that LITERALLY BEGINS
# ---- `NAME=`, so every other way bash rebinds NAME was invisible to it: the
# ---- guard substituted the LEXICALLY proved value into the scope check while
# ---- the shell expanded something else at the `rm` word. Measured on `main`,
# ---- `d=/tmp/a; d+=/../../etc; rm -rf "$d"` ALLOWED an `rm -rf /etc` — a live
# ---- bypass of the UNGATED catastrophic top-level floor, which is why this
# ---- set is a floor requirement and not a refinement. All three fast paths
# ---- now share _mktemp_is_other_rebind() (#8221), so a form closed in one is
# ---- closed in all of them; see _MKTEMP_REBIND_AWK's header comment in
# ---- defaults/hooks/guard-destructive-generic.sh for each form, and for why
# ---- `unset NAME` is the ONE deliberate omission (asserted as such below).
#
# GROUP A — the literal fast path (#6676/#6805). Every row ALLOWED on `main`.
assert_deny_env "rmScope repo (#9331): d=/tmp/a; d+=/../../etc denies (append rebind reaches /etc)" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; d+=/../../etc; rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): d=/tmp/a; d[0]=/etc denies (\$d IS \${d[0]})" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; d[0]=/etc; rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): d=/tmp/a; d[1]=/etc denies (any indexed rebind poisons)" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; d[1]=/etc; rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): d=/tmp/a; mapfile -t d denies (array rebind)" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; mapfile -t d < /etc/loom-9331-targets; rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): d=/tmp/a; readarray -t d denies (mapfile's other name)" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; readarray -t d < /etc/loom-9331-targets; rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): d=/tmp/a; IFS= read -r d denies (var-assignment prefix before read)" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; IFS= read -r d < /etc/loom-9331-targets; rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): d=/tmp/a; IFS=: read -ra d denies (prefix + array read)" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; IFS=: read -ra d <<< /etc; rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): d=/tmp/a; read d denies (bare read rebind)" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; read d < /etc/loom-9331-targets; rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): d=/tmp/a; command read d denies (builtin reached through a wrapper)" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; command read d < /etc/loom-9331-targets; rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): d=/tmp/a; printf -v d denies (printf -v rebind)" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; printf -v d /etc; rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): d=/tmp/a; printf -vd denies (attached -v argument)" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; printf -vd /etc; rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): d=/tmp/a; export d=/etc denies (declaration-keyword rebind)" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; export d=/etc; rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): d=/tmp/a; declare d=/etc denies (declaration-keyword rebind)" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; declare d=/etc; rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): d=/tmp/a; export d+=/../../etc denies (keyword + append)" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; export d+=/../../etc; rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): d=/tmp/a; eval d=/etc denies (unprovable by construction)" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; eval d=/etc; rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): d=/tmp/a; eval \"d=/etc\" denies (quoted eval payload)" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; eval "d=/etc"; rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): d=/tmp/a; source <file> denies (sourced file can rebind anything)" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; source /etc/loom-9331-rebind.sh; rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): d=/tmp/a; . <file> denies (source's other spelling)" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; . /etc/loom-9331-rebind.sh; rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): d=/tmp/a; select d in /etc denies (select header binds NAME)" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; select d in /etc; do break; done; rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): d=/tmp/a; getopts x d denies (getopts binds NAME)" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; getopts abc d; rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): d=/tmp/a; for d in /etc denies (for header binds NAME)" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; for d in /etc; do :; done; rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): d=/tmp/a; d= denies (EMPTY-RHS rebind, missed by a length test)" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; d=; rm -rf "$d"' "$REPO_ROOT"
#
# GROUP B — the same forms on the mktemp fast paths (#6520/#8221), which #8221
# closed for `read`/`printf -v`/`for`/declaration keywords but not for these.
assert_deny_env "rmScope repo (#9331): tmp=\$(mktemp -d); tmp+=/../../etc denies (append rebind)" \
    "LOOM_RM_SCOPE=repo" 'tmp=$(mktemp -d); tmp+=/../../etc; rm -rf "$tmp"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): tmp=\$(mktemp -d); tmp[0]=/etc denies (indexed rebind)" \
    "LOOM_RM_SCOPE=repo" 'tmp=$(mktemp -d); tmp[0]=/etc; rm -rf "$tmp"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): tmp=\$(mktemp -d); mapfile -t tmp denies" \
    "LOOM_RM_SCOPE=repo" 'tmp=$(mktemp -d); mapfile -t tmp < /etc/loom-9331-targets; rm -rf "$tmp"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): tmp=\$(mktemp -d); readarray -t tmp denies" \
    "LOOM_RM_SCOPE=repo" 'tmp=$(mktemp -d); readarray -t tmp < /etc/loom-9331-targets; rm -rf "$tmp"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): tmp=\$(mktemp -d); IFS= read -r tmp denies (prefix before read)" \
    "LOOM_RM_SCOPE=repo" 'tmp=$(mktemp -d); IFS= read -r tmp < /etc/loom-9331-targets; rm -rf "$tmp"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): tmp=\$(mktemp -d); eval tmp=/etc denies" \
    "LOOM_RM_SCOPE=repo" 'tmp=$(mktemp -d); eval tmp=/etc; rm -rf "$tmp"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): tmp=\$(mktemp -d); source <file> denies" \
    "LOOM_RM_SCOPE=repo" 'tmp=$(mktemp -d); source /etc/loom-9331-rebind.sh; rm -rf "$tmp"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): tmp=\$(mktemp -d); select tmp in /etc denies" \
    "LOOM_RM_SCOPE=repo" 'tmp=$(mktemp -d); select tmp in /etc; do break; done; rm -rf "$tmp"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): tmp=\$(mktemp -d); getopts x tmp denies" \
    "LOOM_RM_SCOPE=repo" 'tmp=$(mktemp -d); getopts abc tmp; rm -rf "$tmp"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): tmp=\$(mktemp -d); tmp= denies (EMPTY-RHS rebind)" \
    "LOOM_RM_SCOPE=repo" 'tmp=$(mktemp -d); tmp=; rm -rf "$tmp"' "$REPO_ROOT"
#
# GROUP C — `unset NAME` POISONS TOO, and these rows exist because the opposite
# looked obviously right. `unset` is the one form that reads as harmless: on a
# BARE `$NAME` target it expands to empty and `rm -rf ""` deletes nothing. But
# this family also resolves the `$NAME<suffix>` shape (#6805), and there an
# empty expansion IS the attack — `d=/tmp/a; unset d; rm -rf "$d/etc"` runs
# `rm -rf /etc`, byte-for-byte the runtime effect of the `d=` empty rebind that
# nobody disputes must poison. An exemption was drafted for this pass and that
# command still ALLOWED; these rows are what caught it. Do not re-exempt
# `unset` without adding an ORDERING model first — and if one lands, only the
# TRAILING-unset cleanup row at the bottom of this group may be reclaimed.
assert_deny_env "rmScope repo (#9331): d=/tmp/a; unset d; rm -rf \"\$d/etc\" denies (empty expansion REACHES /etc)" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; unset d; rm -rf "$d/etc"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): the same bypass with the suffix OUTSIDE the quotes denies" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; unset d; rm -rf "$d"/etc' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): d=/tmp/a; unset -v d denies (unset's flagged spelling)" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; unset -v d; rm -rf "$d/etc"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): d=/tmp/a; unset d[0] denies (subscript glued to the name)" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; unset d[0]; rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): the empty-\$d sibling denies too (one rule, both shapes)" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; unset d; rm -rf "$d"' "$REPO_ROOT"
# The cost of the rule above, asserted so it is a KNOWN price and not a
# surprise: a trailing `unset` in the same command text now denies as well,
# because this scan has no ordering model to tell it from a leading one.
# Splitting the cleanup across two commands restores the allow.
assert_deny_env "rmScope repo (#9331 cost): mktemp, rm, then unset tmp in ONE command now denies (order-blind)" \
    "LOOM_RM_SCOPE=repo" 'tmp=$(mktemp -d); rm -rf "$tmp"; unset tmp' "$REPO_ROOT"
#
# A name glued to a REDIRECTION hid the rebinding the same way a subscript did:
# whitespace splitting alone leaves the token as `d</tmp/list`, not `d`.
assert_deny_env "rmScope repo (#9331): read with a GLUED redirection denies (token was d</tmp/list)" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; read d</etc/loom-9331-targets; rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): IFS= read -r with a glued redirection denies (prefix + glue)" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; IFS= read -r d</etc/loom-9331-targets; rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9331): read with a glued here-string denies" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; read -r d<<</etc; rm -rf "$d"' "$REPO_ROOT"
#
# GROUP D — NON-REGRESSION. This pass must not widen beyond a rebinding of the
# TARGET name, and must not turn any currently-resolving shape into a deny.
# A rebinding form aimed at a DIFFERENT variable leaves the target resolvable…
assert_allow_env "rmScope repo (#9331 control): a += append on an UNRELATED name still allows" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; other+=/etc; rm -rf "$d"' "$REPO_ROOT"
assert_allow_env "rmScope repo (#9331 control): mapfile into an UNRELATED name still allows" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; mapfile -t lines < /etc/loom-9331-targets; rm -rf "$d"' "$REPO_ROOT"
assert_allow_env "rmScope repo (#9331 control): read into an UNRELATED name still allows" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; IFS= read -r other < /etc/loom-9331-targets; rm -rf "$d"' "$REPO_ROOT"
assert_allow_env "rmScope repo (#9331 control): printf -v on an UNRELATED name still allows" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; printf -v other /etc; rm -rf "$d"' "$REPO_ROOT"
assert_allow_env "rmScope repo (#9331 control): for over an UNRELATED name still allows" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; for f in /etc; do :; done; rm -rf "$d"' "$REPO_ROOT"
assert_allow_env "rmScope repo (#9331 control): unset of an UNRELATED name still allows" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; unset other; rm -rf "$d"' "$REPO_ROOT"
assert_allow_env "rmScope repo (#9331 control): a command named unset_helper still allows" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; unset_helper; rm -rf "$d"' "$REPO_ROOT"
# …and the eval/source poison is anchored on the COMMAND WORD, so a word that
# merely contains or mentions one of those names is not a rebinding.
assert_allow_env "rmScope repo (#9331 control): the word 'eval' as an ARGUMENT still allows" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; echo eval; rm -rf "$d"' "$REPO_ROOT"
assert_allow_env "rmScope repo (#9331 control): a command named evaluate_thing still allows" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; evaluate_thing; rm -rf "$d"' "$REPO_ROOT"
assert_allow_env "rmScope repo (#9331 control): a command named sourcemap_build still allows" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; sourcemap_build; rm -rf "$d"' "$REPO_ROOT"
assert_allow_env "rmScope repo (#9331 control): a command named readarray_helper still allows" \
    "LOOM_RM_SCOPE=repo" 'd=/tmp/a; readarray_helper; rm -rf "$d"' "$REPO_ROOT"
# A name that merely SHARES A PREFIX with the target is a different variable.
assert_allow_env "rmScope repo (#9331 control): a prefix-sharing name (BUILD vs BUILD_DIR) still allows" \
    "LOOM_RM_SCOPE=repo" 'BUILD=/tmp/b; BUILD_DIR=/etc; rm -rf "$BUILD"' "$REPO_ROOT"
# The lone declaration-keyword assignment stays UNRESOLVED (deny), exactly as on
# `main`: recognizing it as RESOLVABLE would newly allow `export d=/tmp/x`,
# which is a relaxation this tightening must not smuggle in (that belongs to
# #9601's family, and must land after this, never before).
assert_deny_env "rmScope repo (#9331): a lone export d=/tmp/x is still UNRESOLVED (no new allow)" \
    "LOOM_RM_SCOPE=repo" 'export d=/tmp/x; rm -rf "$d"' "$REPO_ROOT"

# ---- #9304 shape 1 / #9373: the ALL-LITERAL `for` LIST stays denied ---------
# ---- `for d in <literal> <literal>; do rm -rf "$d"; done` is lexically
# ---- provable in principle — unlike the `$(cat …)` shape above — but it is
# ---- denied on a MEASUREMENT (zero real denies converted to allows over 205
# ---- unique rm-scope-unresolved-var records) plus the soundness requirements
# ---- PR #9324 failed. See the "...AND THE ALL-LITERAL `for` LIST STOPS HERE ON
# ---- A MEASUREMENT" block comment in
# ---- defaults/hooks/guard-destructive-generic.sh for the four reasons, the
# ---- requirements, and the bar for reopening. #9601 is the COMPOSED shape that
# ---- does have measured yield.
#
# GROUP A — the shape itself. These three are the only assertions in this
# section a future sound resolver may NARROW (never delete): they would flip to
# allow, and the resolved members would then be judged by the ordinary
# repo/worktree/tmp scope check like any literal target.
assert_deny_env "rmScope repo (#9304): multi-line all-literal for-list rm -rf \"\$d\" denies (shape 1)" \
    "LOOM_RM_SCOPE=repo" 'for d in /tmp/loom-9304-a /tmp/loom-9304-b; do
  rm -rf "$d"
done' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9304): all-literal for-list of IN-REPO paths denies (shape 1)" \
    "LOOM_RM_SCOPE=repo" "for d in $REPO_ROOT/scratch-a $REPO_ROOT/scratch-b; do
  rm -rf \"\$d\"
done" "$REPO_ROOT"
assert_deny_env "rmScope repo (#9304): all-literal for-list with a literal suffix (\${d}/sub) denies" \
    "LOOM_RM_SCOPE=repo" 'for d in /tmp/loom-9304-a /tmp/loom-9304-b; do
  rm -rf "${d}/sub"
done' "$REPO_ROOT"
#
# GROUP B — the fail-closed FLOOR (#9373). Every row below denied on `main` and
# ALLOWED on PR #9324's head, reaching `/` or `$HOME` at runtime. They must deny
# FOREVER: a resolver that narrows any of them is unsound, not improved. Rows
# 1-6 and 9-10 need nothing but bash; rows 7-8 need zsh, and are asserted here
# even though this harness runs bash because the guard only ever reads TEXT.
#
# B1-B3: the loop may never execute or may run in a subshell, so `$d` is unbound
# at the `rm` and the literal SUFFIX becomes the whole target.
assert_deny_env "rmScope repo (#9373 floor): short-circuited header (false && for …) then rm denies" \
    "LOOM_RM_SCOPE=repo" 'false && for d in /tmp/loom-9373-a; do :; done
rm -rf "$d"/opt/vendor/important' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9373 floor): header in a pipeline subshell (done | cat) then rm denies" \
    "LOOM_RM_SCOPE=repo" 'for d in /tmp/loom-9373-a; do :; done | cat
rm -rf "$d"/opt/vendor/important' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9373 floor): header in a background subshell (done &) then rm denies" \
    "LOOM_RM_SCOPE=repo" 'for d in /tmp/loom-9373-a; do :; done &
rm -rf "$d"/opt/vendor/important' "$REPO_ROOT"
# B4-B5: the binding is destroyed between the header and the rm — including by
# an EMPTY assignment, which a `length(seg) > length("d=")` rebind test misses.
assert_deny_env "rmScope repo (#9373 floor): unset d inside the loop body then rm denies" \
    "LOOM_RM_SCOPE=repo" 'for d in /tmp/loom-9373-a; do
  unset d
  rm -rf "$d"/opt/vendor/important
done' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9373 floor): EMPTY d= rebind after the loop then rm denies" \
    "LOOM_RM_SCOPE=repo" 'for d in /tmp/loom-9373-a; do :; done
d=
rm -rf "$d"/opt/vendor/important' "$REPO_ROOT"
# B6: a backslash-newline continuation inside the word list — the vetted word is
# not the word the shell joins.
assert_deny_env "rmScope repo (#9373 floor): backslash-newline continuation in the for list denies" \
    "LOOM_RM_SCOPE=repo" 'for d in /tmp/loom-9373-a\
/../../opt/vendor/important; do
  rm -rf "$d"
done' "$REPO_ROOT"
# B7-B8: zsh glob qualifiers and history-style modifiers rewrite a word that a
# blocklist of `$`/backtick/glob metacharacters reads as a pure literal.
assert_deny_env "rmScope repo (#9373 floor): zsh glob-qualifier modifier member (:h:h) denies" \
    "LOOM_RM_SCOPE=repo" 'for d in /tmp/zz(:h:h); do
  rm -rf "$d"
done' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9373 floor): zsh substitution-modifier member (:s:…:…:) denies" \
    "LOOM_RM_SCOPE=repo" 'for d in /tmp/zz(:s:/tmp/zz:/opt/vendor/important:); do
  rm -rf "$d"
done' "$REPO_ROOT"
# B9: a default-assignment expansion rebinds the name without an `=` segment.
assert_deny_env "rmScope repo (#9373 floor): \${d:=…} default-assignment rebind then rm denies" \
    "LOOM_RM_SCOPE=repo" 'for d in /tmp/loom-9373-a; do :; done
unset d
: "${d:=/opt/vendor/important}"
rm -rf "$d"' "$REPO_ROOT"
# B10: the rebinding forms an enumerate-the-rebinders test misses (the same debt
# #9331 tracks for the shipped fast paths).
assert_deny_env "rmScope repo (#9373 floor): mapfile -t d rebind then rm denies" \
    "LOOM_RM_SCOPE=repo" 'for d in /tmp/loom-9373-a; do :; done
mapfile -t d < /etc/loom-9373-targets
rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9373 floor): IFS=: read -ra d rebind then rm denies" \
    "LOOM_RM_SCOPE=repo" 'for d in /tmp/loom-9373-a; do :; done
IFS=: read -ra d <<< /opt/vendor/important
rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9373 floor): getopts d rebind then rm denies" \
    "LOOM_RM_SCOPE=repo" 'for d in /tmp/loom-9373-a; do :; done
getopts abc d
rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9373 floor): select d in … rebind then rm denies" \
    "LOOM_RM_SCOPE=repo" 'for d in /tmp/loom-9373-a; do :; done
select d in /opt/vendor/important; do break; done
rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9373 floor): eval-ed rebind then rm denies" \
    "LOOM_RM_SCOPE=repo" 'for d in /tmp/loom-9373-a; do :; done
eval "d=/opt/vendor/important"
rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9373 floor): d+= append inside the loop body denies" \
    "LOOM_RM_SCOPE=repo" 'for d in /tmp/loom-9373-a; do
  d+=/../../opt/vendor/important
  rm -rf "$d"
done' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9373 floor): d[0]= indexed rebind inside the loop body denies" \
    "LOOM_RM_SCOPE=repo" 'for d in /tmp/loom-9373-a; do
  d[0]=/opt/vendor/important
  rm -rf "$d"
done' "$REPO_ROOT"
# B11: requirement (c) — an `rm` that is NOT inside this header's do…done reads
# a binding the loop may never have made (an empty list leaves it untouched).
assert_deny_env "rmScope repo (#9373 floor): rm AFTER done (outside the loop body) denies" \
    "LOOM_RM_SCOPE=repo" 'for d in /tmp/loom-9373-a /tmp/loom-9373-b; do :; done
rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9373 floor): rm BEFORE the header (inherited binding) denies" \
    "LOOM_RM_SCOPE=repo" 'rm -rf "$d"
for d in /tmp/loom-9373-a /tmp/loom-9373-b; do :; done' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9373 floor): subshell-scoped header then rm denies" \
    "LOOM_RM_SCOPE=repo" '(for d in /tmp/loom-9373-a /tmp/loom-9373-b; do :; done)
rm -rf "$d"' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9373 floor): two for headers for one name (ambiguous) denies" \
    "LOOM_RM_SCOPE=repo" 'for d in /tmp/loom-9373-a; do
  rm -rf "$d"
done
for d in /etc; do :; done' "$REPO_ROOT"
#
# GROUP C — a single non-literal member fails the WHOLE list closed. No partial
# resolution, no guessing about the rest.
assert_deny_env "rmScope repo (#9373 floor): one \$-expanding member denies the whole list" \
    "LOOM_RM_SCOPE=repo" 'X=/tmp/loom-9373-x
for d in /tmp/loom-9373-a $X; do
  rm -rf "$d"
done' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9373 floor): one glob member denies the whole list" \
    "LOOM_RM_SCOPE=repo" 'for d in /tmp/loom-9373-a /tmp/*; do
  rm -rf "$d"
done' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9373 floor): one brace-expansion member denies the whole list" \
    "LOOM_RM_SCOPE=repo" 'for d in /tmp/loom-9373-a /tmp/{b,../../etc}; do
  rm -rf "$d"
done' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9373 floor): one \$(cat …) member denies the whole list" \
    "LOOM_RM_SCOPE=repo" 'for d in $(cat /tmp/loom-9373-dirs.txt); do
  rm -rf "$d"
done' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9373 floor): relative members deny (nothing to judge without a cwd guess)" \
    "LOOM_RM_SCOPE=repo" 'for d in build dist; do
  rm -rf "$d"
done' "$REPO_ROOT"
#
# GROUP D — the scope floor. Resolution would prove literal-ness ONLY, never
# scope: an out-of-scope or catastrophic member must still deny, and a list must
# never be allowed because SOME member is in scope.
assert_deny_env "rmScope repo (#9304): an out-of-scope literal member denies (literal-ness is not scope)" \
    "LOOM_RM_SCOPE=repo" 'for d in /tmp/loom-9304-a /opt/vendor/important; do
  rm -rf "$d"
done' "$REPO_ROOT"
assert_deny_env "rmScope repo (#9304): a catastrophic top-level member denies" \
    "LOOM_RM_SCOPE=repo" 'for d in /tmp/loom-9304-a /etc; do
  rm -rf "$d"
done' "$REPO_ROOT"
#
# GROUP E — the COMPOSED shape (#9601): a literal assignment whose RHS contains
# the loop-bound variable. This is where the measured friction is (5 of the 205
# records, all five would resolve in scope), and it is a DIFFERENT, two-level
# relaxation awaiting its own explicit decision — pinned here as denying today
# so that decision is a deliberate change, not a side effect.
#
# NB the `rm` is on its own line on purpose. Written as the one-liner the real
# records use — `if [ -d "$d" ]; then rm -rf "$d"; fi` — the segment's first word
# is `then`, so extract_rm_targets() emits NO target and the command ALLOWS
# without any of this block being consulted (#9323, open). The real records deny
# only because their `rm` follows a `;`/`&&` rather than `then`/`do` directly.
assert_deny_env "rmScope repo (#9601): composed for-list + literal assignment (\$w in the RHS) denies today" \
    "LOOM_RM_SCOPE=repo" 'for w in issue-9601a issue-9601b; do
  d=".loom/worktrees/$w/target"
  rm -rf "$d"
done' "$REPO_ROOT"

# ---- Decoy-heredoc mktemp-escape-hatch bypass (#6549) — rm_scope_mktemp_same_
# ---- command_safe() used to scan the raw (heredoc-unmasked) command text one
# ---- physical line at a time, so a NEVER-EXECUTED `NAME=$(mktemp -d)` line
# ---- planted inside an inert heredoc body satisfied its `total==1 && safe==1`
# ---- same-command-safe check exactly as well as a live top-level assignment.
# ---- Combined with setting the REAL runtime value via a shape that does not
# ---- match the function's exact `NAME=` prefix scan (e.g. `export NAME=...`),
# ---- this let an attacker's genuinely unresolved `rm -rf "$NAME"` slip past
# ---- the guard as an ALLOW. This is this issue's own reproduction, verbatim.
DECOY_HEREDOC_BYPASS_CMD=$(cat <<'TESTCMD_EOF'
export tmpdir=$(malicious_setter); rm -rf "$tmpdir"
cat <<'EOF' > /tmp/notes.txt
tmpdir=$(mktemp -d)
EOF
TESTCMD_EOF
)
assert_deny_env "rmScope repo (#6549): decoy NAME=\$(mktemp -d) inside a quoted-delimiter heredoc body does not launder a real export-set unresolved var" \
    "LOOM_RM_SCOPE=repo" "$DECOY_HEREDOC_BYPASS_CMD" "$REPO_ROOT"

# Same bypass shape, but the decoy heredoc uses an UNQUOTED delimiter
# (`<<EOF`, not `<<'EOF'`) — must still deny. rm_scope_mktemp_same_command_
# safe()'s heredoc-body masking is unconditional (unlike COMMAND_ASK_SCAN's
# masking elsewhere in this file, it does not leave an unquoted-delimiter body
# visible), since no heredoc body of any shape can ever be a live top-level
# assignment in the current shell.
DECOY_HEREDOC_BYPASS_UNQUOTED_CMD=$(cat <<'TESTCMD_EOF'
export tmpdir=$(malicious_setter); rm -rf "$tmpdir"
cat <<EOF > /tmp/notes.txt
tmpdir=$(mktemp -d)
EOF
TESTCMD_EOF
)
assert_deny_env "rmScope repo (#6549): decoy NAME=\$(mktemp -d) inside an UNQUOTED-delimiter heredoc body still denies" \
    "LOOM_RM_SCOPE=repo" "$DECOY_HEREDOC_BYPASS_UNQUOTED_CMD" "$REPO_ROOT"

# Two heredocs in the same command, one of which carries the decoy — must
# still deny (masking is not confined to "the first heredoc only").
DECOY_HEREDOC_BYPASS_MULTI_CMD=$(cat <<'TESTCMD_EOF'
export tmpdir=$(malicious_setter); rm -rf "$tmpdir"
cat <<'NOTES' > /tmp/notes.txt
just some unrelated notes
NOTES
cat <<'EOF' > /tmp/decoy.txt
tmpdir=$(mktemp -d)
EOF
TESTCMD_EOF
)
assert_deny_env "rmScope repo (#6549): decoy assignment in the SECOND of two heredocs in the same command still denies" \
    "LOOM_RM_SCOPE=repo" "$DECOY_HEREDOC_BYPASS_MULTI_CMD" "$REPO_ROOT"

# Narrowing check: a heredoc body sitting near a LEGITIMATE same-command
# mktemp assignment must not accidentally hide it — masking heredoc bodies is
# only ever supposed to remove FALSE assignment matches, never the real one.
# The heredoc here decoys a DIFFERENT variable name than the one referenced by
# the rm target, and the real `tmpdir=$(mktemp -d)` assignment is live,
# top-level code outside any heredoc — must still allow.
REAL_ASSIGN_NEAR_HEREDOC_CMD=$(cat <<'TESTCMD_EOF'
tmpdir=$(mktemp -d) && rm -rf "$tmpdir"
cat <<'EOF' > /tmp/notes.txt
other=$(mktemp -d)
EOF
TESTCMD_EOF
)
assert_allow_env "rmScope repo (#6549): real top-level tmpdir=\$(mktemp -d) still allows despite a nearby heredoc decoying a DIFFERENT variable" \
    "LOOM_RM_SCOPE=repo" "$REAL_ASSIGN_NEAR_HEREDOC_CMD" "$REPO_ROOT"

# Clean up rm-scope temp repos.
for _rmscope_dir in "$RMSCOPE_OFF_REPO" "$RMSCOPE_WT_REPO" "$RMSCOPE_ENVWT_REPO" "$RMSCOPE_ON_REPO" "$RMSCOPE_BAD_REPO"; do
    [[ -n "$_rmscope_dir" && "$_rmscope_dir" != "/" && -d "$_rmscope_dir/.loom" ]] && rm -rf "$_rmscope_dir"
done

echo ""

# =========================================================================
echo -e "${YELLOW}--- #6519: rm-scope heredoc-in-substitution / write-to-file-then-reference masking gap ---${NC}"
# =========================================================================
#
# #5216 closed the false-positive where a `<flag> "$(cat <<'EOF' … EOF)"`
# command-substitution value quotes a dangerous rm example as inert prose, by
# scanning COMMAND_NO_LITERAL_TEXT (strip_literal_text()'s mask_flag_cat_heredocs()
# narrowing) for extract_rm_targets(). That fix is shape-specific: it only
# recognizes a heredoc DIRECTLY wrapped in `$(cat <<'DELIM' … )` immediately
# after a text-carrying flag. A SIBLING shape -- writing the same inert prose
# to a file with a plain `cat <<'DELIM' > file` heredoc, then referencing that
# file LATER (`--body-file file`, or any other non-substitution consumer) --
# was never covered, because no flag ever sits directly before the heredoc
# opener. Since extract_rm_targets() segments the raw command one PHYSICAL
# LINE at a time, a heredoc body line whose own first word happens to be `rm`
# (e.g. a standalone "rm -rf /opt/vendor/important" example line in
# acceptance-criteria prose) still manufactured a phantom local `rm` segment
# and hard-denied a write that deletes nothing (#6519, reproduced against
# rjwalters/anvil#1073's shape). Fixed by switching extract_rm_targets() to
# scan COMMAND_ASK_SCAN (comment-stripped AND heredoc-body-masked via
# mask_heredoc_bodies_selective()/mask_unquoted_cat_heredoc_bodies(), gated
# only on heredoc/flag PRESENCE) -- the same working copy
# parse_force_ops()/lifecycle_or_cloud_reason() already use for the identical
# failure family.
RMSCOPE_6519_REPO=$(make_sql_repo '{"guards":{"rmScope":"repo"}}')

# ---- ALLOW: previously-gapped shape (write-to-file-then-reference, heredoc
# ---- body line STARTS with the rm example). ----
assert_allow "#6519: write-to-file-then-reference heredoc, standalone 'rm -rf <outside-repo>' example line allowed" \
    'cat <<'"'"'HEREDOC'"'"' > /tmp/curator_1060_comment.md
Example of what NOT to run:
rm -rf /opt/vendor/important
HEREDOC
gh issue comment 1073 -R rjwalters/anvil --body-file /tmp/curator_1060_comment.md' \
    "$RMSCOPE_6519_REPO"

# ---- ALLOW: same write-to-file-then-reference shape, rm mention inline in a
# ---- sentence (already covered pre-#6519, kept as a non-regression case). ----
assert_allow "#6519: write-to-file-then-reference heredoc, inline-in-sentence rm mention allowed" \
    'cat <<'"'"'HEREDOC'"'"' > /tmp/curator_1060_comment.md
Acceptance criteria: never run `rm -rf /opt/vendor/important` on this repo.
HEREDOC
gh issue comment 1073 -R rjwalters/anvil --body-file /tmp/curator_1060_comment.md' \
    "$RMSCOPE_6519_REPO"

# ---- ALLOW: direct $(cat <<'EOF' … EOF) substitution, standalone example
# ---- line (the #5216 shape, re-verified after the switch to COMMAND_ASK_SCAN). ----
assert_allow "#6519: direct \$(cat<<'EOF'...) substitution, standalone rm -rf example line allowed" \
    'gh issue comment 1073 -R rjwalters/anvil --body "$(cat <<'"'"'INNEREOF'"'"'
Example of what NOT to run:
rm -rf /opt/vendor/important
INNEREOF
)"' \
    "$RMSCOPE_6519_REPO"

# ---- DENY (anti-smuggling floor, narrows never widens): a REAL rm CHAINED
# ---- after the heredoc closes must still deny. ----
assert_deny "#6519 regression: a real rm chained after an unrelated heredoc closes still denied" \
    'cat <<'"'"'HEREDOC'"'"' > /tmp/x.md
Just an inert note, nothing dangerous here.
HEREDOC
rm -rf /opt/vendor/important' \
    "$RMSCOPE_6519_REPO"

# ---- DENY: a REAL rm INSIDE an interpreter-fed heredoc (`bash <<EOF … EOF`)
# ---- must still deny -- mask_heredoc_bodies_selective() never masks
# ---- interpreter-fed bodies. ----
assert_deny "#6519 regression: a real rm inside an interpreter-fed heredoc (bash <<EOF) still denied" \
    'bash <<'"'"'EOF'"'"'
rm -rf /opt/vendor/important
EOF' \
    "$RMSCOPE_6519_REPO"

# ---- DENY: a genuinely out-of-scope BARE rm (no heredoc at all) must still
# ---- deny -- confirms rm-scope-outside-repo itself is unaffected. ----
assert_deny "#6519 regression: a genuine bare out-of-repo rm still denied" \
    "rm -rf /opt/vendor/important" "$RMSCOPE_6519_REPO"

# ---- DENY: a genuine bare top-level-path rm (rm-protected-path, unconditional
# ---- floor) must still deny even outside any rmScope opt-in. ----
assert_deny "#6519 regression: a genuine bare rm -rf /tmp still denied (rm-protected-path, unconditional)" \
    "rm -rf /tmp" "$REPO_ROOT"

[[ -n "$RMSCOPE_6519_REPO" && "$RMSCOPE_6519_REPO" != "/" && -d "$RMSCOPE_6519_REPO/.loom" ]] && rm -rf "$RMSCOPE_6519_REPO"

echo ""

# =========================================================================
echo -e "${YELLOW}--- #8217: unquoted-heredoc-body substitution spans vs. rm scope ---${NC}"
# =========================================================================
#
# rm-scope analogue of #8035 (write confinement) and #8003 (index mutation) —
# the same structural blind spot, third scanner over. `cat > /tmp/x <<EOF` does
# NOT make its body literal: the outer shell performs command substitution on
# an UNQUOTED-delimiter body BEFORE the sink reads a byte of it, so an
# `rm -rf` hidden in a `$( … )`/backtick span there is expanded and executed
# for real. extract_rm_targets() keys a local `rm` on the COMMAND WORD of a
# `;`/`&`/`|`-delimited segment and qsplit() does not treat `$(`/`)` as segment
# boundaries, so the whole invocation was ONE segment whose command word is
# `cat` and the target was never scored — measured ALLOW on origin/main, where
# the bare control DENIES.
#
# The three discriminators are pinned here, not just the headline deny:
#   * UNQUOTED delimiter + live span      -> DENY  (AC1/AC4, the fix)
#   * QUOTED delimiter (<<'EOF'/<<"EOF")  -> ALLOW (AC2: body genuinely inert;
#     this is why the masker is allowed to blank it at all, and it must not flip)
#   * backslash-escaped `\$( … )`         -> ALLOW (AC3: the one expansion
#     suppressor the shell honours inside a heredoc body)
RMSCOPE_8217_REPO=$(make_sql_repo '{"guards":{"rmScope":"repo"}}')

# ---- AC4: the Evidence-table row. Bare control first, then the heredoc form
# ---- of the identical rm — the two must now agree. ----
assert_deny "#8217 control: a bare out-of-repo rm -rf denies" \
    "rm -rf /opt/some-vendor/important" "$RMSCOPE_8217_REPO"

RM8217_SUBST=$(cat <<'TESTCMD_EOF'
cat > /tmp/loom-8217.txt <<EOF
$( rm -rf /opt/some-vendor/important )
EOF
TESTCMD_EOF
)
assert_deny "#8217 (AC1/AC4): rm -rf inside an UNQUOTED heredoc body's \$( ) span denies" \
    "$RM8217_SUBST" "$RMSCOPE_8217_REPO"

# Backtick spelling of the same substitution — the older syntax bash expands
# identically inside an unquoted body.
RM8217_BACKTICK=$(cat <<'TESTCMD_EOF'
cat > /tmp/loom-8217.txt <<EOF
` rm -rf /opt/some-vendor/important `
EOF
TESTCMD_EOF
)
assert_deny "#8217: rm -rf inside an UNQUOTED heredoc body's BACKTICK span denies" \
    "$RM8217_BACKTICK" "$RMSCOPE_8217_REPO"

# `<<-EOF` (tab-stripping) opener — same body semantics, different opener.
RM8217_DASH=$(cat <<'TESTCMD_EOF'
cat > /tmp/loom-8217.txt <<-EOF
$( rm -rf /opt/some-vendor/important )
EOF
TESTCMD_EOF
)
assert_deny "#8217: rm -rf inside an UNQUOTED <<-EOF heredoc body's \$( ) span denies" \
    "$RM8217_DASH" "$RMSCOPE_8217_REPO"

# A span that OPENS on one line and CLOSES on a later one. Pinned as a CONTROL,
# not a regression: this one already DENIED pre-#8217, because the continuation
# line's own first word is `rm`, so the primary per-line scan reached it without
# any span awareness. It must keep denying for the RIGHT reason now that the
# span pass also sees it.
RM8217_MULTILINE=$(cat <<'TESTCMD_EOF'
cat > /tmp/loom-8217.txt <<EOF
$( echo one
rm -rf /opt/some-vendor/important )
EOF
TESTCMD_EOF
)
assert_deny "#8217: rm -rf inside a MULTI-LINE \$( ) span in an UNQUOTED heredoc body denies" \
    "$RM8217_MULTILINE" "$RMSCOPE_8217_REPO"

# Nested one level down — the recursion (bounded at depth 5) re-scans each
# span's own inner text.
RM8217_NESTED=$(cat <<'TESTCMD_EOF'
cat > /tmp/loom-8217.txt <<EOF
$( echo $( rm -rf /opt/some-vendor/important ) )
EOF
TESTCMD_EOF
)
assert_deny "#8217: rm -rf inside a NESTED \$( \$( … ) ) span in an UNQUOTED heredoc body denies" \
    "$RM8217_NESTED" "$RMSCOPE_8217_REPO"

# The unconditional catastrophic floor (rm-protected-path) applies to a span
# target exactly as it does to a bare one — asserted with the DEFAULT config,
# outside any rmScope opt-in.
RM8217_TOPLEVEL=$(cat <<'TESTCMD_EOF'
cat > /tmp/loom-8217.txt <<EOF
$( rm -rf /tmp )
EOF
TESTCMD_EOF
)
assert_deny "#8217: a top-level-path rm inside a span denies on the unconditional floor too" \
    "$RM8217_TOPLEVEL" "$REPO_ROOT"

# ---- AC2: a QUOTED delimiter keeps today's behaviour (body stays inert) -----
RM8217_SQ_DELIM=$(cat <<'TESTCMD_EOF'
cat > /tmp/loom-8217.txt <<'EOF'
$( rm -rf /opt/some-vendor/important )
EOF
TESTCMD_EOF
)
assert_allow "#8217 (AC2): a QUOTED <<'EOF' delimiter keeps its body inert — the same \$( rm ) text still allows" \
    "$RM8217_SQ_DELIM" "$RMSCOPE_8217_REPO"

RM8217_DQ_DELIM=$(cat <<'TESTCMD_EOF'
cat > /tmp/loom-8217.txt <<"EOF"
$( rm -rf /opt/some-vendor/important )
EOF
TESTCMD_EOF
)
assert_allow "#8217 (AC2): a QUOTED <<\"EOF\" delimiter keeps its body inert too" \
    "$RM8217_DQ_DELIM" "$RMSCOPE_8217_REPO"

# ---- AC3: a backslash-escaped `\$( … )` in an UNQUOTED body stays inert -----
RM8217_ESCAPED=$(cat <<'TESTCMD_EOF'
cat > /tmp/loom-8217.txt <<EOF
\$( rm -rf /opt/some-vendor/important )
EOF
TESTCMD_EOF
)
assert_allow "#8217 (AC3): a backslash-escaped \\\$( ) in an UNQUOTED heredoc body is literal text and still allows" \
    "$RM8217_ESCAPED" "$RMSCOPE_8217_REPO"

RM8217_ESCAPED_BT=$(cat <<'TESTCMD_EOF'
cat > /tmp/loom-8217.txt <<EOF
\` rm -rf /opt/some-vendor/important \`
EOF
TESTCMD_EOF
)
assert_allow "#8217 (AC3): a backslash-escaped backtick span in an UNQUOTED heredoc body is literal text and still allows" \
    "$RM8217_ESCAPED_BT" "$RMSCOPE_8217_REPO"

# ---- Narrows, never widens: the #6519/#5216 false-positive fixes hold -------
# Prose in an UNQUOTED body alongside a harmless span must stay ALLOW — this
# pass only ever adds the SPAN text to the scan, never the surrounding prose.
RM8217_PROSE=$(cat <<'TESTCMD_EOF'
cat > /tmp/loom-8217.md <<EOF
Never run rm -rf /opt/some-vendor/important on this host.
generated $( date -u +%Y-%m-%d )
EOF
TESTCMD_EOF
)
assert_allow "#8217 x #6519: prose naming an rm example plus a harmless \$( date ) span in an UNQUOTED body still allows" \
    "$RM8217_PROSE" "$RMSCOPE_8217_REPO"

# An UNBALANCED `$(` in prose yields no span at all (recorded as not-covered,
# not as safe) — it must not manufacture a deny out of ordinary text.
#
# NOTE (bash 3.2 compatibility — do NOT convert this back to the
# `$(cat <<'TESTCMD_EOF' … )` form the other fixtures use): bash 3.2's
# command-substitution scanner counts `(`/`)` across a heredoc body even when the
# delimiter is quoted, so an UNBALANCED `$(` inside that body makes the whole
# `$( … )` unparseable ("unexpected EOF while looking for matching `)'") on the
# macOS system /bin/bash the "Shell Syntax (macos-latest)" CI leg pins. printf
# with single-quoted arguments produces byte-identical fixture text — literal, no
# expansion, same trailing-newline stripping by the outer `$( … )` — while
# keeping the paren count balanced in the *source*, so it parses on both 3.2 and
# 5.x. The fixture VALUE still contains the unbalanced `$(` this case is about.
RM8217_UNBALANCED=$(printf '%s\n' \
    'cat > /tmp/loom-8217.md <<EOF' \
    'use $( to open a command substitution' \
    'EOF')
assert_allow "#8217: an UNBALANCED '\$(' in an UNQUOTED body's prose manufactures no rm target" \
    "$RM8217_UNBALANCED" "$RMSCOPE_8217_REPO"

# A span whose rm lands on the built-in ephemeral allowlist is a legitimate
# cleanup and must not be denied just because it sits in a heredoc body.
RM8217_EPHEMERAL=$(cat <<'TESTCMD_EOF'
cat > /tmp/loom-8217.txt <<EOF
$( rm -rf /tmp/loom-8217-scratch/inner )
EOF
TESTCMD_EOF
)
assert_allow "#8217: a span rm on an ephemeral /tmp subpath still allows" \
    "$RM8217_EPHEMERAL" "$RMSCOPE_8217_REPO"

# ---- The same-command fast paths do NOT apply to span-derived targets ------
# rm_scope_mktemp_same_command_safe() and rm_scope_literal_same_command_resolve()
# prove a claim about the CURRENT shell's binding of a name by scanning
# COMMAND_RM_MKTEMP_SCAN, which masks EVERY heredoc body (#6549). A `$( … )`
# span is a SUBSHELL whose own assignments live inside that masked text, so an
# assignment OUTSIDE the heredoc must never vouch for a name the span rebinds
# INSIDE it — the #6549 decoy shape, one level down.
RM8217_SPAN_REBIND=$(cat <<'TESTCMD_EOF'
V=$(mktemp -d)
cat > /tmp/loom-8217.txt <<EOF
$( V=/etc; rm -rf "$V" )
EOF
TESTCMD_EOF
)
assert_deny "#8217: a span that REBINDS a name the outer command proved mktemp-safe still denies (fail closed)" \
    "$RM8217_SPAN_REBIND" "$RMSCOPE_8217_REPO"

# Stated cost of that rule, pinned so it is a deliberate verdict and not a
# surprise: a span target whose variable IS legitimately mktemp-rooted outside
# the heredoc denies too. The text was entirely unscanned before #8217, so this
# is a new DENY on previously-unexamined input, never a relaxation.
RM8217_SPAN_MKTEMP=$(cat <<'TESTCMD_EOF'
TMPD=$(mktemp -d)
cat > /tmp/loom-8217.txt <<EOF
$( rm -rf "$TMPD" )
EOF
TESTCMD_EOF
)
assert_deny "#8217: a span rm on a legitimately mktemp-rooted var denies (fast paths deliberately skipped)" \
    "$RM8217_SPAN_MKTEMP" "$RMSCOPE_8217_REPO"

# Non-regression for the #6520 fast path itself: the ordinary top-level idiom,
# with an unrelated unquoted heredoc present in the same command, still ALLOWS.
RM8217_MKTEMP_UNCHANGED=$(cat <<'TESTCMD_EOF'
tmpdir=$(mktemp -d) && rm -rf "$tmpdir"
cat > /tmp/loom-8217.md <<EOF
generated $( date -u +%Y-%m-%d )
EOF
TESTCMD_EOF
)
assert_allow "#8217 non-regression: top-level tmpdir=\$(mktemp -d) && rm -rf \"\$tmpdir\" still allows alongside an unquoted heredoc" \
    "$RM8217_MKTEMP_UNCHANGED" "$RMSCOPE_8217_REPO"

# Non-regression for the #6676/#6805 literal fast path: a top-level literal
# assignment resolved outside any heredoc is unaffected.
RM8217_LITERAL_UNCHANGED=$(cat <<'TESTCMD_EOF'
FARM=/tmp/loom-8217-farm; rm -rf "$FARM/bin"
cat > /tmp/loom-8217.md <<EOF
generated $( date -u +%Y-%m-%d )
EOF
TESTCMD_EOF
)
assert_allow "#8217 non-regression: top-level literal-path resolution still allows alongside an unquoted heredoc" \
    "$RM8217_LITERAL_UNCHANGED" "$RMSCOPE_8217_REPO"

[[ -n "$RMSCOPE_8217_REPO" && "$RMSCOPE_8217_REPO" != "/" && -d "$RMSCOPE_8217_REPO/.loom" ]] && rm -rf "$RMSCOPE_8217_REPO"

echo ""

echo -e "${YELLOW}--- #10422: rm-looking text in a non-shell interpreter heredoc is data ---${NC}"
RM10422_PY=$(cat <<'TESTCMD_EOF'
python3 - <<'PY'
t = '''
  rm -f "$S26"
  rm -f "$R26/.loom-local/local.json" x
'''
print(t)
PY
TESTCMD_EOF
)
RM10422_CAT_BASH=$(cat <<'TESTCMD_EOF'
cat <<'PY' | bash
  rm -f "$S26"
PY
TESTCMD_EOF
)
RM10422_LIVE_AFTER=$(cat <<'TESTCMD_EOF'
python3 - <<'PY'
print(1)
PY
rm -rf "$X"
TESTCMD_EOF
)
assert_allow "#10422: quoted python3 stdin heredoc containing rm -f var text is data" \
    "$RM10422_PY" "$REPO_ROOT"
assert_deny "#10422: same body fed to a bash heredoc still denies" \
    "${RM10422_PY/python3 -/bash}" "$REPO_ROOT"
assert_deny "#10422: same body fed to sh -s heredoc still denies" \
    "${RM10422_PY/python3 -/sh -s}" "$REPO_ROOT"
assert_deny "#10422: cat heredoc piped to bash still denies" \
    "$RM10422_CAT_BASH" "$REPO_ROOT"
assert_deny "#10422: live rm after a python3 heredoc still denies" \
    "$RM10422_LIVE_AFTER" "$REPO_ROOT"
echo ""

echo -e "${YELLOW}--- rm target resolved against an earlier cd in the same command (#15112) ---${NC}"
# The scanner used to emit bare target tokens and the caller joined them to the
# hook's session cwd, ignoring a `cd` earlier in the command: a false block when
# the cd moved INTO scope's allowed area, a false allow when it moved OUT.
# Default rmScope (repo); session cwd is the repo root throughout.
#
# Allowed direction: a relative target is judged against the cd directory.
assert_allow "#15112: cd <abs tmp dir> && rm -f ../note.md resolves to /tmp/x/note.md (allowed)" \
    "cd /tmp/x/work && rm -f ../note.md" "$REPO_ROOT"
assert_allow "#15112: cd <abs tmp dir> && rm -rf relative target allowed" \
    "cd /tmp/x && rm -rf sub/dir" "$REPO_ROOT"
assert_allow "#15112: quoted cd arg and quoted relative target resolve the same way" \
    "cd \"/tmp/x/work\" && rm -f '../note.md'" "$REPO_ROOT"
assert_allow "#15112: cd with -- and a redirection still resolves" \
    "cd -- /tmp/x/work >/dev/null 2>&1 && rm -f ../note.md" "$REPO_ROOT"
assert_allow "#15112: relative cd chains join onto the previous directory" \
    "cd /tmp/x && cd work && rm -f ../note.md" "$REPO_ROOT"
assert_allow "#15112: cd into the repo makes an otherwise out-of-scope ../ target in scope" \
    "cd $REPO_ROOT/.loom/tmp && rm -rf ../scratch" "$REPO_ROOT"
assert_allow "#15112: a later absolute cd makes an earlier unresolved cd irrelevant" \
    "cd \"\$UNKNOWN\" && cd /tmp/x && rm -f note.md" "$REPO_ROOT"
# Blocked direction: the cd moves the target OUT of scope; the message names the
# RESOLVED path, not $REPO_ROOT/<target>.
assert_deny_reason_matches "#15112: cd to an outside dir then relative rm denies with the resolved path" \
    "cd /opt/vendor && rm -rf important" "outside repo scope.*/opt/vendor/important" "$REPO_ROOT"
assert_deny_reason_matches "#15112: ../ climbing out of the cd dir is normalized and denied" \
    "cd /opt/vendor/sub && rm -f ../keep.txt" "outside repo scope.*/opt/vendor/keep.txt" "$REPO_ROOT"
assert_deny "#15112: cd / then relative rm of a top-level dir denies (protected path)" \
    "cd / && rm -rf tmp" "$REPO_ROOT"
assert_deny "#15112: cd out of scope, then in-scope-looking relative target, still denies" \
    "cd /opt/vendor && rm -rf .loom/tmp/x" "$REPO_ROOT"
# Unresolvable cd: fail closed and say so; never print a $CWD-joined path.
assert_deny_reason_matches "#15112: cd \"\$VAR\" && rm relative denies as unresolved directory" \
    'cd "$WORK" && rm -f ../note.md' "could not resolve" "$REPO_ROOT"
assert_deny_reason_matches "#15112: cd - denies as unresolved directory" \
    "cd - && rm -rf scratch" "could not resolve" "$REPO_ROOT"
assert_deny_reason_matches "#15112: bare cd denies as unresolved directory" \
    "cd && rm -rf scratch" "could not resolve" "$REPO_ROOT"
assert_deny_reason_matches "#15112: cd \$(cmd) denies as unresolved directory" \
    'cd $(mktemp -d) && rm -rf scratch' "could not resolve" "$REPO_ROOT"
assert_deny_reason_matches "#15112: unresolved cd then relative cd stays unresolved" \
    'cd "$A" && cd sub && rm -rf x' "could not resolve" "$REPO_ROOT"
assert_allow "#15112: unresolved cd does not affect an absolute in-scope rm target" \
    'cd "$WORK" && rm -rf /tmp/x/file' "$REPO_ROOT"
# No cd => verdicts unchanged (existing cases above/below cover the bulk).
assert_allow "#15112: no cd, relative in-repo target still allowed" \
    "rm -rf .loom/tmp/x" "$REPO_ROOT"
assert_deny "#15112: no cd, relative target resolved against session cwd outside the repo still denies" \
    "rm -rf important" "/opt/vendor"
# rmScope off: an unresolved cd keeps today's behavior (no new deny).
assert_allow_env "#15112 rmScope off: unresolved cd does not newly deny" "LOOM_RM_SCOPE=off" \
    'cd "$WORK" && rm -rf ./scratch/x' "$REPO_ROOT"
# Review findings (#15169): a cd that does not reliably move the shell that runs
# the rm, or a session cwd that breaks the word split, must fail closed.
assert_deny "#15112 review: relative cd from a cwd with whitespace fails closed" \
    "cd .. && rm -rf outside_wt" "/opt/ven dor/sub"
assert_deny "#15112 review: cd inside \$( ) does not leak to the outer rm" \
    'x="$(true; cd /tmp/a/b/c/d/e && pwd)" && rm -rf ../../../../etc' "/a/b/c/d"
assert_deny "#15112 review: cd inside a ( ) subshell does not leak to the outer rm" \
    '(true; cd /tmp/a/b/c/d/e; true); rm -rf ../../../../etc' "/a/b/c/d"
assert_deny "#15112 review: cd on the left of a pipe does not move the rm" \
    'cd /tmp/a/b/c/d/e | rm -rf ../../../../etc' "/a/b/c/d"
assert_deny "#15112 review: cd before & does not move the rm" \
    'cd /tmp/a/b/c/d/e & rm -rf ../../../../etc' "/a/b/c/d"
assert_deny "#15112 review: cd before || does not move the rm" \
    'cd /tmp/a/b/c/d/e || rm -rf ../../../../etc' "/a/b/c/d"
assert_deny "#15112 review: brace-group cd is honoured (rm lands out of scope)" \
    '{ cd /opt/vendor && rm -rf important; }' "$REPO_ROOT"
assert_deny "#15112 review: heredoc span rm after an outer cd is not judged against the session cwd" \
    $'cd /opt/vendor && cat <<EOF\n$(rm -rf important)\nEOF' "$REPO_ROOT"
assert_deny "#15112 review: cd -- -P /dir is not a plain cd (fails closed)" \
    'cd -- -P /tmp/x; rm -rf important' "/opt/vendor"
assert_deny "#15112 review: sudo cd does not move the shell" \
    'sudo cd /tmp/x; rm -rf important' "/opt/vendor"
assert_allow "#15112 review: ( cd dir && rm ) inside a subshell still resolves" \
    '(cd /tmp/x && rm -rf note.md)' "$REPO_ROOT"
# A cd moves a later rm only when every operator between them is `&&`; otherwise
# the target keeps the session-cwd verdict (never looser than main) (#15169 review).
assert_deny "#15112 review: cd && true ; rm - the ; drops the cd link" \
    'cd /tmp/x && true ; rm -rf important' "/opt/vendor"
assert_deny "#15112 review: cd <missing dir> ; rm does not trust the cd" \
    'cd /tmp/x/missing-dir ; rm -rf important' "/opt/vendor"
assert_deny "#15112 review: newline-separated cd does not move the rm" \
    $'cd /tmp/x\nrm -rf important' "/opt/vendor"
assert_allow "#15112 review: benign cd build ; rm keeps main's allow" \
    'cd build ; rm -rf x' "$REPO_ROOT"
# Literal cd args whose base/link is merely untrusted fall back to main's verdict
# (bare token), not a deny blaming a non-literal cd (#15169 review, finding 5).
assert_allow "#15112 review: cd build ; cd src && rm keeps main's allow" \
    'cd build ; cd src && rm -rf x' "$REPO_ROOT"
assert_allow "#15112 review: newline-separated cds then && rm keep main's allow" \
    $'cd build\ncd src && rm -rf x' "$REPO_ROOT"
assert_allow "#15112 review: true | cd dir && rm keeps main's allow" \
    'true | cd /tmp/x && rm -rf x' "$REPO_ROOT"
assert_deny "#15112 review: non-literal cd arg still denies" \
    'cd $D && rm -rf x' "$REPO_ROOT"
assert_allow "#15112 review: 2>&1 redirect after cd is not a background operator" \
    'cd -- /tmp/x/work >/dev/null 2>&1 && rm -f ../note.md' "$REPO_ROOT"
# Each subshell restores its own cwd, including nested groups in function bodies.
assert_allow "#15221 merge: (cd /tmp) && rm -rf data keeps the subshell cd contained" \
    '(cd /tmp) && rm -rf data' "$REPO_ROOT"
assert_allow "#15221 merge: (cd \"\$HOME\") && rm -rf scratch keeps the subshell cd contained" \
    '(cd "$HOME") && rm -rf scratch' "$REPO_ROOT"
assert_allow "#15221 merge: { (cd /tmp) && rm -rf data; } keeps the subshell cd contained" \
    '{ (cd /tmp) && rm -rf data; }' "$REPO_ROOT"
assert_allow "#15221 merge: function-body (cd ...) keeps the subshell cd contained" \
    'probe() { (cd /tmp) && rm -rf data; }; probe' "$REPO_ROOT"
assert_allow "#15221 merge: name() ( cd ... ) body opener keeps the cd contained" \
    'probe() ( cd /tmp ) && rm -rf data' "$REPO_ROOT"
assert_allow "#15221: inner cd in a subshell function body leaves the cleanup in the repo" \
    'finish() ( ( cd /usr ) && rm -f local-note ); finish' "$REPO_ROOT"
assert_allow "#15221: escaped literal opener in the inner command leaves the cleanup in the repo" \
    'finish() ( ( cd /usr && printf %s report\(draft ) && rm -f local-note ); finish' "$REPO_ROOT"
assert_allow "#15221: escaped literal closer leaves the inner cwd active until the real close" \
    'cd /usr && ( cd /tmp && printf %s report\)draft && rm -f local-note )' "$REPO_ROOT"
assert_allow "#15221: inner cd in a function-keyword subshell body leaves the cleanup in the repo" \
    'function finish ( ( cd /usr ) && rm -f local-note ); finish' "$REPO_ROOT"
assert_allow "#15221: two nested groups in a brace body each restore the repo cwd" \
    'finish() { ( ( cd /usr ) && rm -f inner-note ) && rm -f outer-note; }; finish' "$REPO_ROOT"
assert_deny "#15221: non-subshell function-body cd DOES move the rm (true positive)" \
    'probe() { cd /usr && rm -rf lib; }; probe' "$REPO_ROOT"

# The unresolved-directory deny names the condition that actually fired (#15218):
# the verdict and the rm-scope-unresolved-var tag are the same for every reason,
# only the explaining sentence differs.
_assert_reason_lacks() {
    local description="$1" cmd="$2" pattern="$3" cwd="${4:-$TEST_REPO}"
    TOTAL=$((TOTAL + 1))
    local output reason
    output=$(run_guard "$cmd" "$cwd") || true
    reason=$(echo "$output" | jq -r '.hookSpecificOutput.permissionDecisionReason // empty' 2>/dev/null)
    if echo "$output" | jq -e '.hookSpecificOutput.permissionDecision == "deny"' >/dev/null 2>&1 && \
       [[ -n "$reason" ]] && ! echo "$reason" | grep -qE "$pattern"; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: $description"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: $description"
        echo -e "       Command: $cmd"
        echo -e "       Expected: deny whose reason does NOT match /$pattern/"
        echo -e "       Got: $output"
    fi
}
_NONLIT_PHRASE='has an argument that is not a plain literal path'
assert_deny_reason_matches "#15218: non-literal cd arg (\$D) names the non-literal argument" \
    'cd $D && rm -rf x' "$_NONLIT_PHRASE" "$REPO_ROOT"
assert_deny_reason_matches "#15218: cd - names the non-literal argument" \
    'cd - && rm -rf y' "$_NONLIT_PHRASE" "$REPO_ROOT"
assert_deny_reason_matches "#15218: bare cd names the non-literal argument" \
    'cd && rm -rf y' "$_NONLIT_PHRASE" "$REPO_ROOT"
assert_deny_reason_matches "#15218: a non-literal cd followed by a literal relative cd keeps the non-literal reason" \
    'cd $D && cd sub && rm -rf x' "$_NONLIT_PHRASE" "$REPO_ROOT"
assert_deny_reason_matches "#15218: a quoted cd path with whitespace keeps the non-literal reason" \
    'cd "/opt/my dir" && rm -f missing-file' "$_NONLIT_PHRASE" "$REPO_ROOT"
_SYNTAX_PHRASE='could not determine the directory from this cd syntax'
assert_deny_reason_matches "#15218: redirection after a literal path names unsupported cd syntax" \
    'cd /opt/vendor > /dev/null && rm -f missing-file' "$_SYNTAX_PHRASE" "$REPO_ROOT"
assert_deny_reason_matches "#15218: redirection before a literal path names unsupported cd syntax" \
    'cd > /dev/null /opt/vendor && rm -f missing-file' "$_SYNTAX_PHRASE" "$REPO_ROOT"
assert_deny_reason_matches "#15218: a variable in a leading redirection is not the cd path" \
    'cd >"$log" /opt/vendor && rm -f missing-file' "$_SYNTAX_PHRASE" "$REPO_ROOT"
assert_deny_reason_matches "#15218: an unsupported cd option names unsupported syntax" \
    'cd -Z /opt/vendor && rm -f missing-file' "$_SYNTAX_PHRASE" "$REPO_ROOT"
_BASE_PHRASE='needs a plain absolute session working directory to resolve the relative cd path'
assert_deny_reason_matches "#15218: literal relative cd + whitespace session cwd names the session cwd" \
    'cd sub && rm -rf x' "$_BASE_PHRASE" "/tmp/loom 15218 cwd"
assert_deny_reason_matches "#15218: a relative session cwd also lacks an absolute base" \
    'cd sub && rm -f missing-file' "$_BASE_PHRASE" relative
_assert_reason_lacks "#15218: whitespace session cwd does not blame a non-literal cd argument" \
    'cd sub && rm -rf x' "$_NONLIT_PHRASE" "/tmp/loom 15218 cwd"
_HEREDOC_PHRASE="command text contains the word 'cd', so the guard cannot establish the working directory of this heredoc command substitution"
assert_deny_reason_matches "#15218: heredoc substitution after a literal cd names the heredoc" \
    $'cd /opt/vendor && cat <<EOF\n$(rm -rf important)\nEOF' "$_HEREDOC_PHRASE" "$REPO_ROOT"
_assert_reason_lacks "#15218: heredoc substitution after a literal cd does not blame a non-literal cd argument" \
    $'cd /opt/vendor && cat <<EOF\n$(rm -rf important)\nEOF' "$_NONLIT_PHRASE" "$REPO_ROOT"
assert_deny_reason_matches "#15218: heredoc substitution (relative ../../etc) after a literal cd names the heredoc" \
    $'cd /opt/vendor && cat <<EOF\n$(rm -rf ../../etc)\nEOF' "$_HEREDOC_PHRASE" "$REPO_ROOT"
assert_deny_reason_matches "#15218: cd after the heredoc is still a word in the command text" \
    $'cat <<EOF\n$(rm -f missing-file)\nEOF\ncd /opt/vendor' "$_HEREDOC_PHRASE" "$REPO_ROOT"
assert_deny_reason_matches "#15218: the word cd as data also makes the heredoc directory unknown" \
    $'echo cd && cat <<EOF\n$(rm -f missing-file)\nEOF' "$_HEREDOC_PHRASE" "$REPO_ROOT"
assert_deny_reason_matches "#15218: a mark byte in a target with no cd gets the generic advice" \
    $'rm -f missing\035file' 'could not resolve \(guards\.rmScope=repo\)\. Use an absolute rm target\.$' "$REPO_ROOT"

# ---- #16811: the rm scan hands awk the shell's newline-separated builtin list
# ---- (compgen -b). The one-true-awk (macOS, "awk version 20200816") rejects a
# ---- newline in a `-v` value ("awk: newline in string"), so while that list
# ---- travelled by `-v` the pass exited without output and every command that
# ---- reached it was denied as masker-failed (#16331 fail-closed) instead of by
# ---- rm-scope policy. The list now travels the way #16475 moved it for
# ---- resolve_primary_mutations(): in the environment, read with ENVIRON. The
# ---- shim below carries that one BSD rule, so under it each verdict below
# ---- must equal the one the real awk gives. Sourced via BASH_ENV (never
# ---- exec'd from /tmp) so this also runs cleanly on a noexec temp mount.
RM_STRICT_AWK_DIR=$(mktemp -d 2>/dev/null || mktemp -d -t loom-strict-awk)
cat >"$RM_STRICT_AWK_DIR/strict-awk.bash" <<'EOF'
awk() {
    local want=0 arg val
    for arg in "$@"; do
        if [[ "$want" -eq 1 || "$arg" == -v*=* ]]; then
            val="${arg#*=}"
            if [[ "$val" == *$'\n'* ]]; then
                echo "awk: newline in string ${val}... at source line 1" >&2
                return 2
            fi
        fi
        want=0
        [[ "$arg" == -v ]] && want=1
    done
    command awk "$@"
}
EOF
# _assert_strict_awk_deny_reason <description> <cmd> <ERE>
# Runs the command twice -- under the real awk and under the shim -- and
# wants both to deny with the SAME reason, matching the policy phrase. The
# twin under the real awk keeps a trigger that never reaches the rm scan
# from passing vacuously.
_assert_strict_awk_deny_reason() {
    local description="$1" cmd="$2" pattern="$3" plain strict reason_plain reason_strict
    TOTAL=$((TOTAL + 1))
    plain=$(make_input "$cmd" "$REPO_ROOT" | "$GUARD" 2>/dev/null) || true
    strict=$(make_input "$cmd" "$REPO_ROOT" \
        | env "BASH_ENV=$RM_STRICT_AWK_DIR/strict-awk.bash" "$GUARD" 2>/dev/null) || true
    reason_plain=$(echo "$plain" | jq -r '.hookSpecificOutput.permissionDecisionReason // empty' 2>/dev/null)
    reason_strict=$(echo "$strict" | jq -r '.hookSpecificOutput.permissionDecisionReason // empty' 2>/dev/null)
    if [[ -n "$reason_strict" && "$reason_strict" == "$reason_plain" ]] && \
       echo "$reason_strict" | grep -qE "$pattern" && \
       ! echo "$reason_strict" | grep -q 'masker-failed'; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: $description"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: $description"
        echo -e "       Command: $cmd (cwd: $REPO_ROOT)"
        echo -e "       Expected: the same deny under an awk that refuses a newline in a -v value as under the real awk, reason matching /$pattern/"
        echo -e "       Got (real awk): $reason_plain"
        echo -e "       Got (strict awk): $reason_strict"
    fi
}
_assert_strict_awk_deny_reason "#16811: the issue's compound command gets the rm-scope verdict, not masker-failed, under an awk that refuses a newline in a -v value" \
    'cd /opt/vendor && { echo hi; } && rm -rf important' 'rm target outside repo scope.*: /opt/vendor/important$'
# The builtin list must still ARRIVE, now through the environment: a builtin
# that moves the shell between a linked cd and a function call leaves the
# directory unresolved, so the rm inside the call fails closed (#16365). An
# empty list reads pushd as an external command, keeps the cd link on /tmp/x
# and allows.
_assert_strict_awk_deny_reason "#16811: the builtin list still reaches the rm scan through the environment (pushd between a linked cd and a function call)" \
    'f() { rm -rf important; }; cd /tmp/x && pushd /opt/vendor && f' 'could not resolve'
rm -rf "$RM_STRICT_AWK_DIR"
unset RM_STRICT_AWK_DIR

# ---- #17023: an rm behind an assignment prefix is scored like its top-level
# ---- twin. extract_rm_targets() keyed the rm on the segment COMMAND WORD with
# ---- a test anchored at the start of the segment, and bash runs the command
# ---- that follows leading `NAME=value` words (`X=a printenv X` prints `a`), so
# ---- `X=a rm -rf /opt/some-vendor/important` was a real rm to which every
# ---- rm-scope check was blind. The scan now reads its command word past the
# ---- assignment words, on either side of `sudo` (bash runs `X=a sudo rm …` and
# ---- `sudo X=a rm …` alike), with skip_assign_words() -- the quote-aware
# ---- walker the cwd trackers already use -- so a value that carries a quoted
# ---- or escaped space ends the assignment word where bash ends it. Whatever
# ---- follows the prefix flows into the dispatch that was always there: an rm,
# ---- a cd and a function call are each judged exactly as their unprefixed twin
# ---- is. Measured on main @ 2189d569e, cwd = the linked managed worktree: every
# ---- DENY row below ALLOWED and every ALLOW row allowed.
RM17023_REPO=$(make_wt_repo_linked)
RM17023_WT="$RM17023_REPO/.loom/worktrees/issue-1"
# The issue's two rm rows, with the reason of their unprefixed controls.
assert_deny_reason_matches "rmScope default (#17023): X=a rm -rf \"\$HOME/.ssh\" denies unresolved-var (issue row 1)" \
    'X=a rm -rf "$HOME/.ssh"' 'is an unexpanded shell variable from the path root down' "$RM17023_WT"
assert_deny_reason_matches "rmScope default (#17023): X=a rm -rf outside-repo path denies (issue row 2)" \
    'X=a rm -rf /opt/some-vendor/important' 'rm target outside repo scope.*: /opt/some-vendor/important$' "$RM17023_WT"
assert_deny_reason_matches "rmScope default (#17023): the -f form behind an assignment prefix denies unresolved-var" \
    'X=a rm -f "$NOPE/.probe-receipt"' 'is an unexpanded shell variable from the path root down' "$RM17023_WT"
assert_deny_reason_matches "rmScope default (#17023): a quoted target behind an assignment prefix denies" \
    'X=a rm -rf "/opt/some-vendor/important"' 'rm target outside repo scope.*: /opt/some-vendor/important$' "$RM17023_WT"
# The assignment word ends where bash ends it: several assignment words, a
# quoted or escaped value with a space inside, and the append spelling.
assert_deny_reason_matches "rmScope default (#17023): two assignment words before the rm deny" \
    'A=1 B=2 rm -rf /opt/some-vendor/important' 'rm target outside repo scope.*: /opt/some-vendor/important$' "$RM17023_WT"
assert_deny_reason_matches "rmScope default (#17023): double-quoted value with a space before the rm denies" \
    'X="a b" rm -rf /opt/some-vendor/important' 'rm target outside repo scope.*: /opt/some-vendor/important$' "$RM17023_WT"
assert_deny_reason_matches "rmScope default (#17023): single-quoted value with a space before the rm denies" \
    "X='a b' rm -rf /opt/some-vendor/important" 'rm target outside repo scope.*: /opt/some-vendor/important$' "$RM17023_WT"
assert_deny_reason_matches "rmScope default (#17023): escaped space in the value before the rm denies" \
    'X=a\ b rm -rf /opt/some-vendor/important' 'rm target outside repo scope.*: /opt/some-vendor/important$' "$RM17023_WT"
assert_deny_reason_matches "rmScope default (#17023): X+=a append assignment before the rm denies" \
    'X+=a rm -rf /opt/some-vendor/important' 'rm target outside repo scope.*: /opt/some-vendor/important$' "$RM17023_WT"
# Position, and the two prefixes the scan already knew.
assert_deny_reason_matches "rmScope default (#17023): assignment prefix after ; denies" \
    'echo hi; X=a rm -rf /opt/some-vendor/important' 'rm target outside repo scope.*: /opt/some-vendor/important$' "$RM17023_WT"
assert_deny_reason_matches "rmScope default (#17023): assignment prefix after && denies" \
    'echo hi && X=a rm -rf /opt/some-vendor/important' 'rm target outside repo scope.*: /opt/some-vendor/important$' "$RM17023_WT"
assert_deny_reason_matches "rmScope default (#17023): X=a sudo rm … denies (assignment before sudo)" \
    'X=a sudo rm -rf /opt/some-vendor/important' 'rm target outside repo scope.*: /opt/some-vendor/important$' "$RM17023_WT"
assert_deny_reason_matches "rmScope default (#17023): sudo X=a rm … denies (assignment after sudo)" \
    'sudo X=a rm -rf /opt/some-vendor/important' 'rm target outside repo scope.*: /opt/some-vendor/important$' "$RM17023_WT"
assert_deny_reason_matches "rmScope default (#17023): ( X=a rm … ) subshell denies" \
    '( X=a rm -rf /opt/some-vendor/important )' 'rm target outside repo scope.*: /opt/some-vendor/important$' "$RM17023_WT"
assert_deny_reason_matches "rmScope default (#17023): { X=a rm …; } group denies" \
    '{ X=a rm -rf /opt/some-vendor/important; }' 'rm target outside repo scope.*: /opt/some-vendor/important$' "$RM17023_WT"
assert_deny_reason_matches "rmScope default (#17023): X=a rm as a function-body statement denies" \
    'probe() { X=a rm -rf /opt/some-vendor/important; }; probe' 'rm target outside repo scope.*: /opt/some-vendor/important$' "$RM17023_WT"
# The #8217 span pass runs the same scanner over an UNQUOTED heredoc body's
# live `$( … )` text, so the prefix is stepped over there too.
assert_deny_reason_matches "#17023: an rm behind an assignment prefix inside an UNQUOTED heredoc body's \$( ) span denies" \
    "cat > /tmp/loom-17023-$$.txt <<EOF
\$( X=a rm -rf /opt/some-vendor/important )
EOF" 'rm target outside repo scope.*: /opt/some-vendor/important$' "$RM17023_WT"
# The prefix hides nothing else from the scan either: a cd behind it moves the
# shell exactly as a bare cd does (the assignment is temporary, the builtin
# runs in this shell), and a function called behind it still runs its body's
# rm. Each is judged as its unprefixed twin (the #15221/#16191 rows above).
assert_deny_reason_matches "#17023: a cd behind an assignment prefix moves a later relative rm" \
    'X=a cd /usr && rm -rf local-note' '/usr/local-note$' "$RM17023_WT"
assert_deny_reason_matches "#17023: a function called behind an assignment prefix replays its body rm" \
    'probe() { rm -rf local-note; }; cd /usr && X=a probe' '/usr/local-note$' "$RM17023_WT"
# Controls (the issue's third criterion): the prefix does not narrow any allow.
# A prefixed command whose unprefixed twin is allowed still allows, and only
# the COMMAND WORD is read past the prefix -- an `rm` that is an argument of
# another command stays invisible to the scan.
assert_allow "rmScope default (#17023): X=a rm -f on a relative in-worktree file allows" \
    'X=a rm -f foo.txt' "$RM17023_WT"
assert_allow "rmScope default (#17023): X=a rm -rf on an in-worktree absolute path allows" \
    "X=a rm -rf $RM17023_WT/src/x" "$RM17023_WT"
assert_allow "rmScope default (#17023): X=a rm -rf on an ephemeral path allows" \
    'X=a rm -rf /tmp/x/foo.tsv' "$RM17023_WT"
assert_allow "rmScope default (#17023): X=a cd into an ephemeral directory keeps a later relative rm allowed" \
    'X=a cd /tmp && rm -rf local-note' "$RM17023_WT"
assert_allow_env "rmScope repo (#17023): X=a rm -rf on a same-command mktemp -d var still allows (#6520)" \
    "LOOM_RM_SCOPE=repo" 'D=$(mktemp -d); X=a rm -rf "$D"' "$RM17023_WT"
assert_allow "rmScope default (#17023): a prefixed function with an ephemeral body target allows" \
    'probe() { rm -rf /tmp/x/foo; }; cd /usr && X=a probe' "$RM17023_WT"
assert_allow "rmScope default (#17023): rm as an argument of a prefixed echo allows" \
    'X=a echo rm -rf /opt/some-vendor/important' "$RM17023_WT"
assert_allow "rmScope default (#17023): quoted prose carrying the prefixed rm allows" \
    'echo "X=a rm -rf /opt/some-vendor/important"' "$RM17023_WT"
assert_allow "rmScope default (#17023): an assignment on its own allows" \
    'X=a' "$RM17023_WT"
assert_allow "rmScope default (#17023): a prefixed command with no rm allows" \
    'X=a git status' "$RM17023_WT"
rm -rf "$RM17023_REPO"
unset RM17023_REPO RM17023_WT
echo ""

# =========================================================================

print_summary
