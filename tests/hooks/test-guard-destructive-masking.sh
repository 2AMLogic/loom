#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — masking.
#
# One slice of the former monolithic tests/hooks/test-guard-destructive.sh,
# split per #7741. Shared fixtures, assertions and catastrophic-phrase payloads
# live in tests/hooks/lib/guard-destructive-harness.sh.
#
# Usage: ./tests/hooks/test-guard-destructive-masking.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

echo -e "${YELLOW}--- ASK-tier heredoc-body masking for force-op / stash-scope (#5779) ---${NC}"
# =========================================================================
#
# COMMAND_ASK_SCAN (which parse_force_ops()'s force-op:detached/force-op:protected
# and the stash-scope:* checks both read) never had heredoc-body masking applied
# to it, unlike the catastrophic-tier gh-api-rawfield-body-literal-at check
# (#5181/#5198, tested above at line ~629). So a SINGLE-QUOTED heredoc body that
# merely QUOTES a force-op/stash phrase as inert prose (e.g. a report destined
# for a file, discussing the anti-pattern) tripped an ask exactly like a live
# invocation would -- an unanswerable stall in a headless run. Fixed by reusing
# the same tested mask_heredoc_bodies_selective() primitive to build
# COMMAND_ASK_SCAN, gated on literal '<<' presence.

# --- False positive fixed: a heredoc body destined for a plain file sink (not
# an interpreter) that merely quotes a force-op phrase stays allowed ----------
assert_allow "#5779: Allow a single-quoted heredoc body that merely QUOTES 'git reset --hard' as inert prose" \
    'cat > /tmp/report-5779-a.md <<'"'"'EOF'"'"'
Documentation example -- do NOT actually run this:
git reset --hard origin/main
EOF
echo done'

assert_allow "#5779: Allow a single-quoted heredoc body that merely QUOTES 'git push --force' (non-main) as inert prose" \
    'cat > /tmp/report-5779-b.md <<'"'"'EOF'"'"'
Documentation example -- do NOT actually run this:
git push --force origin feature/my-branch
EOF
echo done'

# --- stash-scope companion (#5754 follow-up, same root cause) ---------------
ST5779_REPO=$(make_wt_repo_linked)
assert_allow "#5779: Allow a single-quoted heredoc body that merely QUOTES 'git stash pop' as inert prose (main checkout)" \
    'cat > /tmp/report-5779-c.md <<'"'"'EOF'"'"'
Documentation example -- do NOT actually run this:
git stash pop
EOF
echo done' "$ST5779_REPO"

# --- Narrows, never widens: a REAL (non-heredoc) invocation must keep asking,
# both standalone and sitting in the same multi-line command as an unrelated
# heredoc (mirrors the #5181 "narrows, never widens" test at line ~645) ------
assert_ask "#5779: A live (non-heredoc) git reset --hard invocation still asks (regression guard)" \
    "git reset --hard HEAD~1"

assert_ask "#5779: A live (non-heredoc) git stash pop invocation still asks in main checkout (regression guard)" \
    "git stash pop" "$ST5779_REPO"

assert_ask "#5779: A real force-op invocation AFTER an unrelated heredoc in the same command still asks" \
    'cat > /tmp/report-5779-d.md <<'"'"'EOF'"'"'
just some unrelated prose
EOF
git reset --hard HEAD~1'

assert_ask "#5779: A real stash-pop invocation AFTER an unrelated heredoc in the same command still asks" \
    'cat > /tmp/report-5779-e.md <<'"'"'EOF'"'"'
just some unrelated prose
EOF
git stash pop' "$ST5779_REPO"

# --- Interpreter-fed heredoc: a force-op/stash phrase piped into a real
# interpreter is genuinely LIVE code and must still ask (mirrors the #5198
# interpreter-fed-heredoc tests at line ~666) --------------------------------
assert_ask "#5779: A live git reset --hard wrapped in 'bash <<EOF ... EOF' still asks (interpreter-fed heredoc)" \
    'bash <<'"'"'EOF'"'"'
git reset --hard HEAD~1
EOF'

assert_ask "#5779: A live git stash pop wrapped in 'bash <<EOF ... EOF' still asks (interpreter-fed heredoc)" \
    'bash <<'"'"'EOF'"'"'
git stash pop
EOF' "$ST5779_REPO"

# --- Unquoted delimiter + command substitution: the outer shell evaluates
# $(...)/backticks inside an UNQUOTED heredoc body while constructing it --
# genuinely live code -- even when the block's sink is an inert command like
# `cat`. heredoc_delim_at() must distinguish a quoted delimiter (<<'EOF',
# masked, inert) from a bare one (<<EOF / <<-EOF, left visible), or this
# reopens the exact class of bypass #5779 closed, just via $(...) instead of
# prose (security regression found in review of PR #5781, fixed by gating
# mask_heredoc_bodies_selective() on HEREDOC_DELIM_QUOTED).
#
# Both patterns below are the regex/substring ASK_PATTERNS + stash-scope
# scans (which read COMMAND_ASK_SCAN as plain text and so are directly what
# this masking fix protects); force-op patterns like `git reset --hard` are
# deliberately NOT used here -- those are recognized by parse_force_ops'
# command-word SEGMENT tokenizer, which requires the segment's first token to
# be exactly `git` and so never matches a `$(git ...)` prefix regardless of
# masking (a separate, pre-existing tokenizer limitation, out of scope for
# this heredoc-masking fix). ---------------------------------------------
assert_ask "#5781: An unquoted <<EOF heredoc body containing a live \$( git clean -fd) substitution still asks" \
    'cat > /tmp/report-5781-a.md <<EOF
$( git clean -fd)
EOF'

assert_ask "#5781: An unquoted <<-EOF heredoc body containing a live \$( git clean -fd) substitution still asks" \
    'cat > /tmp/report-5781-b.md <<-EOF
$( git clean -fd)
EOF'

assert_ask "#5781: An unquoted <<EOF heredoc body containing a live \$(git stash pop ) substitution still asks (main checkout)" \
    'cat > /tmp/report-5781-c.md <<EOF
$(git stash pop )
EOF' "$ST5779_REPO"

assert_ask "#5781: An unquoted <<-EOF heredoc body containing a live \$(git stash pop ) substitution still asks (main checkout)" \
    'cat > /tmp/report-5781-d.md <<-EOF
$(git stash pop )
EOF' "$ST5779_REPO"

echo ""

# =========================================================================
echo -e "${YELLOW}--- UNQUOTED-delimiter cat-heredoc body masking (#6056) ---${NC}"
# =========================================================================
#
# #5779/#5781 left every UNQUOTED-delimiter heredoc body (`cat <<EOF`) visible
# to COMMAND_ASK_SCAN, because the outer shell expands $(...)/backticks inside
# such a body. Correct as a default, but too strict for the routine Judge idiom
#   gh pr comment N --body "$(cat <<EOF ... EOF)"
# whose prose merely QUOTES a force-op as coaching for a human reviewer: both
# occurrences logged in #6056 were "Changes Requested - Merge Conflict" comments
# that force-op:protected asked on, stalling a headless run with nobody to
# answer. mask_unquoted_cat_heredoc_bodies() masks that body ONLY when the cat
# capture is confined to a text-data flag value AND the body is proven free of
# `$(` / unescaped-backtick expansion (a bare $VAR parameter expansion is text,
# not execution, so it does NOT disqualify -- both real occurrences carried a
# `sha=$VERDICT_SHA` trailer).

# --- False positive fixed (the #6056 reproduction) --------------------------
assert_allow "#6056: Allow gh pr comment --body unquoted-delimiter heredoc quoting a force-op as prose" \
    'gh pr comment 6056 --body "$(cat <<EOF
Changes Requested - Merge Conflict

Please rebase and force-push:
git reset --hard origin/main
EOF
)"'

# Exact real-world shape: markdown fenced code block (escaped backticks) plus a
# $VERDICT_SHA parameter expansion in the trailer. Both logged occurrences
# carried exactly these two features, so a "no $ and no backtick at all" rule
# (as used by the guard-loom-workflow.sh sibling fix) would not have fixed them.
assert_allow "#6056: Allow the real Judge merge-conflict comment shape (escaped fences + \$VAR trailer)" \
    'VERDICT_SHA="aa2c1b0"
gh pr comment 6056 --body "$(cat <<EOF
Please rebase and resolve:
\`\`\`bash
git rebase origin/main
git reset --hard origin/main
\`\`\`

<!-- loom:verdict-sha sha=$VERDICT_SHA verdict=changes-requested -->
EOF
)" && gh pr edit 6056 --add-label "loom:changes-requested"'

# The `<<-` tab-stripping unquoted variant gets the same treatment.
assert_allow "#6056: Allow the unquoted <<- tab-stripping variant of the same shape" \
    'gh pr comment 6056 --body "$(cat <<-EOF
Please avoid running this:
git reset --hard origin/main
EOF
)"'

# `gh api -f body=` field syntax is in the same confinement allowlist.
assert_allow "#6056: Allow gh api -f body= unquoted-delimiter heredoc quoting a force-op as prose" \
    'gh api repos/o/r/issues/1/comments -f body="$(cat <<EOF
Do not run this here:
git reset --hard origin/main
EOF
)"'

# Escaped backticks are literal text and do NOT disqualify the body, so a
# markdown inline-code span quoting an ask-phrase is masked like any prose.
assert_allow "#6056: Allow a body whose only backticks are backslash-ESCAPED (markdown inline code)" \
    'gh pr comment 6056 --body "$(cat <<EOF
Do not run \`git clean -fd\` in prose:
git reset --hard origin/main
EOF
)"'

# --- Narrows, never widens: content-gated, not delimiter-gated --------------
# A body that ACTUALLY contains a live $(...) command substitution stays fully
# visible and still asks, even though it is captured into --body. This is what
# proves the relaxation cannot smuggle a real invocation through a "prose" body.
# (These use ASK_PATTERNS phrases rather than a force-op: parse_force_ops
# requires a segment whose FIRST token is `git`, so it never matches a
# `$(git ...)` prefix regardless of masking -- the same tokenizer limitation
# the #5781 tests above call out.)
assert_ask "#6056: An unquoted --body heredoc whose body contains a live \$( git clean -fd) still asks" \
    'gh pr comment 6056 --body "$(cat <<EOF
prose $( git clean -fd) more
EOF
)"'

assert_ask "#6056: An unquoted --body heredoc whose body contains a live backtick substitution still asks" \
    'gh pr comment 6056 --body "$(cat <<EOF
prose `git clean -fd` more
EOF
)"'

# An ESCAPED backslash does not swallow the backtick that follows it, so this
# backtick is live and the body must stay visible.
assert_ask "#6056: A backtick preceded by an ESCAPED backslash is live and still asks" \
    'gh pr comment 6056 --body "$(cat <<EOF
ends with a backslash \\`git clean -fd` more
EOF
)"'

# --- Confinement proof is required: unconfined unquoted heredocs unchanged --
assert_ask "#6056: An unquoted cat-heredoc piped into bash still asks (no text-data-flag capture)" \
    'cat <<EOF | bash
git reset --hard origin/main
EOF'

assert_ask "#6056: An unquoted cat-heredoc redirected to a file still asks (no text-data-flag capture)" \
    'cat > /tmp/report-6056-a.md <<EOF
git reset --hard origin/main
EOF'

assert_ask "#6056: An unquoted heredoc captured by eval (not a text-data flag) still asks" \
    'eval "$(cat <<EOF
git reset --hard origin/main
EOF
)"'

# --- Regression guards: real invocations keep asking ------------------------
assert_ask "#6056: A live (non-heredoc) git reset --hard origin/main still asks" \
    "git reset --hard origin/main"

assert_ask "#6056: A real force-op AFTER a masked --body heredoc in the same command still asks" \
    'gh pr comment 6056 --body "$(cat <<EOF
just some unrelated prose
EOF
)" && git reset --hard origin/main'

echo ""

# =========================================================================
echo -e "${YELLOW}--- #7355: printenv.*SECRET/TOKEN/KEY ask-tier false positives ---${NC}"
# =========================================================================
#
# STATUS (#7795): the substring BACKSTOP this section was written for
# (PRINTENV_ASK_PATTERNS + its dedicated COMMAND_ASK_SCAN_PRINTENV scan copy)
# was RETIRED by the ask-tier sizing pass — 11 hits in 30 days of
# `.loom/logs/guard-decisions.log`, 11 of them false positives and none a live
# invocation. The precise, segment-parsed `printenv_ask_reason()` check
# (#6245) survives and still asks on every real `printenv <CREDENTIAL>`
# invocation, so the "must still ask" assertions below are unchanged and are
# now the load-bearing coverage for this class. The retired backstop's own
# unique shape (the phrase quoted in a variable that is later read) is
# asserted as an ALLOW below, with the tier rationale inline.
#
# The historical narrative below is kept because it explains WHY the copies it
# describes existed; the copies themselves are gone.
#
# Guard-decision telemetry (#3898) found the printenv.*(SECRET|TOKEN|KEY)
# ASK_PATTERNS entries false-asking on two DISTINCT non-live shapes:
#
#   1. A heredoc captured via a PLAIN VARIABLE ASSIGNMENT (unquoted delimiter,
#      `REPORT=$(cat <<EOF ... EOF)`) was not covered by
#      mask_unquoted_cat_heredoc_bodies()'s capre allowlist -- that allowlist
#      only recognized capture into a fixed set of text-data FLAGS
#      (-m/--body/--title/etc.), never a bare shell variable. Fixed by
#      widening capre to also admit a `NAME=` capture immediately before the
#      `$(`/backtick opener.
#   2. A jq/grep/rg command whose own QUOTED filter/pattern argument merely
#      CONTAINS the word "printenv" (with SECRET/TOKEN/KEY elsewhere in the
#      same argument) false-asked because COMMAND_ASK_SCAN deliberately never
#      gets grep/rg/jq positional-argument masking -- it also feeds
#      SQL_DDL_PATTERN below, which intentionally still scans a
#      `grep '<pattern>' file` argument for a live DDL phrase, so masking
#      COMMAND_ASK_SCAN itself would silently blind that check. Fixed by
#      giving the three printenv patterns their OWN further-masked scan copy
#      (COMMAND_ASK_SCAN_PRINTENV), mirroring how COMMAND_CLOUD_ASK_SCAN is
#      already branched off COMMAND_ASK_SCAN for the toggleable cloud-ask
#      tier (#6002) -- never fed back into COMMAND_ASK_SCAN itself, so
#      SQL_DDL_PATTERN keeps reading the fully unmasked copy.
#
# Note: a BARE `grep '<pattern>' file` / `jq '<filter>' file` (no pipe, no
# other shell metacharacter) is unconditionally admitted by the read-only
# fast path (fastpath_builtin_admits()) BEFORE any ASK_PATTERNS scan ever
# runs, regardless of this fix -- see the #5263 fast-path section above. The
# false positives here reproduce with a REAL jq filter's own internal `|`
# (jq's pipe operator, which fastpath_structural_ok() rejects unconditionally
# and not quote-aware) or a genuinely piped/chained grep/rg, matching the
# actual occurrence shapes logged in #3898 -- not the artificially-bare form
# that was already fast-pathed before this fix and is untouched by it.

# --- False positive #1 fixed: heredoc body via plain variable assignment ---
assert_allow "#7355: Allow unquoted-delimiter heredoc captured by a PLAIN VARIABLE assignment quoting 'printenv SECRET' as past-fix prose" \
    'REPORT=$(cat <<EOF
Past fix: this issue was previously resolved by running printenv SECRET_KEY to check for leaks.
EOF
)
echo "$REPORT"'

assert_allow "#7355: Allow the same plain-variable-assignment heredoc shape mentioning printenv TOKEN" \
    'REPORT=$(cat <<EOF
The regression test replays a printenv TOKEN invocation from the incident log.
EOF
)
echo "$REPORT"'

assert_allow "#7355: Allow the same plain-variable-assignment heredoc shape mentioning printenv KEY" \
    'REPORT=$(cat <<EOF
Root cause: an old script ran printenv KEY_NAME directly in CI.
EOF
)
echo "$REPORT"'

# --- Regression check: quoted-delimiter heredoc (already masked before this
#     fix, via mask_heredoc_bodies_selective()) stays unaffected -----------
assert_allow "#7355 regression: a QUOTED-delimiter heredoc plain-variable-assignment capturing the same prose was already masked before this fix" \
    'REPORT=$(cat <<'"'"'EOF'"'"'
Past fix: this issue was previously resolved by running printenv SECRET_KEY to check for leaks.
EOF
)
echo "$REPORT"'

# --- False positive #2 fixed: jq/grep/rg quoted argument merely mentions
#     "printenv" (plus SECRET/TOKEN/KEY elsewhere in the same argument) ----
assert_allow "#7355: Allow a jq filter (internal pipe disqualifies the read-only fast path) whose quoted string argument mentions 'printenv TOKEN_VALUE' as data, no live printenv call" \
    "jq -c 'select(.title | contains(\"ran printenv TOKEN_VALUE previously\"))' guard-decisions.log"

assert_allow "#7355: Allow a chained (non-fast-pathed) grep whose quoted pattern mentions 'printenv SECRET_KEY' as prose, no live printenv call" \
    "grep -n 'run printenv SECRET_KEY to check' guard-decisions.log | grep foo | head"

assert_allow "#7355: Allow a chained (non-fast-pathed) rg whose quoted pattern mentions 'printenv KEY_NAME' as prose, no live printenv call" \
    "rg 'via printenv KEY_NAME earlier' guard-decisions.log | grep foo | head"

# --- Regression guard: SQL_DDL_PATTERN (also fed by COMMAND_ASK_SCAN) must
#     still fire, UNCHANGED, on a real grep '<DDL phrase>' file -- proving
#     this fix did NOT widen positional masking onto COMMAND_ASK_SCAN itself
#     (which would silently blind this check, the exact regression the
#     COMMAND_ASK_SCAN_PRINTENV branch-off is designed to avoid) -----------
assert_deny "#7355 regression: a real DDL grep (declines the fast path via a second pipe) still denies via SQL_DDL_PATTERN, unaffected by the printenv masking fix" \
    "sqlite3 schema.db '$_HD_DDL' | grep foo | head"
assert_deny_env "#7355 regression: a real DDL grep with the read-only fast path disabled still denies via SQL_DDL_PATTERN" \
    "LOOM_GUARD_READONLY_FASTPATH=0" "sqlite3 schema.db '$_HD_DDL'"

# --- Regression guard: a genuine LIVE printenv invocation still asks -------
assert_ask "#7355 regression: a live (non-heredoc, non-quoted-argument) 'printenv SECRET_KEY' invocation still asks" \
    "printenv SECRET_KEY"
assert_ask "#7355 regression: a live 'printenv' invocation of a TOKEN-named variable still asks" \
    "printenv MY_TOKEN"
assert_ask "#7355 regression: a live 'printenv' invocation of a KEY-named variable still asks" \
    "printenv API_KEY"

# --- TIER CHANGE (#7795): the "phrase quoted in a variable that is read
#     later" shape is no longer gated -------------------------------------
#
# History: #6207 made this shape fail CLOSED. mask_catastrophic_var_assignment()'s
# call site feeding COMMAND_ASK_SCAN_PRINTENV was not passing the true original
# $COMMAND as its second argument, so the "is $NAME read elsewhere in the
# command" branch could never fire for the printenv backstop, and a
# printenv-secret assignment that IS live-read via eval was masked and silently
# allowed. #6207 fixed the argument; #7795 retired the backstop the fix served.
#
# Why that is the right call rather than a hole:
#   * The heuristic cannot distinguish `eval "$NOTE"` (executes) from
#     `printf '%s' "$NOTE"` (does not). Every one of the 11 logged hits in
#     2026-08-18..09-16 was the SECOND shape — Guide/Champion digest builders
#     whose variables quote issue TITLES containing the phrase (#6245's own
#     title is one of them) and print them back out.
#   * The gated operation is a credential READ, not a destruction: the worst
#     case is a secret in a local transcript, recoverable by rotation.
#   * It was never a boundary — `echo $GITHUB_TOKEN`, `env | grep TOKEN` and
#     any interpreter one-liner print the same value and were never scanned.
#   * Headless (this fleet's primary mode) the ask protected nothing; it
#     stalled the role tick that tripped it.
# A LIVE `printenv <CREDENTIAL>` invocation still asks — see the assertions
# immediately above, which are unchanged.
assert_allow "#7795: a NOTE var quoting 'printenv SECRET_KEY' read via eval no longer asks (backstop retired; 11/11 logged hits were inert prose)" \
    'NOTE="ran printenv SECRET_KEY earlier"
eval "$NOTE"'
assert_allow "#7795: a NOTE var quoting a printenv TOKEN phrase read via eval no longer asks (backstop retired)" \
    'NOTE="ran printenv MY_TOKEN earlier"
eval "$NOTE"'

# --- #7795 regression: the exact FALSE-POSITIVE shape that convicted the
#     backstop — a digest builder whose variable quotes an ISSUE TITLE
#     containing the phrase, printed back out (never eval'd) ---------------
assert_allow "#7795: a digest variable quoting an issue title that mentions 'printenv SECRET/TOKEN/KEY', printed back out, no longer asks (the 11/11 logged false-positive shape)" \
    'HELD="- **#6290**: fix: name-allowlist printenv SECRET/TOKEN/KEY ask pattern to stop LOOM_TOKEN_NAME false positive"
printf "%s\n" "$HELD"'

echo ""

# =========================================================================
echo -e "${YELLOW}--- #7970: NAME= heredoc-capture masking needs a \$NAME/\${NAME} read check ---${NC}"
# =========================================================================
#
# #7355 widened mask_unquoted_cat_heredoc_bodies()'s capre allowlist to admit
# a plain shell-variable-assignment capture (`R=$(cat <<EOF ... EOF)`) on the
# reasoning that a capture into a variable is as confined as a capture into a
# flag value. True of the capture itself, but unlike a flag value the
# VARIABLE can be re-read later in the SAME command and RE-PARSED as shell
# code (`eval "$R"`, `sh -c "$R"`, `"$R" | bash`) -- and nothing checked for
# that. This closes exactly that gap: when condition 2 matched via the NAME=
# alternative, _heredoc_var_reparsed() now fails closed against the TRUE
# original command whenever the variable is fed to one of those re-parsing
# consumers. Deliberately narrower than mask_catastrophic_var_assignment()'s
# own blanket "$NAME appears anywhere" check -- see that function's mirror,
# _heredoc_var_reparsed(), for why: a blanket check would re-open the #7355
# false positive the tests directly above this section exist to lock in
# (every one of them reads the captured variable via `echo`/`printf`, never
# via a re-parsing consumer).

ST7970_PHRASE='git reset --hard origin/main'

# --- Genuinely dead capture (never read at all) stays masked/allowed -------
assert_allow "#7970: a NAME= heredoc capture that is NEVER read afterward stays masked (allow)" \
    "R=\$(cat <<EOF
$ST7970_PHRASE
EOF
)
echo done"

# --- Display-only read (the #7355 shape) stays masked/allowed --------------
assert_allow "#7970: a NAME= heredoc capture read only via 'echo \"\$NAME\"' (display, not re-parsed) stays masked (allow) -- must not regress #7355" \
    "R=\$(cat <<EOF
$ST7970_PHRASE
EOF
)
echo \"\$R\""

assert_allow "#7970: same shape read via 'printf' (display, not re-parsed) stays masked (allow)" \
    "R=\$(cat <<EOF
$ST7970_PHRASE
EOF
)
printf '%s\n' \"\$R\""

# --- The gap itself: a capture later RE-PARSED as shell code must NOT be
#     masked -- COMMAND_ASK_SCAN needs to see the phrase and ask ------------
assert_ask "#7970: a NAME= heredoc capture later fed to 'eval \"\$NAME\"' is NOT masked -- still asks (the reported gap)" \
    "R=\$(cat <<EOF
$ST7970_PHRASE
EOF
)
eval \"\$R\""

assert_ask "#7970: a NAME= heredoc capture later fed to 'sh -c \"\$NAME\"' is NOT masked -- still asks" \
    "R=\$(cat <<EOF
$ST7970_PHRASE
EOF
)
sh -c \"\$R\""

assert_ask "#7970: a NAME= heredoc capture later piped to bash ('\$NAME | bash') is NOT masked -- still asks" \
    "R=\$(cat <<EOF
$ST7970_PHRASE
EOF
)
echo \"\$R\" | bash"

assert_ask "#7970: the \${NAME} brace form fed to 'eval' is NOT masked -- still asks" \
    "R=\$(cat <<EOF
$ST7970_PHRASE
EOF
)
eval \"\${R}\""

# --- Catastrophic tier is untouched: mask_unquoted_cat_heredoc_bodies() only
#     feeds COMMAND_ASK_SCAN, never the catastrophic-tier scan, so a
#     catastrophic phrase in the SAME shape denies regardless of this fix ---
assert_deny "#7970: the equivalent catastrophic-tier phrase (aws s3 rb) fed to 'eval \"\$NAME\"' still denies, unaffected by the ask-tier fix" \
    "R=\$(cat <<EOF
${_S3RB_CAT}
EOF
)
eval \"\$R\""

# --- Flag-value branch (#6056's original shape) is untouched: a flag value
#     can never be eval'd, so it needs no read check and stays masked -------
assert_allow "#7970: the sibling flag-value capture ('gh pr comment --body \"\$(cat <<EOF...)\"') is UNCHANGED -- no read check applies, stays masked" \
    "gh pr comment 123 --body \"\$(cat <<EOF
$ST7970_PHRASE
EOF
)\""

echo ""

# =========================================================================
echo -e "${YELLOW}--- #7970 x #8003: unquoted-heredoc expansion x NAME= capture read check ---${NC}"
# =========================================================================
#
# #8003 (merged as 5b62d478) reworked how an UNQUOTED heredoc delimiter is
# handled: the shell expands such a body BEFORE the sink reads a byte of it,
# and a BACKSLASH is the only suppressor that survives inside a heredoc body
# -- quote characters carry no quoting meaning there, which is why
# im_hd_expand() is deliberately quote-blind. This PR's condition-2b read
# check (_heredoc_var_reparsed()) lives in the sibling ask-tier masking path,
# and the two had never been exercised TOGETHER. These assertions pin that
# intersection: a #7355-shaped variable-capture heredoc whose body ALSO
# carries expansion syntax, later re-parsed via `eval`.
#
# Differential re-run against `main` INCLUDING #8003 and #7978: every case
# below is ALLOW->ASK or unchanged. No ASK->ALLOW anywhere -- the change is
# monotone toward fail-closed.

# The one case the intersection actually MOVES: the body's only substitution
# is BACKSLASH-escaped, so it is inert per #8003's backslash rule and
# _heredoc_body_expansion_free() lets condition 4 pass -- the capture IS
# masked, so before this PR the later `eval` was a silent ALLOW.
assert_ask "#7970x#8003: unquoted-delimiter capture whose body's only subst is backslash-escaped (inert per #8003), fed to 'eval', is NOT masked -- asks (ALLOW on main)" \
    "R=\$(cat <<EOF
$ST7970_PHRASE
literal \\\$(date)
EOF
)
eval \"\$R\""

# ...and the SAME body read only for DISPLAY stays masked -- the #7355 ALLOW
# this fix must not reopen, now confirmed against the #8003 expansion path.
assert_allow "#7970x#8003: the same backslash-inert body read only via 'echo \"\$NAME\"' stays masked (allow) -- #7355 not reopened" \
    "R=\$(cat <<EOF
$ST7970_PHRASE
literal \\\$(date)
EOF
)
echo \"\$R\""

# A body carrying a LIVE substitution is not expansion-free, so condition 4
# already refuses to mask it and it asked before this PR too. Pinned so that a
# later widening of _heredoc_body_expansion_free() cannot turn this shape into
# an ALLOW without a test noticing.
assert_ask "#7970x#8003: unquoted-delimiter capture whose body carries a LIVE \$( ) substitution, fed to 'eval', asks" \
    "R=\$(cat <<EOF
$ST7970_PHRASE
generated \$(date)
EOF
)
eval \"\$R\""

# #8003's quote-blindness finding: a substitution wrapped in SINGLE quotes
# inside a heredoc body is still live, so the body is still not inert.
assert_ask "#7970x#8003: same shape with the substitution wrapped in single quotes (quote-blind per #8003) still asks" \
    "R=\$(cat <<EOF
$ST7970_PHRASE
marker '\$(date)' here
EOF
)
eval \"\$R\""

# `<<-EOF` tab-stripping form of the same intersection.
assert_ask "#7970x#8003: the <<-EOF dash form of the capture-plus-substitution shape fed to 'eval' asks" \
    "R=\$(cat <<-EOF
	$ST7970_PHRASE
	generated \$(date)
	EOF
)
eval \"\$R\""

echo ""

# =========================================================================
echo -e "${YELLOW}--- #8156: the QUOTED-delimiter sibling of the #7970 capture read check ---${NC}"
# =========================================================================
#
# #7970/PR #8019 gave mask_unquoted_cat_heredoc_bodies()'s NAME= capture
# branch a `$NAME`/`${NAME}` re-parse check, so an UNQUOTED-delimiter capture
# later fed to `eval`/`sh -c`/a pipe into a shell is no longer masked. Its
# sibling mask_heredoc_bodies_selective() -- which owns the QUOTED-delimiter
# heredocs (`<<'EOF'`, `<<"EOF"`) -- had no equivalent check, so the SAME
# capture-then-re-parse shape stayed a silent ALLOW through the other, and
# more idiomatic, delimiter spelling:
#
#     R=$(cat <<'EOF'
#     git reset --hard origin/main
#     EOF
#     )
#     eval "$R"
#
# A quoted delimiter makes the BODY literal -- which is the entire reason
# that function may mask it -- but says NOTHING about the captured VARIABLE:
# `eval "$R"` re-parses that text as shell code exactly as it does in the
# unquoted case. #8156 gates the quoted-delimiter masking branch on the same
# _heredoc_var_reparsed() primitive, against the same TRUE original command
# buffer (#6068's rule), with the same deliberate narrowness (a DISPLAY-only
# read does not count -- #7355's intended ALLOW is exactly that shape).
#
# These assertions are the quoted-delimiter mirror of the two blocks directly
# above, plus the `<<"EOF"` double-quoted-delimiter form.

ST8156_PHRASE='git reset --hard origin/main'

# --- Genuinely dead capture (never read at all) stays masked/allowed -------
assert_allow "#8156: a quoted-delimiter NAME= capture that is NEVER read afterward stays masked (allow)" \
    "R=\$(cat <<'EOF'
$ST8156_PHRASE
EOF
)
echo done"

# --- Display-only reads (the #7355 shape) stay masked/allowed -------------
assert_allow "#8156: a quoted-delimiter NAME= capture read only via 'echo \"\$NAME\"' (display, not re-parsed) stays masked (allow)" \
    "R=\$(cat <<'EOF'
$ST8156_PHRASE
EOF
)
echo \"\$R\""

assert_allow "#8156: the same quoted-delimiter shape read via 'printf' (display, not re-parsed) stays masked (allow)" \
    "R=\$(cat <<'EOF'
$ST8156_PHRASE
EOF
)
printf '%s\n' \"\$R\""

assert_allow "#8156: a <<\"EOF\" (double-quoted delimiter) capture read only via 'echo' stays masked (allow)" \
    "R=\$(cat <<\"EOF\"
$ST8156_PHRASE
EOF
)
echo \"\$R\""

# --- A DIFFERENT variable being eval'd must not disqualify this capture ----
assert_allow "#8156: a quoted-delimiter capture stays masked when the eval'd variable is a DIFFERENT name (no blanket 'eval appears anywhere' test)" \
    "R=\$(cat <<'EOF'
$ST8156_PHRASE
EOF
)
eval \"\$OTHER\""

# --- The gap itself: a quoted-delimiter capture later RE-PARSED as shell
#     code must NOT be masked -- COMMAND_ASK_SCAN sees the phrase and asks ---
assert_ask "#8156: a <<'EOF' capture later fed to 'eval \"\$NAME\"' is NOT masked -- asks (silent ALLOW before this fix)" \
    "R=\$(cat <<'EOF'
$ST8156_PHRASE
EOF
)
eval \"\$R\""

assert_ask "#8156: the <<\"EOF\" double-quoted-delimiter form fed to 'eval \"\$NAME\"' is NOT masked -- asks (silent ALLOW before this fix)" \
    "R=\$(cat <<\"EOF\"
$ST8156_PHRASE
EOF
)
eval \"\$R\""

assert_ask "#8156: a <<'EOF' capture later fed to 'sh -c \"\$NAME\"' is NOT masked -- asks" \
    "R=\$(cat <<'EOF'
$ST8156_PHRASE
EOF
)
sh -c \"\$R\""

assert_ask "#8156: a <<'EOF' capture later piped to bash ('\$NAME | bash') is NOT masked -- asks" \
    "R=\$(cat <<'EOF'
$ST8156_PHRASE
EOF
)
echo \"\$R\" | bash"

assert_ask "#8156: the \${NAME} brace form of a <<'EOF' capture fed to 'eval' is NOT masked -- asks" \
    "R=\$(cat <<'EOF'
$ST8156_PHRASE
EOF
)
eval \"\${R}\""

assert_ask "#8156: the quoted-delimiter capture fed to 'source \"\$NAME\"' is NOT masked -- asks" \
    "R=\$(cat <<'EOF'
$ST8156_PHRASE
EOF
)
source \"\$R\""

# --- `<<-'EOF'` tab-stripping form of the same shape -----------------------
assert_ask "#8156: the <<-'EOF' dash form of the quoted-delimiter capture fed to 'eval' asks" \
    "R=\$(cat <<-'EOF'
	$ST8156_PHRASE
	EOF
)
eval \"\$R\""

assert_allow "#8156: the <<-'EOF' dash form read only via 'echo' stays masked (allow)" \
    "R=\$(cat <<-'EOF'
	$ST8156_PHRASE
	EOF
)
echo \"\$R\""

# --- A quoted body is inert REGARDLESS of what expansion syntax it spells
#     (the quoted-delimiter mirror of the #7970x#8003 intersection): the body
#     is masked either way, so only the read check decides ask vs allow ------
assert_ask "#8156x#8003: quoted-delimiter capture whose body ALSO spells a \$( ) substitution (inert under a quoted delimiter), fed to 'eval', asks" \
    "R=\$(cat <<'EOF'
$ST8156_PHRASE
generated \$(date)
EOF
)
eval \"\$R\""

assert_allow "#8156x#8003: the same body read only via 'echo \"\$NAME\"' stays masked (allow) -- #7355/#5779 not reopened" \
    "R=\$(cat <<'EOF'
$ST8156_PHRASE
generated \$(date)
EOF
)
echo \"\$R\""

# --- Flag-value branch is untouched: a flag value can never be eval'd, so it
#     needs no read check and keeps masking (the #5181/#6056 fixes) ---------
assert_allow "#8156: the quoted-delimiter flag-value capture ('gh pr comment --body \"\$(cat <<'EOF'...)\"') is UNCHANGED -- stays masked" \
    "gh pr comment 123 --body \"\$(cat <<'EOF'
$ST8156_PHRASE
EOF
)\""

# --- #5779's own plain file-sink shape (no capture at all) is untouched ----
assert_allow "#8156: a quoted heredoc body written to a FILE sink (no capture, no re-parse) stays masked (allow) -- #5779 not reopened" \
    "cat > /tmp/report-8156-a.md <<'EOF'
Never run $ST8156_PHRASE from a worktree.
EOF"

assert_allow "#8156: a quoted heredoc body written to a file sink stays masked even when an UNRELATED eval appears later in the same command" \
    "cat > /tmp/report-8156-b.md <<'EOF'
Never run $ST8156_PHRASE from a worktree.
EOF
eval \"\$SOMETHING_ELSE\""

# --- The interpreter carve-out is a DIFFERENT mechanism and is untouched ---
assert_ask "#8156: the interpreter carve-out is unchanged -- a live phrase inside 'bash <<'EOF' ... EOF' still asks" \
    "bash <<'EOF'
$ST8156_PHRASE
EOF"

# --- Catastrophic tier is unaffected: it calls mask_heredoc_bodies_
#     selective() WITHOUT the true original, so `orig` is "" there and its
#     behavior is bit-for-bit what it was ------------------------------------
assert_deny "#8156: the equivalent catastrophic-tier phrase (aws s3 rb) in a <<'EOF' capture fed to 'eval' still denies" \
    "R=\$(cat <<'EOF'
${_S3RB_CAT}
EOF
)
eval \"\$R\""

echo ""

# =========================================================================
echo -e "${YELLOW}--- #6252: COMMAND_NO_COMMENT quote-awareness (ADR-0016 sed test matrix) ---${NC}"
# =========================================================================
#
# ADR-0016 (docs/adr/0016-write-target-confinement-approach.md, "Sed /
# argument-position false positive") root-caused a live, previously
# unreported unsound false-negative: COMMAND_NO_COMMENT's `#`-comment
# stripper was quote-UNAWARE, so a `#` inside ANY whitespace-preceded quoted
# write-idiom argument (a sed script, a `--body`/`-m` prose string, a PR/
# issue reference like `#958`) truncated COMMAND_ASK_SCAN at that point —
# and COMMAND_ASK_SCAN is also extract_write_targets()'s input for the
# worktree-write-confinement DENY (WRITE_TARGETS). The real write target,
# sitting textually AFTER the quoted `#`, silently vanished from the scan,
# producing a silent ALLOW where #4178/#4921 require a DENY.
#
# Fixture: a DEDICATED linked-worktree fixture (make_wt_repo_linked(), the
# same helper the #4921 section above uses) -- NOT a reuse of WT_LINKED_DIR/
# WT_REPO_LINKED, which are already `rm -rf`'d earlier in this file (see the
# cleanup right after the #4933/#5363 cd-tracking section). A cwd pointed at
# a since-deleted directory makes the guard's own git/worktree detection
# silently no-op, which would make every assertion below pass VACUOUSLY
# (looking like a real DENY check while actually never exercising the
# write-confinement path at all) -- so this section gets its own live
# fixture instead.
WT6252_REPO=$(make_wt_repo_linked)
WT6252_DIR="$WT6252_REPO/.loom/worktrees/issue-1"
#
# Cases 1-2 below are the ADR's own two confirmed repros; case 3 proves the
# fix is not sed-specific (a `#` in an UNRELATED quoted argument, followed by
# a write through a DIFFERENT idiom, still gets scanned); case 4 is the
# "must not over-deny" control; case 5 is the ASK/DDL tier's own pre-existing
# regression floor, unaffected by the quote-awareness fix.

# 1. Exact live repro from ADR-0016 / issue #6252: `$SP` is a same-command
#    unresolved variable (no assignment anywhere in the command), so the
#    correct outcome is the ordinary #4921 fail-closed DENY, naming the real
#    write target ('$SP/file.md') -- NEVER a sed-script fragment like
#    "958/' $SP/file.md" (the pre-fix truncated-scan symptom), and NEVER a
#    silent ALLOW (the pre-fix unsound-bypass symptom).
assert_deny_reason_matches "write-confinement (#6252 case 1): sed -i script with a quoted '#958' no longer truncates the scan before the real \$SP write target" \
    "sed -i '' 's/x/y #958/' \$SP/file.md" \
    '\$SP/file\.md' "$WT6252_DIR"

# 2. The exact originally-reported repro cited in ADR-0016 (a sed script
#    replacing prose that itself contains a `#`-issue-reference).
assert_deny_reason_matches "write-confinement (#6252 case 2): ADR-0016's originally-reported sed repro denies, naming the real \$SP write target" \
    "sed -i '' 's/**Blocked by 3a** (per-block em-export/**Blocked by #958** (3a: per-block em-export/' \$SP/issue-3b.md" \
    '\$SP/issue-3b\.md' "$WT6252_DIR"

# 3. A `#` inside an UNRELATED quoted argument (a gh --body value, not part
#    of the write idiom at all), followed LATER in the same command by a
#    write through a DIFFERENT idiom -- proves the fix is not sed-specific,
#    per ADR-0016's own required case 3.
assert_deny_reason_matches "write-confinement (#6252 case 3): quoted '#123' in an unrelated --body value does not swallow a later '>' write target" \
    'gh pr comment 1 --body "notes #123" && echo hi > $SP/f.md' \
    '\$SP/f\.md' "$WT6252_DIR"

# 3b-3e. The same "unrelated quoted #, write happens through a different
# idiom" shape repeated across every other idiom sharing COMMAND_ASK_SCAN
# (the #6252 audit item) -- each one silently ALLOWed pre-fix (verified
# directly against origin/main @ 06df09c8) and now denies, naming the real
# target, not a fragment of the quoted text preceding the `#`.
assert_deny_reason_matches "write-confinement (#6252 audit): '>' redirect target survives a preceding quoted '#123' argument" \
    "echo 'note #123' > \$SP/file.md" \
    '\$SP/file\.md' "$WT6252_DIR"
assert_deny_reason_matches "write-confinement (#6252 audit): '>>' redirect target survives a preceding quoted '#123' argument" \
    "echo 'note #123' >> \$SP/file.md" \
    '\$SP/file\.md' "$WT6252_DIR"
assert_deny_reason_matches "write-confinement (#6252 audit): 'tee' target survives an unrelated preceding quoted '#123' argument" \
    "printf '%s' 'note #123' | tee \$SP/out.txt" \
    '\$SP/out\.txt' "$WT6252_DIR"
assert_deny_reason_matches "write-confinement (#6252 audit): 'cp' destination survives a '#123'-bearing quoted SOURCE argument" \
    "cp 'notes #123.md' \$SP/dest.md" \
    '\$SP/dest\.md' "$WT6252_DIR"
assert_deny_reason_matches "write-confinement (#6252 audit): 'mv' destination survives a '#123'-bearing quoted SOURCE argument" \
    "mv 'todo #123.md' \$SP/dest.md" \
    '\$SP/dest\.md' "$WT6252_DIR"

# 4. Control (ADR-0016 case 4): a literal, non-main-checkout `#`-containing
#    sed write must still ALLOW -- the fix must not turn every `#`-bearing
#    sed command into a deny.
assert_allow "write-confinement (#6252 case 4): sed -i script with a quoted '#z' on a /tmp target still allows" \
    "sed -i '' 's/x/y #z/' /tmp/loom-test-$$-6252-scratch.md" "$WT6252_DIR"

# 5. Control (ADR-0016 case 5): a genuine end-of-line shell comment with no
#    attached write idiom is unaffected -- regression guard on the ASK/DDL
#    tier's existing, correctly-scoped comment-stripping behavior (mirrors
#    the #3553 coverage above, kept here as an #6252-tagged case for
#    traceability to the ADR's own test matrix).
assert_allow "write-confinement (#6252 case 5): a genuine trailing comment with no write idiom is unaffected" \
    "echo hi # this really is a comment" "$WT6252_DIR"

rm -rf "$WT6252_REPO"

echo ""

# =========================================================================
echo -e "${YELLOW}--- #16892: mask_comment() backslash-escape awareness ---${NC}"
# =========================================================================
#
# mask_comment() (COMMAND_NO_COMMENT, the head of the COMMAND_ASK_SCAN chain
# the write-confinement DENY reads) toggled its quote state on every bare
# quote byte and saw a word boundary before every `#` that followed
# whitespace. An UNQUOTED `\'` / `\"` opened a span bash never opens, and
# `\ ` stayed a boundary although bash had made the space literal, so the
# walker sat UNQUOTED at a `#` bash does not read as a comment start and
# stripped to the end of the line -- taking the cp destination with it. The
# mirror image: `\'` left the walker INSIDE a quote it never should have
# opened, a real comment survived, and a command that writes nothing was
# denied.
#
# Fixture: the issue's -- make_wt_repo_linked(), cwd = the linked
# `.loom-managed` worktree, @MAIN@ = the main checkout. Every expected
# verdict below was read off REAL bash run from that worktree first (does
# @MAIN@/b appear?), then off the pre-fix guard at 39bf516d3: the
# "(... before)" note on a row is what that guard returned for it.
#
# NOTHING HERE EXECUTES. Each row is a TEMPLATE: single-quoted literal test
# data with @MAIN@ standing in for the fixture path.

C16892_MAIN=$(make_wt_repo_linked)
C16892_DIR="$C16892_MAIN/.loom/worktrees/issue-1"
C16892_MAIN_RE=$(printf '%s' "$C16892_MAIN" | sed 's/[][\.*^$+?(){}|/]/\\&/g')

# c16892 <template> -- the command with @MAIN@ replaced by the fixture path.
c16892() {
    local t="$1"
    printf '%s' "${t//@MAIN@/$C16892_MAIN}"
}

# c16892_deny_names <description> <template> -- from the worktree cwd the
# command is DENIED and the reason names the target:
#   write to '<main>/b' resolves to the main repository checkout
c16892_deny_names() {
    local c
    c=$(c16892 "$2")
    assert_deny_reason_matches "$1" "$c" \
        "write to '$C16892_MAIN_RE/b' resolves to the main repository checkout" "$C16892_DIR"
}

# c16892_allow <description> <template> -- from the worktree cwd the command
# is allowed (exit 0, no decision).
c16892_allow() {
    local c
    c=$(c16892 "$2")
    assert_allow "$1" "$c" "$C16892_DIR"
}

# --- (a) The issue's three ALLOW rows. Real bash writes @MAIN@/b in each;
#     the over-strip had removed everything after the `#` --------------------
c16892_deny_names "write-confinement (#16892 row 1): an escaped space is literal, so the # after it is mid-word; the cp after it denies and names the target (ALLOWED before)" \
    'echo ok\ # ; cp /tmp/a @MAIN@/b'
c16892_deny_names "write-confinement (#16892 row 2): an escaped double quote inside \"...\" closes nothing; the cp after the real closer denies and names the target (ALLOWED before)" \
    'echo "a\" # x" ; cp /tmp/a @MAIN@/b'
c16892_deny_names "write-confinement (#16892 row 3): an escaped single quote opens nothing, so the # is inside a quoted span; the cp after it denies and names the target (ALLOWED before)" \
    'echo a\'"'"'`x'"'"' # y'"'"'` ; cp /tmp/a @MAIN@/b'

# --- (b) The issue's mirror image: bash drops the comment, so nothing runs.
#     This one is DENY -> ALLOW, the direction the differential sweep exists
#     for -------------------------------------------------------------------------
c16892_allow "write-confinement (#16892 row 4): an escaped single quote opens nothing, the # IS a comment and the cp never runs -> allow (DENIED before)" \
    'echo it\'"'"'s done # ; cp /tmp/a @MAIN@/b'

# --- (c) The issue's control row ------------------------------------------------
c16892_deny_names "write-confinement (#16892 control): two escaped double quotes inside \"...\" keep the span open to its real closer; the cp denies and names the target (unchanged)" \
    'echo "say \"hi\"" ; cp /tmp/a @MAIN@/b'

# --- (d) The same shapes ahead of the other write idioms that read the same
#     working copy. Each writes @MAIN@/b under real bash -------------------
c16892_deny_names "write-confinement (#16892): escaped space before #, then mv -> deny, target named (ALLOWED before)" \
    'echo ok\ # ; mv /tmp/a @MAIN@/b'
c16892_deny_names "write-confinement (#16892): escaped space before #, then a > redirect -> deny, target named (ALLOWED before)" \
    'echo ok\ # ; echo hi > @MAIN@/b'
c16892_deny_names "write-confinement (#16892): escaped space before #, then tee -> deny, target named (ALLOWED before)" \
    'echo ok\ # ; echo hi | tee @MAIN@/b'
c16892_deny_names "write-confinement (#16892): escaped double quote before #, then mkdir -> deny, target named (ALLOWED before)" \
    'echo "a\" # x" ; mkdir @MAIN@/b'
c16892_deny_names "write-confinement (#16892): escaped double quote before #, joined with && to the cp -> deny, target named (ALLOWED before)" \
    'echo "a\" # x" && cp /tmp/a @MAIN@/b'
c16892_deny_names "write-confinement (#16892): escaped single quote before #, then tee -> deny, target named (ALLOWED before)" \
    'echo a\'"'"'`x'"'"' # y'"'"'` ; tee @MAIN@/b'
# A TAB a backslash made literal is the same case as the escaped space.
c16892_deny_names "write-confinement (#16892): an escaped TAB is literal, so the # after it is mid-word; the cp denies and names the target (ALLOWED before)" \
    $'echo a\\\t# x ; cp /tmp/a @MAIN@/b'
# An escaped # is data wherever it stands: bash never starts a comment at
# `\#`. Denied before as well -- the walker already required whitespace in
# front of the `#` -- so this row pins, it does not flip.
c16892_deny_names "write-confinement (#16892): an escaped # is data; the cp after it denies and names the target (unchanged)" \
    'echo \# x ; cp /tmp/a @MAIN@/b'

# --- (e) A backslash-newline pair is a line continuation. bash deletes both,
#     so what precedes the next byte is what preceded the BACKSLASH: the
#     walker must not treat the next physical line as a new logical line --
#     and must not treat it as glued when a space came before the backslash --
c16892_deny_names "write-confinement (#16892): echo a\\<newline># ... is ONE word (a#), not a comment; the cp denies and names the target (ALLOWED before)" \
    'echo a\
# x ; cp /tmp/a @MAIN@/b'
c16892_allow "write-confinement (#16892): echo a \\ + newline + # ... is a comment once the continuation is deleted -> allow (unchanged)" \
    'echo a \
# x ; cp /tmp/a @MAIN@/b'

# --- (f) Inside single quotes a backslash is an ordinary byte: it must not
#     consume the quote that really closes the span -----------------------------
c16892_allow "write-confinement (#16892): 'a\\' closes at its quote, so the # that follows IS a comment -> allow (unchanged)" \
    'echo '"'"'a\'"'"' # x ; cp /tmp/a @MAIN@/b'
c16892_deny_names "write-confinement (#16892): 'a\\' closes at its quote; the cp after it denies and names the target (unchanged)" \
    'echo '"'"'a\'"'"' ; cp /tmp/a @MAIN@/b'

# --- (g) Backslash parity inside \"...\": \"a\\\\\" is one literal backslash,
#     so the NEXT quote is the real closer --------------------------------------
c16892_allow "write-confinement (#16892): \"a\\\\\" ends at its quote, so the # that follows IS a comment -> allow (unchanged)" \
    'echo "a\\" # x ; cp /tmp/a @MAIN@/b'
c16892_deny_names "write-confinement (#16892): \"a\\\\\" ends at its quote; the cp after it denies and names the target (unchanged)" \
    'echo "a\\" ; cp /tmp/a @MAIN@/b'
# Odd run outside quotes: a\\\ + space is a literal backslash and an escaped
# space, still one word, so the # is mid-word.
c16892_deny_names "write-confinement (#16892): a\\\\\\ + space keeps the word going; the # after it is mid-word and the cp denies, target named (ALLOWED before)" \
    'echo a\\\ # ; cp /tmp/a @MAIN@/b'
# Even run: a\\ + space is a literal backslash, then a REAL word boundary.
c16892_allow "write-confinement (#16892): a\\\\ + space is a word boundary, so the # starts a comment -> allow (unchanged)" \
    'echo a\\ # ; cp /tmp/a @MAIN@/b'

# --- (h) Row 4 through double quotes: the escaped quote keeps the span open
#     to its real closer, and the # after THAT closer is a real comment ------
c16892_allow "write-confinement (#16892): \"a\\\" b\" closes at its real quote and the # after it is a comment -> allow (DENIED before)" \
    'echo "a\" b" # ; cp /tmp/a @MAIN@/b'
c16892_deny_names "write-confinement (#16892): \"a\\\" b\" closes at its real quote; the cp after it denies and names the target (unchanged)" \
    'echo "a\" b" ; cp /tmp/a @MAIN@/b'

# --- (i) The ASK tier reads the same working copy, so the fix reaches it too.
#     A force op that exists only inside a real comment no longer asks, and
#     a live one after an escaped quote asks -- also one the over-strip had
#     eaten --------------------------------------------------------------------
c16892_allow "ask-tier (#16892): a force op inside a real comment after an escaped single quote -> allow (ASKED before)" \
    'echo it\'"'"'s done # ; git push --force origin feature/x'
assert_ask "ask-tier (#16892): a LIVE force op after a double-quoted span that carries an escaped quote asks (ALLOWED before: the over-strip ate the force op)" \
    "$(c16892 'echo "a\" # x" ; git push --force origin feature/x')" "$C16892_DIR"
assert_ask "ask-tier (#16892 control): a LIVE force op after an escaped single quote still asks (unchanged)" \
    "$(c16892 'echo it\'"'"'s done ; git push --force origin feature/x')" "$C16892_DIR"

rm -rf "$C16892_MAIN"

echo ""

# =========================================================================
echo -e "${YELLOW}--- #16910: mask_comment() heredoc-body awareness ---${NC}"
# =========================================================================
#
# mask_comment() (COMMAND_NO_COMMENT, the head of the COMMAND_ASK_SCAN chain
# the write-confinement DENY reads) walked a heredoc BODY as shell code: a
# quote byte in the body, which bash never parses, opened or closed a span,
# and the walker reached a later line in the wrong quote state. With an odd
# number of quotes in the body it sat UNQUOTED at a `#` inside a later
# double-quoted argument and stripped to the end of the line -- taking the
# cp destination with it. The mirror image: with the other parity the walker
# stayed INSIDE a quote, a real comment survived, and a command that writes
# nothing was denied.
#
# Fixture: the issue's -- make_wt_repo_linked(), cwd = the linked
# `.loom-managed` worktree, @MAIN@ = the main checkout. Every expected
# verdict below was read off REAL bash run from that worktree first (does
# @MAIN@/b appear?), then off the pre-fix guard at 217a5d5d2: the
# "(... before)" note on a row is what that guard returned for it.
#
# NOTHING HERE EXECUTES. Each row is a TEMPLATE: single-quoted literal test
# data with @MAIN@ standing in for the fixture path.

C16910_MAIN=$(make_wt_repo_linked)
C16910_DIR="$C16910_MAIN/.loom/worktrees/issue-1"
C16910_MAIN_RE=$(printf '%s' "$C16910_MAIN" | sed 's/[][\.*^$+?(){}|/]/\\&/g')

# c16910 <template> -- the command with @MAIN@ replaced by the fixture path.
c16910() {
    local t="$1"
    printf '%s' "${t//@MAIN@/$C16910_MAIN}"
}

# c16910_deny_names <description> <template> -- from the worktree cwd the
# command is DENIED and the reason names the target:
#   write to '<main>/b' resolves to the main repository checkout
c16910_deny_names() {
    local c
    c=$(c16910 "$2")
    assert_deny_reason_matches "$1" "$c" \
        "write to '$C16910_MAIN_RE/b' resolves to the main repository checkout" "$C16910_DIR"
}

# c16910_allow <description> <template> -- from the worktree cwd the command
# is allowed (exit 0, no decision).
c16910_allow() {
    local c
    c=$(c16910 "$2")
    assert_allow "$1" "$c" "$C16910_DIR"
}

# c16910_ask <description> <template> -- from the worktree cwd the command asks.
c16910_ask() {
    local c
    c=$(c16910 "$2")
    assert_ask "$1" "$c" "$C16910_DIR"
}

# --- (a) The issue's reproduction. Real bash writes @MAIN@/b in both; the
#     body's one quote had left the walker unquoted at the `#`, and the
#     over-strip removed everything after it --------------------------------
c16910_deny_names "write-confinement (#16910 repro): one quote in a <<EOF body; the cp after a quoted '#' on a later line denies and names the target (ALLOWED before)" \
    'cat <<EOF
a "b
EOF
echo "x # y" ; cp /tmp/a @MAIN@/b'
c16910_deny_names "write-confinement (#16910 repro): the same with a quoted delimiter <<'EOF' -> deny, target named (ALLOWED before)" \
    'cat <<'"'"'EOF'"'"'
a "b
EOF
echo "x # y" ; cp /tmp/a @MAIN@/b'

# --- (b) The issue's control: a body with no quote never moved the walker --
c16910_deny_names "write-confinement (#16910 control): a balanced body; the cp denies and names the target (unchanged)" \
    'cat <<EOF
a b
EOF
echo "x # y" ; cp /tmp/a @MAIN@/b'

# --- (c) The issue's mirror image: the # IS a comment, bash drops the rest
#     of the line and nothing is written. DENY -> ALLOW, the direction the
#     differential sweep exists for ---------------------------------------------
c16910_allow "write-confinement (#16910 twin 1): one quote in the body, then a real comment before the cp -> allow (DENIED before)" \
    'cat <<EOF
a "b
EOF
echo hi # ; cp /tmp/a @MAIN@/b'
c16910_allow "write-confinement (#16910 twin 2): one quote in the body, then a real comment after a double-quoted word -> allow (DENIED before)" \
    'cat <<EOF
a "b
EOF
echo "x" # ; cp /tmp/a @MAIN@/b'
c16910_allow "write-confinement (#16910 twin 3): a single quote in the body leaves the walker inside a quote at the comment -> allow (DENIED before)" \
    'cat <<EOF
a '"'"'b
EOF
echo hi # ; cp /tmp/a @MAIN@/b'
c16910_allow "write-confinement (#16910 twin 4): twin 1 with a quoted delimiter -> allow (DENIED before)" \
    'cat <<'"'"'EOF'"'"'
a "b
EOF
echo hi # ; cp /tmp/a @MAIN@/b'

# --- (d) The same shape ahead of the other write idioms and opener forms
#     that read the same working copy. Each writes @MAIN@/b under real bash ---
c16910_deny_names "write-confinement (#16910): <<-EOF with a tab-indented delimiter line -> deny, target named (ALLOWED before)" \
    $'cat <<-EOF\na "b\n\tEOF\necho "x # y" ; cp /tmp/a @MAIN@/b'
c16910_deny_names "write-confinement (#16910): then a > redirect -> deny, target named (ALLOWED before)" \
    'cat <<EOF
a "b
EOF
echo "x # y" ; echo hi > @MAIN@/b'
c16910_deny_names "write-confinement (#16910): then tee -> deny, target named (ALLOWED before)" \
    'cat <<EOF
a "b
EOF
echo "x # y" ; echo hi | tee @MAIN@/b'
c16910_deny_names "write-confinement (#16910): then mkdir -> deny, target named (ALLOWED before)" \
    'cat <<EOF
a "b
EOF
echo "x # y" ; mkdir @MAIN@/b'
c16910_deny_names "write-confinement (#16910): && joins the cp to the quoted argument -> deny, target named (ALLOWED before)" \
    'cat <<EOF
a "b
EOF
echo "x # y" && cp /tmp/a @MAIN@/b'
c16910_deny_names "write-confinement (#16910): three quotes in the body, still an odd number -> deny, target named (ALLOWED before)" \
    'cat <<EOF
a "b"c"
EOF
echo "x # y" ; cp /tmp/a @MAIN@/b'
# bash starts the body on the next line whatever else that line ends with
# (measured: `|`, `;`, `then`, `(`, an open `$(`), so the reset does too.
c16910_deny_names "write-confinement (#16910): the opener line ends in a pipe -> deny, target named (ALLOWED before)" \
    'cat <<EOF |
tr a-z A-Z
a "b
EOF
echo "x # y" ; cp /tmp/a @MAIN@/b'
c16910_deny_names "write-confinement (#16910): the opener sits in a subshell on an open paren -> deny, target named (ALLOWED before)" \
    '( cat <<EOF
a "b
EOF
echo "x # y" ; cp /tmp/a @MAIN@/b
)'
c16910_deny_names "write-confinement (#16910): the opener sits in an unquoted \$(...) capture -> deny, target named (ALLOWED before)" \
    'X=$(cat <<EOF
a "b
EOF
)
echo "x # y" ; cp /tmp/a @MAIN@/b'
# A heredoc written INSIDE a quoted-delimiter body is text: the outer body
# is the one bash reads, and it ends at OUTER.
c16910_deny_names "write-confinement (#16910): a heredoc quoted inside a <<'OUTER' body is data; the cp after OUTER denies, target named (ALLOWED before)" \
    'cat <<'"'"'OUTER'"'"'
cat <<EOF
a "b
EOF
OUTER
echo "x # y" ; cp /tmp/a @MAIN@/b'

# --- (e) The ASK tier reads the same working copy, so the fix reaches it
#     too: a force op the over-strip had eaten asks again, and one that
#     exists only inside the real comment no longer does --------------------
c16910_ask "ask-tier (#16910): a LIVE force op after a quoted '#' on a line after the body asks (ALLOWED before: the over-strip ate it)" \
    'cat <<EOF
a "b
EOF
echo "x # y" ; git push --force origin feature/x'
c16910_allow "ask-tier (#16910): a force op that exists only inside a real comment after the body -> allow (ASKED before)" \
    'cat <<EOF
a "b
EOF
echo hi # ; git push --force origin feature/x'
# Two heredocs opened on one line are read one after the other; the quote in
# the second body counts the same way.
c16910_ask "ask-tier (#16910): two heredocs on the opener line, the quote in the second body; a live force op after them asks (ALLOWED before)" \
    'cat <<A <<B
x
A
a "b
B
echo "x # y" ; git push --force origin feature/x'
# A backslash-newline inside an UNQUOTED-delimiter body is joined, so
# `joined\` + `END` is the one body line `joinedEND` and does NOT close the
# heredoc (Judge round 4). The real comment after the true closer must not ask.
c16910_allow "ask-tier (#16910): <<END body with a backslash-continued line making 'joinedEND'; the force op is only in the later comment -> allow" \
    'cat <<END
"
joined\
END
"
END
echo finished # ; git push --force origin feature/x'
c16910_allow "ask-tier (#16910): <<-END, same continued-line body -> allow" \
    'cat <<-END
"
joined\
END
"
END
echo finished # ; git push --force origin feature/x'
# Control: a QUOTED delimiter reads the body raw, so the `END` line really
# closes it, the `"` after it opens a quote in the outer shell and the live
# force op that follows is still seen (asks).
c16910_ask "ask-tier (#16910 control): <<'END' reads backslashes literally; the first END closes, the force op after it asks" \
    'cat <<'"'"'END'"'"'
joined\
END
echo "x # y" ; git push --force origin feature/x
END'

# --- (f) Pins: shapes the fix must leave exactly as they were ---------------
# An interpreter-fed body is still walked as code, so a comment line in it is
# still stripped and does not ask.
c16910_allow "ask-tier (#16910 pin): a # comment line inside a 'bash <<EOF' body is still stripped -> no ask (unchanged)" \
    'bash <<'"'"'EOF'"'"'
# git push --force origin feature/x
EOF'
# A heredoc that never closes takes every line after it: bash runs nothing,
# so there is nothing to hide and nothing to deny.
c16910_allow "write-confinement (#16910 pin): an unterminated heredoc; nothing after it runs -> allow (unchanged)" \
    'cat <<EOF
a "b
echo "x # y" ; cp /tmp/a @MAIN@/b'
c16910_allow "write-confinement (#16910 pin): two heredocs, the second unterminated; nothing after it runs -> allow (unchanged)" \
    'cat <<A <<B
x
A
a "b
echo "x # y" ; cp /tmp/a @MAIN@/b'
c16910_allow "write-confinement (#16910 pin): the delimiter line is indented with spaces, so the heredoc never closes -> allow (unchanged)" \
    'cat <<EOF
a "b
  EOF
echo "x # y" ; cp /tmp/a @MAIN@/b'
# A `<<` inside a double-quoted string opens nothing. bash reads the next
# line as code, where the quote swallows the rest: a comment for bash, and
# one for the walker too as long as no body is presumed there.
c16910_allow "write-confinement (#16910 pin): '<<EOF' inside a double-quoted string is not an opener; the walker keeps threading -> allow (unchanged)" \
    'echo "see <<EOF"
a "b
EOF
echo "x # y" ; cp /tmp/a @MAIN@/b'
# Neither is a herestring or an arithmetic shift.
c16910_deny_names "write-confinement (#16910 pin): '<<<EOF' is a herestring, not a heredoc; the cp denies, target named (unchanged)" \
    $'cat <<<EOF\necho "x # y" ; cp /tmp/a @MAIN@/b'
c16910_allow "write-confinement (#16910 pin): '<< 3' is an arithmetic shift, not an opener -> allow (unchanged)" \
    'echo $((1 << 3))
a "b
3
echo "x # y" ; cp /tmp/a @MAIN@/b'
# A backslash-newline joins the opener line to the next one, so the body
# does not start there: bash keeps the quote open across what follows and
# drops the rest as a comment.
c16910_allow "write-confinement (#16910 pin): a backslash-continued opener line; the walker keeps threading -> allow (unchanged)" \
    'cat <<EOF \
a "b
EOF
echo "x # y" ; cp /tmp/a @MAIN@/b'

# Judge round 1: a delimiter that merely PREFIXES a body line is not the close.
# `END` ends nothing for `<<'"'"'END-DOC'"'"'`; bash reads through `END-DOC`, so the
# force op after the real comment is inert (the pre-fix walker ASKED).
c16910_allow "ask-tier (#16910): quoted delimiter END-DOC is not closed by a body line END; force op in the trailing comment -> allow" \
    'cat <<'"'"'END-DOC'"'"'
first "line
END
last "line
END-DOC
printf '"'"'done\n'"'"' # ; git push --force origin feature/example'
# A shift operand (`<< width`) inside `$(( ))` is no opener (pre-fix: ASK).
c16910_allow "ask-tier (#16910): '<< width' inside \$(( )) is an arithmetic shift, not an opener; force op in the trailing comment -> allow" \
    'width=1
value=$((1 << width))
printf '"'"'%s\n'"'"' '"'"'first line
width
last line'"'"' # ; git push --force origin feature/example'

# Judge round 2. Each shape below was measured against real bash 5.2.21: the
# deny rows write the main checkout, the allow rows write nothing. A refused
# opener must mean "no reset", never an early one.
# 1. Arithmetic / subscript context: nested parens, a quoted "))", multi-line.
c16910_deny_names "write-confinement (#16910 r2): nested parens inside \$(( )) keep '<<' a shift -> deny, target named" \
    'width=1
sh -c : $(( (1 + (2)) << width ))
printf '"'"'%s\n'"'"' "first line
width
last line" ; echo "x # y" ; cp /tmp/src @MAIN@/b'
c16910_deny_names "write-confinement (#16910 r2): a quoted \"))\" does not cancel an open \$(( -> deny, target named" \
    'width=1
sh -c : "))" $((1 << width))
printf '"'"'%s\n'"'"' "first line
width
last line" ; echo "x # y" ; cp /tmp/src @MAIN@/b'
c16910_deny_names "write-confinement (#16910 r2): '<<' inside an array subscript is a shift -> deny, target named" \
    'arr=(a b c); width=1
sh -c : ${arr[1 << width ]}
printf '"'"'%s\n'"'"' "first line
width
last line" ; echo "x # y" ; cp /tmp/src @MAIN@/b'
c16910_allow "write-confinement (#16910 r2): nested parens in value=\$(( )) -> allow (DENIED by round 1)" \
    'width=1
value=$(( (1 + (2)) << width ))
printf '"'"'%s\n'"'"' '"'"'first line
width
last line'"'"' # ; cp /tmp/src @MAIN@/b4'
c16910_allow "write-confinement (#16910 r2): multi-line \$(( ... << ... )) -> allow (DENIED by round 1)" \
    'width=1
value=$((
1 << width
))
printf '"'"'%s\n'"'"' '"'"'first line
width
last line'"'"' # ; cp /tmp/src @MAIN@/b5'
# 2. A backslash-escaped `\<<` is a literal `<` plus a redirect, not an opener.
c16910_deny_names "write-confinement (#16910 r2): backslash-escaped '<<' is no heredoc -> deny, target named" \
    'touch EOF
sh -c : \<<EOF
printf '"'"'%s\n'"'"' "first line
EOF
last line" ; echo "x # y" ; cp /tmp/src @MAIN@/b'
c16910_allow "write-confinement (#16910 r2): echo with backslash-escaped '<<' is no heredoc -> allow (DENIED by round 1)" \
    'touch EOF
echo \<<EOF
printf '"'"'%s\n'"'"' '"'"'first line
EOF
last line'"'"' # ; cp /tmp/src @MAIN@/b6'
# 3. Two heredocs on one opener line where the first has an unparsed delimiter.
c16910_deny_names "write-confinement (#16910 r2): <<'END-DOC' <<EOF on one line -> deny, target named" \
    'sh -c : <<'"'"'END-DOC'"'"' <<EOF
first "body
EOF
still in END-DOC
END-DOC
second "body
EOF
echo "x # y" ; cp /tmp/src @MAIN@/b'
c16910_allow "ask-tier (#16910 r2): <<'END-DOC' <<EOF, force op only in a trailing comment -> allow" \
    'cat <<'"'"'END-DOC'"'"' <<EOF
first "body
EOF
still in END-DOC
END-DOC
second "body
EOF
printf '"'"'done\n'"'"' # ; git push --force origin feature/example'

# Bash queues both redirections before reading either body. B in the first
# body is ordinary text, even when the redirections span two physical lines.
c16910_second='<<"B"
"
B
"
A
text
B
echo done # ; cp /tmp/src @MAIN@/b'
c16910_allow "two heredocs on one line ignore the second delimiter inside the first body" \
    'cat <<"A" '"$c16910_second"
c16910_allow "two heredocs separated by a continued newline keep their body order" \
    'cat <<"A" \
    '"$c16910_second"
c16910_allow "two heredocs separated by a multiline quoted argument keep their body order" \
    '<<"A" NOTE="first
last" cat '"$c16910_second"
c16910_allow "an unsupported first delimiter invalidates the whole continued group" \
    'cat <<"A-B" \
    <<"B"
"
B
"
A-B
text
B
echo done # ; cp /tmp/src @MAIN@/b'

# An inner newline starts only the inner body. OUT in that body is text,
# while the outer redirection stays pending through the substitution.
c16910_allow "a command substitution reads its own heredoc before the outer one" \
    ': <<OUT $(cat <<IN
"
OUT
IN
)
"
OUT
printf "%s\n" done # ; git reset --hard'
c16910_allow "nested command substitutions keep each heredoc queue separate" \
    ': <<OUT $( ( : <<MID $(cat <<IN
"
MID
OUT
IN
)
"
MID
) )
"
OUT
printf "%s\n" done # ; git reset --hard'
c16910_allow "a process substitution reads its own heredoc before the outer one" \
    ': <<OUT <(cat <<IN
"
OUT
IN
)
"
OUT
printf "%s\n" done # ; git reset --hard'
c16910_allow "an inner newline without a heredoc leaves the outer body pending" \
    ': <<OUT $(printf "%s\n" first
:
)
"
OUT
printf "%s\n" done # ; git reset --hard'

# The shift operand also occurs in a quoted argument. It must have no
# bearing on where that argument ends or where its trailing comment starts.
c16910_array_tail='
printf "%s\n" "first line
width
last line" # ; git reset --hard'
c16910_allow "a shift in a multiline array expansion leaves a trailing comment inert" \
    'arr=(a b c); width=1
: ${arr[1
    << width ]}'"$c16910_array_tail"
c16910_allow "a shift in a multiline array assignment leaves a trailing comment inert" \
    'width=1
arr[1
    << width ]=c'"$c16910_array_tail"
c16910_allow "an input redirection before a multiline array assignment preserves the subscript" \
    'width=1
</dev/null arr[1
    << width ]=c'"$c16910_array_tail"
c16910_allow "an input redirection after a multiline array assignment preserves the subscript" \
    'width=1
arr[1
    << width ]=c </dev/null'"$c16910_array_tail"
c16910_allow "multiple prefix redirections with quoted or separated operands preserve the assignment" \
    'width=1
3< "/dev/null" < /dev/null arr[1
    << width ]=c'"$c16910_array_tail"
c16910_allow "a shift in a multiline compound array assignment leaves a trailing comment inert" \
    'width=1
arr=([1
    << width ]=c)'"$c16910_array_tail"

# Only a backslash in shell text can continue the opener. A literal open
# bracket in an earlier printf argument likewise has no effect on this cat.
c16910_body='
one "quote
END
echo done # ; cp /tmp/src @MAIN@/b'
c16910_allow "a comment on the opener line permits the heredoc body to start" \
    'cat <<END # note'"$c16910_body"
c16910_allow "a trailing backslash in an opener-line comment permits the body to start" \
    'cat <<END # note \'"$c16910_body"
c16910_allow "a literal unmatched bracket in a previous command permits the body to start" \
    'printf "%s\n" word[
cat <<END'"$c16910_body"
c16910_allow "a literal bracket before a continuation permits a heredoc on the next line" \
    'printf "%s\n" word[ \
    <<END'"$c16910_body"

# A `<<` inside a parameter expansion is text, and a case pattern's `)` does
# not end the command substitution that holds it (Judge round 4).
c16910_sq="'"
c16910_allow "a shift-like default inside a parameter expansion is not a heredoc" \
    "label=\${label:-<<missing>>}
printf ${c16910_sq}%s\n${c16910_sq} \"\$label\" ${c16910_sq}first
missing
last${c16910_sq}$c16910_array_tail"
c16910_case_body="
        printf ${c16910_sq}%s\n${c16910_sq} ${c16910_sq}first
END
last${c16910_sq}
        ;;
esac
)
END
printf ${c16910_sq}%s\n${c16910_sq} done$c16910_array_tail"
c16910_allow "a case pattern without an opening parenthesis keeps the outer heredoc pending" \
    ": <<END \$(case x in
    x)$c16910_case_body"
c16910_allow "a case pattern with an opening parenthesis keeps the outer heredoc pending" \
    ": <<END \$(case x in
    (x)$c16910_case_body"
c16910_allow "a brace inside a substitution in a parameter default keeps the outer expansion open" \
    "label=\${label:-\$(printf %s {})<<missing>>}
printf ${c16910_sq}%s\n${c16910_sq} \"\$label\" ${c16910_sq}first
missing
last${c16910_sq}$c16910_array_tail"
c16910_allow "a heredoc inside a substitution used as a parameter default is a heredoc" \
    "message=\${message:-\$(cat <<${c16910_sq}END${c16910_sq}
The screen is 24\" wide.
END
)}
printf ${c16910_sq}%s\n${c16910_sq} \"\$message\"$c16910_array_tail"
c16910_allow "a case after then keeps the outer heredoc pending" \
    ": <<END \$(if true; then case x in
    x)$c16910_case_body
fi)"
c16910_allow "a case after then on its own line keeps the outer heredoc pending" \
    ": <<END \$(if true; then
    case x in
    x)$c16910_case_body"

rm -rf "$C16910_MAIN"

echo ""

# =========================================================================
echo -e "${YELLOW}--- #6394: catastrophic-tier whole-line #-comment masking ---${NC}"
# =========================================================================
#
# Guard-Decision Telemetry Review finding (#3898 standing policy): the raw
# ALWAYS_BLOCK_PATTERNS substring scan hard-denied a plain `#`-prefixed shell
# comment that merely QUOTES a catastrophic-tier phrase for documentation/
# forensic purposes, single-line or (unlike a bare single-command `echo`,
# which the #3687 read-only fast path already admits) multi-line too, since
# comments were never masked before reaching this scan. Distinct from #6068
# (the sibling echo/printf-positional-arg gap, covered in its own PR) — this
# section covers ONLY the `#`-comment case, mask_catastrophic_comment_lines()'s
# own new masking pass.
#
# Case 1-2 are the issue's own two repro cases (now fixed); case 3-5 are the
# safety-floor regression guards proving the fix is WHOLE-LINE-ONLY, quote-
# aware, and heredoc-conservative — a real catastrophic invocation must
# still deny in every one of these adjacent shapes.

# 1. Exact repro: a single-line whole-line `#`-comment quoting a
#    catastrophic-tier phrase now allows.
assert_allow "#6394 case 1: single-line whole-line '#'-comment quoting 'aws s3 rb' allows" \
    "# aws s3 rb mentioned here only, single line comment"

# 2. Exact repro: the SAME comment as one line among several (mixed with
#    real, unrelated read-only lines) now allows — the multi-line shape the
#    #3687 read-only fast path does not reach.
assert_allow "#6394 case 2: multi-line command with a whole-line '#'-comment quoting 'aws s3 rb' among real lines allows" \
    "$(printf 'echo hello\n# aws s3 rb mentioned here only, single line comment\necho world')"

# 2b. Same shape for the sibling 'docker system prune' catastrophic pattern,
#     and for a leading-whitespace-indented comment line.
assert_allow "#6394 case 2b: whole-line '#'-comment quoting 'docker system prune' allows" \
    "$(printf 'echo start\n    # docker system prune mentioned here only\necho end')"

# 3. SAFETY FLOOR (AC2): a real, unwrapped catastrophic invocation on its own
#    line, preceded by an unrelated whole-line comment on the PRIOR line,
#    still denies — masking one line must never blind the scan to a real
#    command on an adjacent line.
assert_deny "#6394 case 3: real 'aws s3 rb' invocation after an unrelated whole-line comment still denies" \
    "$(printf '# unrelated comment, nothing dangerous here\naws s3 rb s3://prod-bucket --force')"

# 4. SAFETY FLOOR (AC1 residual-gap regression guard): a TRAILING comment on
#    a line that ALSO carries a real catastrophic invocation is deliberately
#    NOT masked by this whole-line-only pass (see
#    mask_catastrophic_comment_lines()'s header comment, contract #1, for the
#    documented accepted gap) — the command portion must still deny.
assert_deny "#6394 case 4: real 'aws s3 rb' invocation with a trailing same-line comment still denies" \
    "aws s3 rb s3://prod-bucket --force  # decommissioning this bucket"

# 5. SAFETY FLOOR (AC2 quote-awareness): a line that LOOKS like a whole-line
#    '#'-comment (first non-whitespace char is '#') but is actually still
#    inside an OPEN double-quoted span from a prior line must never be
#    mistaken for a real comment start — stays fully visible to the raw scan,
#    still denies. (Matches this file's existing raw-substring-scan posture:
#    quoted data is only ever exempted via a specific, narrow masking pass,
#    never a blanket "if quoted, allow" rule — see the header comment on
#    ALWAYS_BLOCK_PATTERNS' 'aws s3 rm'/'aws s3 rb' entries above.)
assert_deny "#6394 case 5: '#'-looking line still inside an open quote from a prior line still denies" \
    "$(printf 'echo "line one\n# aws s3 rb looks like a comment but is quoted data\nline three"')"

# 5b-5l. #16928: the same floor when the open span carries a backslash-ESCAPED
#    quote. mask_catastrophic_comment_lines() used to end a `"…"` span at `\"`
#    and a `$'…'` span at `\'` although bash keeps both open, so a `#`-led
#    physical line that was still quoted DATA looked like a whole-line comment
#    once the real closing quote was reached, and the pass dropped it together
#    with whatever live text followed that quote. Every shape below runs the
#    command in real bash 5.2.21 (checked with `echo` in place of the command);
#    cwd is the issue's own fixture, a `.loom-managed` worktree. Each printf
#    renders a two-line command: `\n` is the newline that opens the `#`-led
#    line, `\\` one backslash, and each %s one of the arguments after the
#    format, in order (a single quote, $_6394_SQ, or the phrase).
WT6394_REPO=$(make_wt_repo_linked)
WT6394_DIR="$WT6394_REPO/.loom/worktrees/issue-1"
_6394_SQ="'"

# The escaped double quote: the span stays open across the newline, the
# `#x` is data and the command after the real closing quote is live.
assert_deny_reason_matches "#6394 case 5b: an escaped double quote does not end a double-quoted span; a '#'-led line still inside it stays visible and denies" \
    "$(printf 'echo "a\\" \n#x"; %s foo-bucket' "$_S3RB")" \
    "dangerous pattern: $_S3RB" "$WT6394_DIR"

# The issue's three shapes: the escaped quote, a blank, then a line
# continuation. 5c is plain `"…"`, 5d the locale-quoted `$"…"` form, 5e
# ANSI-C `$'…'`, where `\'` is the escaped quote.
assert_deny_reason_matches "#6394 case 5c: the issue's first shape (escaped double quote, blank, line continuation) denies" \
    "$(printf 'echo "a\\" \\\n#x"; %s foo-bucket' "$_S3RB")" \
    "dangerous pattern: $_S3RB" "$WT6394_DIR"
assert_deny_reason_matches "#6394 case 5d: the issue's second shape, the same inside a locale-quoted \$\"…\" span, denies" \
    "$(printf 'echo $"a\\" \\\n#x"; %s foo-bucket' "$_S3RB")" \
    "dangerous pattern: $_S3RB" "$WT6394_DIR"
assert_deny_reason_matches "#6394 case 5e: the issue's third shape (escaped quote, blank, line continuation inside \$'…') denies" \
    "$(printf 'echo $%sa\\%s \\\n#x%s; %s foo-bucket' "$_6394_SQ" "$_6394_SQ" "$_6394_SQ" "$_S3RB")" \
    "dangerous pattern: $_S3RB" "$WT6394_DIR"

# Control from the issue: no escaped quote, so the continuation sits inside a
# span that was open all along -- unchanged behaviour, it must keep denying.
assert_deny "#6394 case 5f (control): a line continuation inside a still-open double-quoted span keeps denying" \
    "$(printf 'echo "a\\\n#x"; %s foo-bucket' "$_S3RB")" "$WT6394_DIR"

# A PLAIN single-quoted span gives a backslash no meaning in bash, so here the
# span really does end at `\'` and the `#`-led line is a real comment.
# Modelling the escape there would keep the span open and deny this: the pass
# must treat `'…'` as it always did. (`true` rather than `echo`: with `echo`
# another masking pass already covers the line, so the row could not tell
# the two readings apart.)
assert_allow "#6394 case 5g: a backslash means nothing inside a PLAIN single-quoted span, so the '#'-led line is a real comment and allows" \
    "$(printf 'true %sa\\%s \n#x%s; %s foo-bucket' "$_6394_SQ" "$_6394_SQ" "$_6394_SQ" "$_S3RB")" "$WT6394_DIR"

# `$'` opens an ANSI-C span only when that `$` starts an expansion of its own.
# Where bash reads a PLAIN span instead, the pass must too, or it would again
# end the span early (at the `\'`) and drop the live `#`-led line.
assert_deny_reason_matches "#6394 case 5h: a backslash-escaped dollar opens a PLAIN span, not an ANSI-C one; the '#'-led line stays visible and denies" \
    "$(printf 'echo \\$%sa\\%sb%s\n#x%s; %s foo-bucket' "$_6394_SQ" "$_6394_SQ" "$_6394_SQ" "$_6394_SQ" "$_S3RB")" \
    "dangerous pattern: $_S3RB" "$WT6394_DIR"
assert_deny_reason_matches "#6394 case 5i: two dollars is the PID, so the quote after them opens a PLAIN span; the '#'-led line stays visible and denies" \
    "$(printf 'echo $$%sa\\%sb%s\n#x%s; %s foo-bucket' "$_6394_SQ" "$_6394_SQ" "$_6394_SQ" "$_6394_SQ" "$_S3RB")" \
    "dangerous pattern: $_S3RB" "$WT6394_DIR"
# ...and where bash DOES read an ANSI-C span, so must the pass.
assert_deny_reason_matches "#6394 case 5j: the PID followed by \$' opens an ANSI-C span; the escaped quote keeps it open and the '#'-led line denies" \
    "$(printf 'echo $$$%sa\\%s \\\n#x%s; %s foo-bucket' "$_6394_SQ" "$_6394_SQ" "$_6394_SQ" "$_S3RB")" \
    "dangerous pattern: $_S3RB" "$WT6394_DIR"
assert_deny_reason_matches "#6394 case 5k: an escaped backslash leaves the next dollar unescaped, so \$' opens an ANSI-C span and the '#'-led line denies" \
    "$(printf 'echo \\\\$%sa\\%s \\\n#x%s; %s foo-bucket' "$_6394_SQ" "$_6394_SQ" "$_6394_SQ" "$_S3RB")" \
    "dangerous pattern: $_S3RB" "$WT6394_DIR"

# The other direction of the same fix: once `\"` no longer ends the span
# early, the real closing quote no longer REopens it, and a whole-line
# comment on the next line is masked again as in case 2 -- it denied before.
# The argument hangs on `:` (with `echo` the line was allowed before the fix
# as well) and the phrase is a catastrophic-tier-only one: the ASK tier's
# mask_comment() still opens a span at `\"` and would ask on an aws phrase
# (that function is tracked separately, #16892).
assert_allow "#6394 case 5l: a real whole-line comment after a double-quoted span that closed despite an escaped quote allows" \
    "$(printf ': "a\\" b"\n# %s mentioned here only, single line comment' "$_DPRUNE")" "$WT6394_DIR"

assert_allow "a whole-line comment after && in a conditional may document a guarded phrase" \
    "if [[ -n x &&
  # Documentation for $_DPRUNE
  -n y ]]; then :; fi" "$WT6394_DIR"

assert_allow "an apostrophe in a conditional comment leaves later comment boundaries intact" \
    "if [[ -z x ||
  # Don't skip the second operand
  -n y ]]; then :; fi
# Documentation for $_DPRUNE" "$WT6394_DIR"

assert_allow "a whole-line comment between grouped conditional operands may document a guarded phrase" \
    "if [[ ( -n x &&
    # Documentation for $_DPRUNE
    -n y ) || -z fallback ]]; then echo conditional-ran; fi" "$WT6394_DIR"

assert_allow "a whole-line comment inside a command substitution nested in a parameter default may document a guarded phrase" \
    "value=\${optional_value:-\$(
    # Documentation for $_DPRUNE
    printf '%s' ready
)}
echo \"\$value\"" "$WT6394_DIR"

assert_deny_reason_matches "a live command after a nested command substitution in a parameter default still denies" \
    "value=\${optional_value:-\$(printf ready)}; $_DPRUNE" \
    "dangerous pattern" "$WT6394_DIR"

rm -rf "$WT6394_REPO"

# Test the masker's quote state directly using printable text. An escaped
# quote in unquoted text must not interfere with the next quoted argument.
# shellcheck source=/dev/null
source <(sed -n '/^mask_catastrophic_comment_lines() {$/,/^}$/p' "$GUARD")

assert_catastrophic_comment_mask() {
    local description="$1" input="$2" expected="$3" actual
    actual=$(mask_catastrophic_comment_lines "$input")
    TOTAL=$((TOTAL + 1))
    if [[ "$actual" == "$expected" ]]; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: $description"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: $description"
        printf '       Expected: %q\n       Got: %q\n' "$expected" "$actual"
    fi
}

# Printable equivalents for the seeded-regression class: an escaped quote in
# a span, then one in unquoted text, followed by a multiline quoted argument.
# The last two fields are the physical lines of the input.
while IFS='|' read -r label first_line second_line; do
    quoted_line="$first_line"$'\n'"$second_line"
    assert_catastrophic_comment_mask "#16928: $label preserves the multiline argument" \
        "$quoted_line"$'\n# later note' "$quoted_line"
done <<'BASH'
double then unquoted double|printf '%s\n' "a\"b" x\" "line\|# quoted"
double then unquoted single|printf '%s\n' "a\"b" x\' 'line|# quoted'
ANSI-C then unquoted single|printf '%s\n' $'a\'b' x\' 'line|# quoted'
ANSI-C then unquoted double|printf '%s\n' $'a\'b' x\" "line\|# quoted"
locale then unquoted double|printf '%s\n' $"a\"b" x\" "line\|# quoted"
BASH

unquoted_line=$(cat <<'BASH'
printf '%s\n' x\" y\'
BASH
)
assert_catastrophic_comment_mask "#6394: unquoted escaped quotes preserve a real whole-line comment boundary" \
    "$unquoted_line"$'\n# comment' "$unquoted_line"

continued_word=$'label=sample\\\n#suffix'
assert_catastrophic_comment_mask "#16909: the continued word survives and the next independent comment is masked" \
    $'# earlier note\n'"$continued_word"$'\n# later note\nnext' $'\n'"$continued_word"$'\n\nnext'

continued_prefix=$'label=sample\\\n'
for separator in ' ' $'\t'; do
    continued_blank="label=sample$separator"$'\\\n'
    assert_catastrophic_comment_mask "#16909: a blank before a continuation starts a comment word" \
        "$continued_blank"$'# note (with punctuation)\nnext' "$continued_blank"$'\nnext'
    assert_catastrophic_comment_mask "#16909: indentation on the continued line starts a comment word" \
        "$continued_prefix$separator"$'# note\nnext' "$continued_prefix$separator"$'\nnext'
done

escaped_blank=$'label=sample\\ \\\n\\\n#suffix'
assert_catastrophic_comment_mask "#16909: an escaped blank stays in the word across consecutive continuations" \
    "$escaped_blank"$'\n# note' "$escaped_blank"

for expression in \
    $'label=${value:-some \\\n#suffix}' \
    $'(( 1 + \\\n#suffix ))' \
    $'labels[key \\\n#suffix]+=value' \
    $'case name in @(key| \\\n#suffix)) :;; esac'; do
    assert_catastrophic_comment_mask "#16909: a blank inside an expression keeps its continued text visible" \
        "$expression"$'\n# note' "$expression"
done

substitution=$'label=$(printf value)\\\n#suffix'
assert_catastrophic_comment_mask "#16909: a completed substitution is part of the continued word" \
    "$substitution"$'\n# note' "$substitution"

conditional=$'[[ value =~ suffix|\\\n#alternative ]]'
assert_catastrophic_comment_mask "#16909: regex alternation inside a conditional keeps the continued pattern" \
    "$conditional"$'\n# note' "$conditional"

regex_group=$'[[ value =~ (one\n  #two) ]]'
assert_catastrophic_comment_mask "a multiline regex group preserves its indented pattern text" \
    "$regex_group"$'\n# note' "$regex_group"

group=$'( printf word[[; \\\n'
assert_catastrophic_comment_mask "#16909: ordinary command groups retain comment boundaries" \
    "$group"$'# note\nnext )' "$group"$'\nnext )'

trailing_comment=$'label=value # a trailing comment ending in \\'
assert_catastrophic_comment_mask "#16909: a backslash in a trailing comment leaves the next line independent" \
    "$trailing_comment"$'\n# note' "$trailing_comment"

joined_heredoc=$'cat <\\\n<END\n# body\nEND'
assert_catastrophic_comment_mask "#16909: a continuation in a heredoc operator keeps its body visible" \
    "$joined_heredoc" "$joined_heredoc"

literal_backslash=$'label=sample\\\\'
assert_catastrophic_comment_mask "#16909: an escaped backslash leaves a whole-line comment boundary" \
    "$literal_backslash"$'\n# note' "$literal_backslash"

quoted_continuation=$'label="sample\\\n#suffix"'
assert_catastrophic_comment_mask "#16909: a quoted continuation preserves the string and the next comment boundary" \
    "$quoted_continuation"$'\n# note' "$quoted_continuation"

# 6. SAFETY FLOOR (AC2 heredoc-conservative): a '#'-prefixed line inside a
#    heredoc body must stay visible to the scan and still deny — this pass
#    fails closed (does nothing) for the WHOLE buffer whenever '<<' appears
#    anywhere in it, mirroring mask_heredoc_bodies_selective()'s existing
#    interpreter-fed exclusion by simply never touching heredocs at all.
#    Unchanged from pre-#6394 behavior (verified against origin/main): this
#    case denies with or without the fix, proving no regression.
assert_deny "#6394 case 6: '#'-prefixed line inside a heredoc body still denies (heredoc-conservative)" \
    "$(printf "cat <<'EOF'\n# aws s3 rb mentioned inside a heredoc body\nEOF")"

echo ""

# =========================================================================
echo -e "${YELLOW}--- #7498: escaped vs live \$( / backtick in the masking-eligibility gates ---${NC}"
# =========================================================================
#
# Eight masking-eligibility gates in guard-destructive-generic.sh decided
# "does this quoted span carry a command substitution?" with a byte-presence
# check -- index(inner, "$(") / index(inner, "`") -- which cannot tell a
# backslash-ESCAPED backtick / `\$(` (a literal character inside a
# double-quoted string: the standard way to write a markdown code span, and
# what every automated Champion/Judge/Curator/Doctor comment contains) from a
# genuinely live one. The escaped form has zero execution risk, so vetoing
# masking on it is a false positive: the whole span -- including any inert
# mention of a catastrophic/ask-tier phrase -- stayed visible and denied/asked.
# Same class as #5109, #6464/#6866, #7495 (guard-loom-workflow.sh, fixed by
# PR #7496) and #7558; this section covers the guard-destructive-generic.sh
# half, one sub-block per converted site. Every site gets BOTH directions:
# escaped -> masked (allow), AND a genuinely live/mixed span -> still visible
# (deny/ask) -- the fail-safe floor the conversion must not weaken.

# --- Site 1: qsplit() (shared _QSPLIT_AWK snippet) ---------------------------
# The #3755 reproducer shape (4-way lifecycle alternation, target word not
# adjacent to the closing quote) with an escaped-backtick code span added
# inside the same double-quoted pattern. Pre-fix the backtick byte made the
# span "active", the `|`s were treated as real pipes and the phantom `halt`
# segment hard-denied a read-only grep.
assert_allow "#7498 site 1 (qsplit): grep alternation carrying an escaped-backtick code span stays an inert span (allow)" \
    'grep -E "see \`x\` lifecycle|halt|poweroff|init 0" file'
assert_allow "#7498 site 1 (qsplit): grep alternation carrying an escaped \\\$(...) stays an inert span (allow)" \
    'grep -E "see \$(x) lifecycle|halt|poweroff|init 0" file'
assert_deny "#7498 site 1 (qsplit): a GENUINELY live backtick inside the same alternation keeps its separators active (still denies)" \
    'grep -E "see `x` lifecycle|halt|poweroff|init 0" file'
assert_deny "#7498 site 1 (qsplit): mixed escaped + live backtick inside the same alternation still denies" \
    'grep -E "see \`x\` and `y` lifecycle|halt|poweroff|init 0" file'

# --- Site 2: _heredoc_body_expansion_free() (mask_unquoted_cat_heredoc_bodies,
#     the #6056 --body "$(cat <<EOF ...)" idiom, ask tier) -----------------------
# The function's backtick branch already walked backslash parity (see the
# #6056 escaped-backtick case above); its `$(` branch was presence-only, so a
# body that merely spelled `\$(...)` as literal text (the shell's own rule for
# an unquoted-delimiter heredoc: backslash escapes `$`, backtick, `\`) lost
# masking for the WHOLE body and the force-op line below it asked.
assert_allow "#7498 site 2 (_heredoc_body_expansion_free): unquoted --body heredoc whose only \$( is backslash-ESCAPED is still masked (allow)" \
    'gh pr comment 7498 --body "$(cat <<EOF
Prose that spells \$(date) as literal text, then advice:
git reset --hard origin/main
EOF
)"'
assert_ask "#7498 site 2: the same body with an ESCAPED BACKSLASH before \$( (a LIVE substitution) stays visible and still asks" \
    'gh pr comment 7498 --body "$(cat <<EOF
Prose with \\$(date) then advice:
git reset --hard origin/main
EOF
)"'
assert_ask "#7498 site 2: a body mixing an escaped \\\$( and a live \$(...) on another line stays visible and still asks" \
    'gh pr comment 7498 --body "$(cat <<EOF
Literal \$(date) here, but a live $(date) there:
git reset --hard origin/main
EOF
)"'

# --- Site 3: strip_literal_text() (double-quoted branch; catastrophic tier) ---
assert_allow "#7498 site 3 (strip_literal_text): --body double-quoted value quoting a catastrophic phrase inside an escaped-backtick code span is redacted (allow)" \
    'gh issue comment 7498 --body "Never run \`'"$_S3RB"' s3://prod-bucket --force\` by hand."'
assert_allow "#7498 site 3 (strip_literal_text): --body value quoting the phrase inside an escaped \\\$(...) is redacted (allow)" \
    'gh issue comment 7498 --body "Never run \$('"$_S3RB"' s3://prod-bucket --force) by hand."'
assert_deny "#7498 site 3 (strip_literal_text): --body value with a GENUINELY live backtick substitution stays visible (still denies)" \
    'gh issue comment 7498 --body "Result: `'"$_S3RB"' s3://prod-bucket --force`"'
assert_deny "#7498 site 3 (strip_literal_text): --body value with a live \$(...) substitution stays visible (still denies)" \
    'gh issue comment 7498 --body "Result: $('"$_S3RB"' s3://prod-bucket --force)"'
assert_deny "#7498 site 3 (strip_literal_text): mixed escaped + live backtick in the same --body value still denies" \
    'gh issue comment 7498 --body "Safe: \`echo hi\`. Unsafe: `'"$_S3RB"' s3://prod-bucket --force`"'

# --- Site 4: mask_ask_positional_args() (check-duplicate.sh, ask tier) -------
assert_allow "#7498 site 4 (mask_ask_positional_args): check-duplicate.sh DESCRIPTION quoting an ask-tier phrase inside an escaped-backtick code span is masked (allow)" \
    './.loom/scripts/check-duplicate.sh "Title" "see \`git clean -fd\` as prose"'
assert_allow "#7498 site 4 (mask_ask_positional_args): check-duplicate.sh DESCRIPTION quoting the phrase inside an escaped \\\$(...) is masked (allow)" \
    './.loom/scripts/check-duplicate.sh "Title" "see \$(git clean -fd) as prose"'
assert_ask "#7498 site 4 (mask_ask_positional_args): check-duplicate.sh DESCRIPTION with a GENUINELY live backtick substitution stays visible (still asks)" \
    './.loom/scripts/check-duplicate.sh "Title" "see `git clean -fd` as prose"'
assert_ask "#7498 site 4 (mask_ask_positional_args): check-duplicate.sh DESCRIPTION with a live \$(...) substitution stays visible (still asks)" \
    './.loom/scripts/check-duplicate.sh "Title" "see $(git clean -fd) as prose"'
assert_ask "#7498 site 4 (mask_ask_positional_args): mixed escaped + live backtick in the same DESCRIPTION still asks" \
    './.loom/scripts/check-duplicate.sh "Title" "safe \`x\`, unsafe `git clean -fd`"'

# --- Site 5: mask_catastrophic_positional_args() (grep/echo/printf, catastrophic tier) ---
assert_allow "#7498 site 5 (mask_catastrophic_positional_args): grep pattern quoting a catastrophic phrase inside an escaped-backtick code span is masked (allow)" \
    'grep -n "run \`'"$_S3RB"'\` here" notes.md'
assert_allow "#7498 site 5 (mask_catastrophic_positional_args): echo heading quoting the phrase inside an escaped-backtick code span is masked (allow)" \
    'echo "=== \`'"$_DPRUNE"'\` ==="'
assert_allow "#7498 site 5 (mask_catastrophic_positional_args): printf argument quoting the phrase inside an escaped \\\$(...) is masked (allow)" \
    'printf "see \$('"$_DPRUNE"') here\n"'
assert_deny "#7498 site 5 (mask_catastrophic_positional_args): echo argument with a GENUINELY live backtick substitution stays unmasked (still denies)" \
    'echo "`'"$_DPRUNE"'`"'
assert_deny "#7498 site 5 (mask_catastrophic_positional_args): grep pattern with a live \$(...) substitution stays unmasked (still denies)" \
    'grep -n "$('"$_S3RB"' s3://prod-bucket --force)" notes.md'
assert_deny "#7498 site 5 (mask_catastrophic_positional_args): mixed escaped + live backtick in the same echo argument still denies" \
    'echo "safe \`x\` then `'"$_DPRUNE"'`"'

# --- Site 6: mask_stash_scan_positional_args() (COMMAND_STASH_SCAN, main checkout) ---
# NB: the stash-scope regex's trailing boundary class is `[[:space:]]`/`;&|)`
# /backtick/end-of-string, so `\`git stash pop\`` -- where a BACKSLASH
# directly follows `pop` -- never matched even pre-fix; the code span below
# therefore carries a flag after `pop` so the phrase sits on a real boundary
# and the case genuinely reproduces the pre-fix false ask.
ST7498_REPO=$(make_wt_repo_linked)
assert_allow "#7498 site 6 (mask_stash_scan_positional_args): grep search quoting 'git stash pop --quiet' inside an escaped-backtick code span is masked (main checkout, allow)" \
    'grep -n "see \`git stash pop --quiet\` here" notes.md' "$ST7498_REPO"
assert_allow "#7498 site 6 (mask_stash_scan_positional_args): grep search quoting 'git stash pop' inside an escaped \\\$(...) is masked (main checkout, allow)" \
    'grep -n "see \$(git stash pop) here" notes.md' "$ST7498_REPO"
assert_ask "#7498 site 6 (mask_stash_scan_positional_args): grep search with a GENUINELY live backtick substitution stays visible (main checkout, still asks)" \
    'grep -n "see `git stash pop` here" notes.md' "$ST7498_REPO"
assert_ask "#7498 site 6 (mask_stash_scan_positional_args): grep search with a live \$(...) substitution stays visible (main checkout, still asks)" \
    'grep -n "see $(git stash pop) here" notes.md' "$ST7498_REPO"
assert_ask "#7498 site 6 (mask_stash_scan_positional_args): mixed escaped + live backtick in the same search pattern still asks" \
    'grep -n "safe \`x\`, unsafe `git stash pop`" notes.md' "$ST7498_REPO"

# --- Site 7: mask_catastrophic_var_assignment() -- INVERTED polarity ---------
# This gate is the mirror image of the other seven: presence of `$(`/backtick
# FORCED "never mask". Converted as `if (has_live_subst(inner)) never-mask`,
# so an escaped code span in a dead assignment is now maskable, while a live
# substitution -- or ANY later `$NAME`/`${NAME}` read, escaped or not -- stays
# fail-closed exactly as before.
assert_allow "#7498 site 7 (mask_catastrophic_var_assignment): dead assignment whose value quotes the phrase inside an escaped-backtick code span is masked (allow)" \
    'PATTERN="see \`'"$_S3RB_CAT"'\` here"'
assert_allow "#7498 site 7 (mask_catastrophic_var_assignment): dead assignment whose value quotes the phrase inside an escaped \\\$(...) is masked (allow)" \
    'PATTERN="see \$('"$_S3RB"' s3://prod-bucket --force) here"'
assert_deny "#7498 site 7 (mask_catastrophic_var_assignment): assignment whose value carries a GENUINELY live backtick substitution is never masked (still denies)" \
    'PATTERN="`'"$_S3RB"' s3://prod-bucket --force`"'
assert_deny "#7498 site 7 (mask_catastrophic_var_assignment): mixed escaped + live backtick in the same value still denies" \
    'PATTERN="safe \`x\` then `'"$_S3RB"' s3://prod-bucket --force`"'
assert_deny "#7498 site 7 (mask_catastrophic_var_assignment): escaped-backtick value that IS read via eval later in the same command stays fail-closed (still denies)" \
    'PATTERN="see \`'"$_S3RB_CAT"'\` here"; eval "$PATTERN"'

# --- Site 8: mask_catastrophic_forloop_wordlist() (catastrophic tier) --------
assert_allow "#7498 site 8 (mask_catastrophic_forloop_wordlist): word-list literal quoting the phrase inside an escaped-backtick code span, --search fed the loop var, is masked (allow)" \
    'for q in "sql-ddl" "\`'"$_S3RB_CAT"'\`"; do gh issue list --search "$q" --limit 5; done'
assert_allow "#7498 site 8 (mask_catastrophic_forloop_wordlist): word-list literal quoting the phrase inside an escaped \\\$(...) is masked (allow)" \
    'for q in "sql-ddl" "\$('"$_S3RB"' s3://prod-bucket --force)"; do gh issue list --search "$q" --limit 5; done'
assert_deny "#7498 site 8 (mask_catastrophic_forloop_wordlist): word-list literal carrying a GENUINELY live backtick substitution is never masked (still denies)" \
    'for q in "sql-ddl" "`'"$_S3RB"' s3://prod-bucket --force`"; do gh issue list --search "$q" --limit 5; done'
assert_deny "#7498 site 8 (mask_catastrophic_forloop_wordlist): word-list literal carrying a live \$(...) substitution is never masked (still denies)" \
    'for q in "sql-ddl" "$('"$_S3RB"' s3://prod-bucket --force)"; do gh issue list --search "$q" --limit 5; done'
assert_deny "#7498 site 8 (mask_catastrophic_forloop_wordlist): mixed escaped + live backtick in the same word-list literal still denies" \
    'for q in "sql-ddl" "safe \`x\` then `'"$_S3RB"' s3://prod-bucket --force`"; do gh issue list --search "$q" --limit 5; done'

WT12076_REPO=$(make_wt_repo)
# ---------------------------------------------------------------------------
# #12076: a quoted ">" inside an unquoted backtick substitution is data, not a
# redirect. mask_gt() tracks a separate quote state (bq) inside a backtick span.
# ---------------------------------------------------------------------------
assert_allow "write-confinement (#12076): single-quoted --jq with quoted '>' inside backticks allows" \
    "X=\`gh api repos/o/r/issues/1/comments --jq '.[] | select(.created_at > \"2026-10-15T05:50:00Z\") | .body'\`" "$WT12076_REPO"
assert_allow "write-confinement (#12076): double-quoted '>' inside backticks allows" \
    "X=\`jq \".a > 1\" /tmp/loom-test-$$-12076.json\`" "$WT12076_REPO"
assert_deny "write-confinement (#12076 control): real redirect inside backticks still denies" \
    "X=\`echo x > $WT12076_REPO/f.sh\`" "$WT12076_REPO"
assert_deny "write-confinement (#12076 control): redirect after a closed quote inside backticks still denies" \
    "X=\`echo 'a>b' > $WT12076_REPO/f.sh\`" "$WT12076_REPO"
assert_deny "write-confinement (#12076 control): redirect after the closing backtick still denies" \
    "X=\`echo '>'\` ; echo x > $WT12076_REPO/f.sh" "$WT12076_REPO"
assert_deny "write-confinement (#12076 control): unquoted redirect still denies" \
    "echo x > $WT12076_REPO/f" "$WT12076_REPO"
rm -rf "$WT12076_REPO"

# ---------------------------------------------------------------------------
# #16845: a backslash-escaped backtick inside a SINGLE-quoted backtick body
# is data, not the span's closer. bash ends an old-style substitution at the
# first backtick preceded by an EVEN number of backslashes, whatever quotes
# surround it in the body (bash 5.2.21, run for real: 1 and 3 backslashes
# escape it, 2 do not, and a bare backtick inside '...' closes the span).
# mask_ws() models exactly that through its `esc` flag. mask_gt() did not:
# #12076's `bq` state suspended the escape while bq == 1, so the escaped
# backtick closed the span early, the body's real closing ' then opened an
# ORDINARY single-quote span, and a later unquoted '>' was masked as data.
# Measured fail-OPEN: a worktree-write-confinement DENY became an ALLOW while
# real bash ran the write. The two masks disagreed on the '>' byte, which is
# the desync mask_gt()'s own header forbids.
#
# CWD is the linked, .loom-managed worktree (make_wt_repo_linked(), the
# issue's fixture) and the target is the MAIN checkout, as for (al)-(aw) in
# test-guard-destructive-cp-mv-continuation.sh. Every row below was run in
# real bash from that cwd: the DENY rows write their target, the ALLOW rows
# write nothing.
# ---------------------------------------------------------------------------
WT16845_REPO=$(make_wt_repo_linked)
WT16845_DIR="$WT16845_REPO/.loom/worktrees/issue-1"
BTC='`'    # one literal backtick character
BS1='\'    # one literal backslash character
SQC="'"    # one literal single-quote character
DQC='"'    # one literal double-quote character
# <leaf> -> an extended regex the write-confinement reason matches only when
# it names THIS row's resolved target path (the guard prints it quoted).
wt16845_named() { printf "write to '[^']*evil-16845-%s\\.sh' resolves to the main repository checkout" "$1"; }

# --- SAFETY (a)-(c): the issue's three ALLOW rows. Each names its target so
# the DENY is the write-confinement one, at the real path, and not some other
# tier firing on the backtick text. All three ALLOWED before #16845.
assert_deny_reason_matches "write-confinement (#16845 a) SAFETY: escaped backtick inside single quotes inside a backtick span is data; escaping redirect into the main checkout -> deny, target named" \
    "X=${BTC}echo ${SQC}a${BS1}${BTC}b${SQC}${BTC}; cat > ${DQC}$WT16845_REPO/evil-16845-a.sh${DQC}" \
    "$(wt16845_named a)" "$WT16845_DIR"

assert_deny_reason_matches "write-confinement (#16845 b) SAFETY: same span, write on the NEXT line (whole-buffer masking) -> deny, target named" \
    "X=${BTC}echo ${SQC}a${BS1}${BTC}b${SQC}${BTC}
cat > ${DQC}$WT16845_REPO/evil-16845-b.sh${DQC}" \
    "$(wt16845_named b)" "$WT16845_DIR"

assert_deny_reason_matches "write-confinement (#16845 c) SAFETY: same span with an ANSI-C (\$'...') body instead of single quotes -> deny, target named" \
    "X=${BTC}echo \$${SQC}a${BS1}${BTC}b${SQC}${BTC}; cat > ${DQC}$WT16845_REPO/evil-16845-c.sh${DQC}" \
    "$(wt16845_named c)" "$WT16845_DIR"

# --- SAFETY (d): found while measuring the fix's direction, and the same
# bypass in a second shape. The early close also masked a redirect INSIDE the
# substitution, after the body quote had closed. That '>' is a live redirect
# of the substituted command (the (aw) contract): real bash writes the file,
# and it ALLOWED before #16845 exactly like (a)-(c).
assert_deny_reason_matches "write-confinement (#16845 d) SAFETY: same span, the redirect INSIDE the substitution after the body quote closes -> deny, target named" \
    "X=${BTC}echo ${SQC}a${BS1}${BTC}${SQC} > $WT16845_REPO/evil-16845-d.sh ${BTC}" \
    "$(wt16845_named d)" "$WT16845_DIR"

# --- CONTROL (e)-(j): the issue's six DENY rows. They denied before #16845
# and must keep denying -- the rows that prove (a)-(d) are about the escaped
# backtick inside single quotes and nothing else. (h)/(i) are the toks[1]-
# gated idioms: mask_ws() was never wrong here, so they never regressed.
assert_deny "write-confinement (#16845 e) CONTROL: backtick span with NO escaped backtick -> deny" \
    "X=${BTC}echo ab${BTC}; cat > ${DQC}$WT16845_REPO/evil-16845-e.sh${DQC}" "$WT16845_DIR"

assert_deny "write-confinement (#16845 f) CONTROL: escaped backtick inside DOUBLE quotes in the span -> deny" \
    "X=${BTC}echo ${DQC}a${BS1}${BTC}b${DQC}${BTC}; cat > ${DQC}$WT16845_REPO/evil-16845-f.sh${DQC}" "$WT16845_DIR"

assert_deny "write-confinement (#16845 g) CONTROL: the dollar-paren form of the substitution -> deny" \
    "X=\$(echo ${SQC}a${BS1}${BTC}b${SQC}); cat > ${DQC}$WT16845_REPO/evil-16845-g.sh${DQC}" "$WT16845_DIR"

assert_deny "write-confinement (#16845 h) CONTROL: tee after the span (toks[1]-gated idiom) -> deny" \
    "X=${BTC}echo ${SQC}a${BS1}${BTC}b${SQC}${BTC}; tee ${DQC}$WT16845_REPO/evil-16845-h.sh${DQC} < /etc/hostname" "$WT16845_DIR"

assert_deny "write-confinement (#16845 i) CONTROL: cp after the span (toks[1]-gated idiom) -> deny" \
    "X=${BTC}echo ${SQC}a${BS1}${BTC}b${SQC}${BTC}; cp /etc/hostname ${DQC}$WT16845_REPO/evil-16845-i.sh${DQC}" "$WT16845_DIR"

assert_deny "write-confinement (#16845 j) CONTROL: no backtick span at all -> deny" \
    "echo ${SQC}a${BS1}${BTC}b${SQC}; cat > ${DQC}$WT16845_REPO/evil-16845-j.sh${DQC}" "$WT16845_DIR"

# --- PIN (k): the fix sets `esc` on a backslash inside a single-quoted body
# too, where that backslash is still LITERAL for the body's own parse. So the
# escaped byte must still close the body's single quote there; the unquoted
# '>' after it is a live redirect FOR THE SUBSTITUTED COMMAND and must stay
# visible -> deny. Masking it would drop a real write.
assert_deny "write-confinement (#16845 k) PIN: backslash-quote inside a backtick body closes the body quote; the > after it is a live redirect -> deny" \
    "X=${BTC}cat ${SQC}a${BS1}${SQC} > $WT16845_REPO/evil-16845-k.sh${BTC}" "$WT16845_DIR"

# --- PIN (l): the same literal-backslash rule keeps an escaped '>' inside a
# single-quoted body DATA. Real bash writes nothing -> allow. An allow is the
# right verdict, not a suppressed deny: the command has no write idiom at all.
assert_allow "write-confinement (#16845 l) PIN: escaped > inside a single-quoted backtick body is still masked data -> allow" \
    "X=${BTC}echo ${SQC}a${BS1}>b${SQC}${BTC}" "$WT16845_DIR"

# --- PARITY (m)/(n): the rule is EVEN/ODD backslash parity, the same one
# has_live_subst() (#7498) and mask_ws() apply, not "a backslash escapes the
# next byte". (m) TWO backslashes inside the body's single quotes: an escaped
# literal backslash, then the REAL closer. bash ends the span there and runs
# the trailing statement (the extra ' re-balances what the early close
# leaves open), so the guard must read the '>' as live -> deny. (n) THREE:
# escaped backtick again, the span runs to its own closer -> deny.
assert_deny "write-confinement (#16845 m) PARITY: two backslashes before the backtick inside a single-quoted body -- the backtick IS the closer -> deny" \
    "X=${BTC}echo ${SQC}a${BS1}${BS1}${BTC}b${SQC}${BTC}${SQC}; cat > ${DQC}$WT16845_REPO/evil-16845-m.sh${DQC}" "$WT16845_DIR"

assert_deny "write-confinement (#16845 n) PARITY: three backslashes before the backtick inside a single-quoted body -- escaped again -> deny" \
    "X=${BTC}echo ${SQC}a${BS1}${BS1}${BS1}${BTC}b${SQC}${BTC}; cat > ${DQC}$WT16845_REPO/evil-16845-n.sh${DQC}" "$WT16845_DIR"

# --- CONTROL (o): the span alone writes nothing. The trailing write in
# (a)-(c) is what denies; the fix must not turn the backtick text itself into
# a phantom target -> allow.
assert_allow "write-confinement (#16845 o) CONTROL: the span by itself, no write anywhere -> allow" \
    "X=${BTC}echo ${SQC}a${BS1}${BTC}b${SQC}${BTC}; echo \"\$X\"" "$WT16845_DIR"

rm -rf "$WT16845_REPO"

echo ""

# =========================================================================

print_summary
