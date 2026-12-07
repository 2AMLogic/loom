#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — qsplit()
# unquoted-backslash ESCAPE handling: backslash-newline line-continuation
# joining (#7945/#7978) and the backslash-escaped QUOTE that must not open a
# quoted span (#8025).
#
# Both halves are the same helper (`qsplit()`), the same class of bug (an
# unquoted backslash whose escaping effect the segmenter did not model) and
# the same fail-OPEN direction (a deleted statement boundary hides the next
# statement's command word from toks[1], which is what gates every
# cp / mv / sed -i / mkdir branch of extract_write_targets()), so they share
# one suite rather than drifting apart in two.
#
# The #16861 block at the end is a fourth member with the opposite fault: a
# boundary qsplit() CREATES in the wrong place (a `;` inside an unquoted
# `$( … )` body). Its fix lives in extract_write_targets(), not in qsplit()
# -- a fourth pass over an outer view -- so that block pins both the deny the
# pass adds and the allow it must leave alone.
#
# Ported from `2AMLogic/sky130-modexp` commit `fdced41` (PR #123, closes
# #121), adapted to the shared tests/hooks/lib/guard-destructive-harness.sh
# fixtures/assertions used by every sibling test-guard-destructive-*.sh suite
# here, rather than sky130-modexp's standalone copy-the-hook TMPROOT harness.
#
# Background: an Auditor guard-decision telemetry review on sky130-modexp
# found the base `worktree-write-confinement` pattern firing a false-positive
# `deny` on a multi-source `cp` whose destination (the last argument, on its
# own `\`-continued line) was correctly and fully confined inside the acting
# worktree, while every *source* argument (reads, not writes) resolved
# outside it.
#
# The `cp`/`mv` branch in extract_write_targets() already only ever treats
# the LAST non-flag argument as the write target when it sees >= 2 non-flag
# arguments in one segment -- that part is correct and unchanged by this fix.
# The actual root cause is upstream, in the shared `qsplit()` command-
# segmentation helper: it copied an embedded `\n` through to the segment
# splitter (`n = split($0, segs, "\n")`) for EVERY reason except the ;/&/|
# separators -- including the newline half of a real shell `\`-continuation,
# which is not a statement boundary at all. That stranded each physical line
# of a `\`-continued `cp`/`mv` invocation into its own bogus one-line
# "segment": the real destination argument never reached the cp/mv branch's
# token list (it sat alone on its own line, with no `cp`/`mv` command word),
# while an EARLIER line ending in `cp <source-path> \` was read as a
# two-non-flag-argument cp invocation (the source path, and the literal
# trailing `\` as a second "argument") -- so the cp/mv branch picked the
# bogus trailing `\` as "the last argument", resolved it relative to curcwd,
# and denied it as a worktree-isolation bypass.
#
# The fix makes qsplit() elide an UNQUOTED `\` immediately followed by `\n`
# (matching real shell line-continuation semantics) -- see that function's
# header comment in guard-destructive-generic.sh for the full contract,
# including why this can only ever narrow a false positive/negative, never
# widen a deny into an allow of something that was never proven safe.
#
# Usage: ./tests/hooks/test-guard-destructive-cp-mv-continuation.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

echo -e "${YELLOW}--- qsplit() backslash-newline line-continuation joining (#7945) ---${NC}"
# =========================================================================

WT_REPO=$(make_wt_repo)
WT_DIR="$WT_REPO/.loom/worktrees/issue-1"

# --- (a) the exact reported false-positive shape: multi-source cp, sources
# outside the worktree (reads), destination (last arg, own continuation
# line) inside the worktree -> must ALLOW.
CMD_A="mkdir -p /tmp/loom-test-$$-continuation
cp /tmp/loom-test-$$-continuation/run-console.txt \\
   /tmp/loom-test-$$-continuation/klt-functional-verification.json \\
   /tmp/loom-test-$$-continuation/gate-level-width-16.jsonl \\
   /tmp/loom-test-$$-continuation/cross-check-console.txt \\
   /tmp/loom-test-$$-continuation/modexp_post_route.v \\
   $WT_DIR/src/"
assert_allow "cp-mv-continuation (a): multi-source continuation-line cp into in-worktree dest -> allow" \
    "$CMD_A" "$WT_REPO"

# --- (b) same shape via `mv` -----------------------------------------------
CMD_B="mv /tmp/loom-test-$$-continuation/run-console.txt \\
   /tmp/loom-test-$$-continuation/klt-functional-verification.json \\
   $WT_DIR/src/"
assert_allow "cp-mv-continuation (b): same shape via mv -> allow" \
    "$CMD_B" "$WT_REPO"

# --- (c) a SINGLE-source continuation-line cp (still 2 real arguments once
# joined: one source, one destination) into the worktree -> allow. This is
# the minimal case that isolates the mechanism: before the fix, the
# continuation newline stranded the destination on its own line (no `cp`
# command word) while the source-only line was misread as a 1-argument cp
# whose sole path became the bogus "last argument" write target.
CMD_C="cp /tmp/loom-test-$$-continuation/run-console.txt \\
   $WT_DIR/src/"
assert_allow "cp-mv-continuation (c): single-source continuation-line cp into in-worktree dest -> allow" \
    "$CMD_C" "$WT_REPO"

# --- SAFETY (d): multi-source continuation-line cp whose ACTUAL destination
# (still the last argument, still on its own continuation line) resolves
# OUTSIDE the worktree -- into the main checkout -- must still DENY. Proves
# the fix only removes the phantom mid-invocation split; it does not weaken
# detection of a genuine out-of-worktree cp/mv destination.
CMD_D="cp /tmp/a.txt \\
   /tmp/b.txt \\
   $WT_REPO/evil-dest/"
assert_deny "cp-mv-continuation (d) SAFETY: continuation-line cp, real destination outside worktree -> still deny" \
    "$CMD_D" "$WT_REPO"

# --- SAFETY (e): same as (d) via mv -----------------------------------------
CMD_E="mv /tmp/a.txt \\
   /tmp/b.txt \\
   $WT_REPO/evil-dest/"
assert_deny "cp-mv-continuation (e) SAFETY: continuation-line mv, real destination outside worktree -> still deny" \
    "$CMD_E" "$WT_REPO"

# --- SAFETY (f): a single-line (non-continued) cp/mv whose destination is
# outside the worktree must still deny, completely unaffected by this fix
# (baseline sanity -- no backslash-newline involved at all).
assert_deny "cp-mv-continuation (f) SAFETY: single-line cp, real destination outside worktree -> still deny (baseline, unaffected)" \
    "cp /tmp/a.txt /tmp/b.txt $WT_REPO/evil-dest/" "$WT_REPO"

# --- SAFETY (g): a `\` that is NOT immediately followed by a newline (e.g. a
# real escaped space in a path) must be left completely untouched -- this
# proves the join is narrowly `\` + `\n` only, never a generic backslash
# strip.
assert_allow "cp-mv-continuation (g) SAFETY: escaped-space path (backslash not followed by newline) -> allow, untouched by the join" \
    "cp /tmp/a\\ b.txt $WT_DIR/src/" "$WT_REPO"

# --- SAFETY (h): a `\` + newline embedded INSIDE a plain (no command
# substitution) single-quoted span must be preserved verbatim -- the join
# only ever applies OUTSIDE a quoted span. Uses a multi-line single-quoted
# sed script (unrelated to any write target) ahead of a same-line cp whose
# own destination is outside the worktree, so a DENY here proves the quoted
# span's embedded "\\\n" was never touched (if it had been misjoined into the
# surrounding text, the sed script's own trailing text could spill out and be
# misread, changing the verdict away from a clean deny on the real cp
# destination).
CMD_H="sed 's/a\\
b/c/' /tmp/x.txt; cp /tmp/a.txt $WT_REPO/evil-dest/"
assert_deny "cp-mv-continuation (h) SAFETY: backslash-newline inside a quoted span is untouched; real cp dest outside worktree -> still deny" \
    "$CMD_H" "$WT_REPO"

# --- (i) REGRESSION GUARD (not this issue's scope): a `sed -i` write to a
# bare /tmp path with no relation to any worktree, and no `\`-continuation at
# all -- qsplit()'s new branch (`c == "\\" && next == "\n"`) cannot ever
# match inside it, so this fix must not alter its verdict either way (still
# allow: /tmp is outside the main checkout entirely).
CMD_I="sed -i '' 's/from foo import bar/from foo_v2 import bar/' /tmp/run_test.py
head -3 /tmp/run_test.py"
assert_allow "cp-mv-continuation (i) regression guard: unrelated sed -i /tmp write (no continuation) is unaffected by this fix -> allow" \
    "$CMD_I" "$WT_REPO"

echo ""
echo -e "${YELLOW}--- qsplit() BACKSLASH PARITY: \\\\ + newline is NOT a continuation (#7978) ---${NC}"
# =========================================================================
#
# The join above must fire on a backslash the SHELL treats as an escape
# character -- i.e. one with EVEN backslash parity behind it -- and on no
# other. `foo\\` + a real newline is an escaped literal backslash followed
# by an ORDINARY, UNESCAPED line end: two shell statements, not one. Joining
# them deletes a real statement boundary, which hides the SECOND statement's
# command word from toks[1] -- and the cp / mv / sed -i / mkdir branches of
# extract_write_targets() are all keyed on toks[1]. The first port of this
# fix had no parity tracking and turned three existing DENY verdicts into
# ALLOW that way; the suite shipped green because no case below existed.
#
# Spelled with explicit named variables rather than inline escapes: the
# whole point of these cases is the exact NUMBER of backslashes, and a
# miscounted `\\\\` inside a double-quoted bash string is precisely the
# reading error they exist to catch.
BS1='\'    # ONE literal backslash   -> a real shell line continuation
BS2='\\'   # TWO literal backslashes -> escaped literal backslash, then a real line end
NL=$'\n'

# CWD is the worktree itself here (not $WT_REPO as in (d)-(h) above): these
# model a Builder acting from inside its own managed worktree and writing
# out into the main checkout, the exact shape of the reported bypass.

# --- SAFETY (j): cp across a `\\` line end -> the cp is a SECOND statement
# and its destination escapes the worktree -> must DENY.
assert_deny "cp-mv-continuation (j) SAFETY: \\\\ + newline is a real statement boundary; escaping cp on the next line -> deny" \
    "echo foo${BS2}${NL}cp /tmp/src.txt \"$WT_REPO/pwned-j.txt\"" "$WT_DIR"

# --- SAFETY (k): same via mv ------------------------------------------------
assert_deny "cp-mv-continuation (k) SAFETY: \\\\ + newline, escaping mv on the next line -> deny" \
    "echo foo${BS2}${NL}mv /tmp/src.txt \"$WT_REPO/pwned-k.txt\"" "$WT_DIR"

# --- SAFETY (l): same via sed -i --------------------------------------------
assert_deny "cp-mv-continuation (l) SAFETY: \\\\ + newline, escaping sed -i on the next line -> deny" \
    "echo foo${BS2}${NL}sed -i '' 's/a/b/' \"$WT_REPO/pwned-l.txt\"" "$WT_DIR"

# --- SAFETY (m): FOUR backslashes -- two escaped literal backslashes, then
# an ordinary line end. Proves the parity rule is a rule, not a special case
# hard-coded for exactly two.
assert_deny "cp-mv-continuation (m) SAFETY: \\\\\\\\ (two escaped pairs) + newline is still a statement boundary -> deny" \
    "echo foo${BS2}${BS2}${NL}cp /tmp/src.txt \"$WT_REPO/pwned-m.txt\"" "$WT_DIR"

# --- PARITY (n): THREE backslashes -- an escaped literal backslash, THEN a
# genuine continuation. The real shell joins these two physical lines into
# ONE `echo` command, so no cp is ever invoked and there is no write to
# confine: allow is the CORRECT verdict, and asserting it is what proves the
# guard discriminates on parity rather than just denying every backslash run.
# Verified against a real shell: with 1 or 3 trailing backslashes bash joins
# the lines (one statement); with 2 or 4 it runs both (two statements).
assert_allow "cp-mv-continuation (n) PARITY: \\\\\\ (escaped pair + real continuation) still joins -- one echo, no cp invoked -> allow" \
    "echo foo${BS2}${BS1}${NL}cp /tmp/src.txt \"$WT_REPO/pwned-n.txt\"" "$WT_DIR"

# --- PARITY (o): ONE backslash -- the ordinary continuation this fix exists
# to honour, on the same text as (j). Completes the 1/2/3/4 ladder and shows
# (j) denies because of parity, not because of the `cp` token.
assert_allow "cp-mv-continuation (o) PARITY: single \\ + newline joins as before -- one echo, no cp invoked -> allow" \
    "echo foo${BS1}${NL}cp /tmp/src.txt \"$WT_REPO/pwned-o.txt\"" "$WT_DIR"

echo ""
echo -e "${YELLOW}--- qsplit() ESCAPED QUOTE: an unquoted \\\" / \\' opens no span (#8025) ---${NC}"
# =========================================================================
#
# An unquoted `\"` / `\'` is a LITERAL quote character to the real shell -- it
# opens nothing. Before #8025, qsplit()'s `c == DQ || c == SQ` branch had no
# lookback for a preceding backslash, so such a character entered the
# quoted-span branch anyway: the branch scanned forward to the next same-type
# quote ANYWHERE later in the command and copied everything in between
# verbatim as inert quoted data. Every `;`/`&`/`|` in that stretch stopped
# being a separator, so a genuine statement boundary was deleted and the
# following statement's command word never reached toks[1] -- the exact gate
# the cp / mv / sed -i / mkdir write idioms are keyed on. Fail-OPEN: a
# worktree-write-confinement DENY silently became an ALLOW, with no ask and
# no telemetry. Same shape as (j)-(o) above, independent cause (that one was
# the continuation branch, this one the quote branch).
#
# Spelled with explicit named variables for the same reason the parity ladder
# above is: the whole point is the exact number of backslashes in front of
# the quote character, and a miscounted inline escape is precisely the
# reading error these cases exist to catch.
DQC='"'    # one literal double-quote character
SQC="'"    # one literal single-quote character

# CWD is the worktree itself (as in (j)-(o)): a Builder acting from inside
# its own managed worktree and writing out into the main checkout.

# --- SAFETY (p): the reported shape. The escaped `"` must not swallow the
# `;`, so the `cp` is still its own statement and its out-of-worktree
# destination is still seen -> must DENY.
assert_deny "cp-mv-continuation (p) SAFETY: escaped \\\" does not open a span; escaping cp after the ; -> deny" \
    "echo foo${BS1}${DQC}bar; cp /tmp/src.txt ${DQC}$WT_REPO/pwned-p.txt${DQC}" "$WT_DIR"

# --- SAFETY (q): same via an escaped single quote -------------------------
assert_deny "cp-mv-continuation (q) SAFETY: escaped \\' does not open a span; escaping cp after the ; -> deny" \
    "echo foo${BS1}${SQC}bar; cp /tmp/src.txt ${DQC}$WT_REPO/pwned-q.txt${DQC}" "$WT_DIR"

# --- SAFETY (r): same via mv ----------------------------------------------
assert_deny "cp-mv-continuation (r) SAFETY: escaped \\\" then an escaping mv -> deny" \
    "echo foo${BS1}${DQC}bar; mv /tmp/src.txt ${DQC}$WT_REPO/pwned-r.txt${DQC}" "$WT_DIR"

# --- SAFETY (s): same via sed -i -------------------------------------------
assert_deny "cp-mv-continuation (s) SAFETY: escaped \\\" then an escaping sed -i -> deny" \
    "echo foo${BS1}${DQC}bar; sed -i ${SQC}${SQC} ${SQC}s/a/b/${SQC} ${DQC}$WT_REPO/pwned-s.txt${DQC}" "$WT_DIR"

# --- SAFETY (t): same via mkdir --------------------------------------------
assert_deny "cp-mv-continuation (t) SAFETY: escaped \\\" then an escaping mkdir -> deny" \
    "echo foo${BS1}${DQC}bar; mkdir -p ${DQC}$WT_REPO/pwned-dir${DQC}" "$WT_DIR"

# --- CONTROL (u): the identical command with NO escaped quote. It denied
# before #8025 and must keep denying after -- this is the row that proves
# (p)-(t) are about the escaped quote and nothing else.
assert_deny "cp-mv-continuation (u) CONTROL: no escaped quote at all -> deny (unchanged baseline)" \
    "echo foobar; cp /tmp/src.txt ${DQC}$WT_REPO/pwned-u.txt${DQC}" "$WT_DIR"

# --- PARITY (v): TWO backslashes then a quote. The first backslash escapes
# the second (a literal backslash), so the quote has EVEN parity behind it
# and really DOES open a span -- the real shell reads
# `echo foo\` + `"; cp ... pwned-v.txt"` as ONE echo with a quoted argument,
# no cp invoked, nothing written. ALLOW is the correct verdict, and asserting
# it is what proves #8025 discriminates on parity instead of blanket-ignoring
# every quote preceded by a backslash.
assert_allow "cp-mv-continuation (v) PARITY: \\\\\" (escaped backslash, then a REAL opening quote) still opens a span -> allow" \
    "echo foo${BS2}${DQC}; cp /tmp/src.txt $WT_REPO/pwned-v.txt${DQC}" "$WT_DIR"

# --- PARITY (w): THREE backslashes then a quote -- escaped literal
# backslash, then an escaped literal quote. Odd parity again, so the span
# does NOT open and the `;` is live: the cp is a second statement writing
# outside the worktree -> deny. Completes the 1/2/3 ladder.
assert_deny "cp-mv-continuation (w) PARITY: \\\\\\\" (escaped backslash + escaped quote) opens no span -> deny" \
    "echo foo${BS2}${BS1}${DQC}bar; cp /tmp/src.txt ${DQC}$WT_REPO/pwned-w.txt${DQC}" "$WT_DIR"

# --- SAFETY (x): a genuine, fully-quoted span is still inert. The `;` and
# the `cp` here are DATA inside one double-quoted echo argument, no statement
# boundary and no write at all -> allow. Proves #8025 narrowed only the
# PHANTOM span, leaving real quoted-span suppression intact.
assert_allow "cp-mv-continuation (x) SAFETY: a real quoted span keeps its separators inert -> allow" \
    "echo ${DQC}a; cp /tmp/src.txt $WT_REPO/pwned-x.txt${DQC}" "$WT_DIR"

# --- SAFETY (y): an escaped quote inside a path argument of a write whose
# destination is legitimately INSIDE the worktree must not be denied -- the
# new branch emits both bytes verbatim, so the token text downstream is
# unchanged and no phantom write target is manufactured.
assert_allow "cp-mv-continuation (y) SAFETY: escaped quote in a source path, in-worktree destination -> allow" \
    "cp /tmp/a${BS1}${DQC}b.txt $WT_DIR/src/" "$WT_DIR"

echo ""
echo -e "${YELLOW}--- qsplit() ESCAPED CLOSING QUOTE: \\\" INSIDE a \"…\" span (#8166) ---${NC}"
# =========================================================================
#
# Sibling of the (p)-(y) block above, SAME helper, DIFFERENT branch, and NOT
# fixed by #8025. #8025 taught the top-level loop that an UNQUOTED `\"` opens
# no span. This is the other half: the forward scan that looks for the
# CLOSING quote once a span is already open. That scan matched on the quote
# CHARACTER alone, with no backslash-parity question, so `"foo\"bar"` ended
# its span at the ESCAPED quote instead of the real one. The leftover `bar"`
# re-entered the top-level loop as unquoted text and that stray quote opened
# a span of ITS own, running to the next same-type quote anywhere later in
# the command -- swallowing every separator in between. Same fail-OPEN
# outcome as (p)-(t): a worktree-write-confinement DENY became a silent
# ALLOW, no ask, no telemetry.
#
# DIRECTION (why these cases are not optional): unlike #8025's branch, which
# could only ever ADD segment boundaries, this fix EXTENDS a span to its real
# closer -- which makes MORE text inert, the fail-OPEN direction. It is the
# correct parse (real bash reads `"foo\"bar"` as one word), but "correct
# parse" is a claim about the corpus, not a licence: (ac)-(ak) below pin both
# the flips it is allowed to make and the verdicts it must NOT touch.

# CWD is the worktree itself, as in (j)-(y): a Builder acting from inside its
# own managed worktree and writing out into the main checkout.

# --- SAFETY (aa): the reported shape. The escaped `"` is DATA inside the
# span; the span's real closer is the quote after `bar`, so the `;` after it
# is a LIVE separator and the `cp` is its own statement writing outside the
# worktree -> must DENY. Allowed before #8166.
assert_deny "cp-mv-continuation (aa) SAFETY: \\\" inside a \"…\" span does not end it; escaping cp after the ; -> deny" \
    "echo ${DQC}foo${BS1}${DQC}bar${DQC}; cp /tmp/src.txt ${DQC}$WT_REPO/pwned-aa.txt${DQC}" "$WT_DIR"

# --- SAFETY (ab): the mkdir variant from the issue's evidence table --------
assert_deny "cp-mv-continuation (ab) SAFETY: \\\" inside a \"…\" span, escaping mkdir after the ; -> deny" \
    "echo ${DQC}foo${BS1}${DQC}bar${DQC}; mkdir -p ${DQC}$WT_REPO/pwned-ab-dir${DQC}" "$WT_DIR"

# --- SAFETY (ac): same via mv ----------------------------------------------
assert_deny "cp-mv-continuation (ac) SAFETY: \\\" inside a \"…\" span, escaping mv after the ; -> deny" \
    "echo ${DQC}foo${BS1}${DQC}bar${DQC}; mv /tmp/src.txt ${DQC}$WT_REPO/pwned-ac.txt${DQC}" "$WT_DIR"

# --- SAFETY (ad): same via sed -i ------------------------------------------
assert_deny "cp-mv-continuation (ad) SAFETY: \\\" inside a \"…\" span, escaping sed -i after the ; -> deny" \
    "echo ${DQC}foo${BS1}${DQC}bar${DQC}; sed -i ${SQC}${SQC} ${SQC}s/a/b/${SQC} ${DQC}$WT_REPO/pwned-ad.txt${DQC}" "$WT_DIR"

# --- CONTROL (ae): the identical command with NO escaped quote anywhere. It
# denied before #8166 and must keep denying after -- the row that proves
# (aa)-(ad) are about the escaped CLOSING quote and nothing else. (This is
# the issue's own control row.)
assert_deny "cp-mv-continuation (ae) CONTROL: no escaped quote at all -> deny (unchanged baseline)" \
    "echo foobar; cp /tmp/src.txt ${DQC}$WT_REPO/pwned-ae.txt${DQC}" "$WT_DIR"

# --- SAFETY (af): a plain, escape-free double-quoted span must still be
# INERT. The `;` and the `cp` here are data inside one echo argument -- real
# bash runs no cp at all -> allow. Proves the parity scan did not turn every
# quoted span into live text.
assert_allow "cp-mv-continuation (af) SAFETY: an ordinary escape-free \"…\" span stays inert -> allow" \
    "echo ${DQC}a; cp /tmp/src.txt $WT_REPO/pwned-af.txt${DQC}" "$WT_DIR"

# --- PARITY (ag): TWO backslashes before the candidate closer. The first
# escapes the second (a literal backslash), so the quote has EVEN parity
# behind it and really IS the closer: real bash reads `echo "foo\\"` as one
# complete word and then runs the `cp` as a second statement, writing outside
# the worktree -> deny. The ladder partner of (aa); asserting it is what
# proves the scan discriminates on parity rather than skipping every quote
# that happens to follow a backslash.
assert_deny "cp-mv-continuation (ag) PARITY: \\\\\" (escaped backslash, then the REAL closer) ends the span -> deny" \
    "echo ${DQC}foo${BS2}${DQC}; cp /tmp/src.txt ${DQC}$WT_REPO/pwned-ag.txt${DQC}" "$WT_DIR"

# --- PARITY (ah): THREE backslashes -- escaped literal backslash, then an
# escaped literal quote. Odd parity again, so the span does NOT close there
# and runs on to the quote after `bar`; the `;` after THAT is live -> deny.
# Completes the 1/2/3 ladder.
assert_deny "cp-mv-continuation (ah) PARITY: \\\\\\\" inside the span is still escaped data -> deny" \
    "echo ${DQC}foo${BS2}${BS1}${DQC}bar${DQC}; cp /tmp/src.txt ${DQC}$WT_REPO/pwned-ah.txt${DQC}" "$WT_DIR"

# --- SAFETY (ai): SINGLE quotes are deliberately NOT given parity treatment
# -- a backslash has no escaping power inside '…' in real bash, so the quote
# after it genuinely closes the span. Real bash runs
# `echo 'foo\'` then `bar; cp … pwned-ai.txt` -- the cp IS a live statement
# writing outside the worktree -> must still deny. If the parity rule were
# (wrongly) applied to SQ too, the span would run past its real end and
# swallow this `;`.
assert_deny "cp-mv-continuation (ai) SAFETY: \\' inside a '…' span DOES close it (no parity for SQ) -> deny" \
    "echo ${SQC}foo${BS1}${SQC}bar; cp /tmp/src.txt ${DQC}$WT_REPO/pwned-ai.txt${DQC}" "$WT_DIR"

# --- SAFETY (aj): a span with an escaped quote in it whose FOLLOWING
# statement writes legitimately INSIDE the worktree must not be denied. The
# extended span changes where the boundary is, not whether in-worktree writes
# are allowed -- guards against the fix manufacturing a phantom write target.
assert_allow "cp-mv-continuation (aj) SAFETY: \\\" span followed by an IN-worktree cp -> allow" \
    "echo ${DQC}foo${BS1}${DQC}bar${DQC}; cp /tmp/src.txt $WT_DIR/src/" "$WT_DIR"

# --- (ak) UNCHANGED-VERDICT PIN: a double-quoted span in which the ONLY
# remaining same-type quote is escaped. The parity scan finds no unescaped
# closer, so it newly routes this input into qsplit()'s pre-existing `ci == 0`
# fallback (emit the stray opening quote, keep the separators live) instead of
# closing the span at the escaped quote. That re-route must not change the
# end-to-end verdict, and it does not: allow before #8166, allow after.
#
# ALLOW is the correct answer here and is NOT a suppressed deny: the input is
# unterminated to the real shell too -- `bash -n` reports "unexpected EOF
# while looking for matching \"" and runs NOTHING, so there is no write to
# confine. (The allow is produced downstream of qsplit anyway: mask_ws() sees
# the unterminated span and masks every following space, so the `cp` never
# splits into tokens. That is mask_ws()'s own unterminated-quote behaviour,
# untouched by this fix -- qsplit() itself does split this input correctly,
# verified directly on the helper.)
#
# Note there is deliberately no quoting on the cp destination: a quote there
# would be an unescaped closer and this would stop being the unterminated
# case it exists to pin.
assert_allow "cp-mv-continuation (ak) PIN: \"…\\\" with no unescaped closer -- unrunnable by bash, verdict unchanged -> allow" \
    "echo ${DQC}foo${BS1}${DQC}bar; cp /tmp/src.txt $WT_REPO/pwned-ak.txt" "$WT_DIR"

echo ""
echo -e "${YELLOW}--- mask_ws()/mask_gt() BACKTICK SPAN: a quote inside \`…\` is data (#8211) ---${NC}"
# =========================================================================
#
# Third sibling of the (p)-(y) / (aa)-(ak) blocks, and the one that is NOT in
# qsplit() at all. qsplit() segments every input below correctly -- its
# has_live_subst() check sees the backtick and keeps the separators live -- so
# the statement boundary reaches mask_ws() intact. mask_ws()/mask_gt() then
# lost it: they modelled three quote states (unquoted / single / double) and
# had NO branch for a backtick, so the `"` inside an unquoted `…` span opened
# a span of its own running to the next `"` in the command -- the opening
# quote of the `cp` destination -- and every space between them was masked.
# The `cp` segment then split into ONE token, `toks[1]` was never `cp`, and
# every cp / mv / sed -i / mkdir branch of extract_write_targets() was
# skipped. Fail-OPEN, measured: a worktree-write-confinement DENY became a
# silent ALLOW while real bash ran the write (the substitution itself errors,
# but the `;` after it is a live separator and the second statement still
# executes).
#
# DIRECTION (why these cases are not optional): suppressing a quote toggle
# changes WHICH whitespace is masked, and it is reachable in BOTH directions
# -- masking less splits more tokens (fail-closed), masking more merges them
# and can hide a command word (fail-open). (as)-(aw) pin both edges.
BTC='`'    # one literal backtick character

# CWD is the worktree itself, as in (j)-(ak): a Builder acting from inside its
# own managed worktree and writing out into the main checkout.

# --- SAFETY (al): the issue's first fixture. The `"` is DATA inside the
# backtick span, so the `;` is live and the `cp` is its own statement writing
# outside the worktree -> must DENY. Allowed before #8211.
assert_deny "cp-mv-continuation (al) SAFETY: \" inside a \`…\` span does not open one; escaping cp after the ; -> deny" \
    "echo ${BTC}${DQC}${BTC}; cp /tmp/src.txt ${DQC}$WT_REPO/pwned-al.txt${DQC}" "$WT_DIR"

# --- SAFETY (am): the issue's second fixture, single quote inside the span --
assert_deny "cp-mv-continuation (am) SAFETY: ' inside a \`…\` span does not open one -> deny" \
    "echo ${BTC}${SQC}${BTC}; cp /tmp/src.txt ${DQC}$WT_REPO/pwned-am.txt${DQC}" "$WT_DIR"

# --- SAFETY (an): the issue's third fixture -- the span does not have to
# start the word for the mask to go wrong.
assert_deny "cp-mv-continuation (an) SAFETY: a\`\"\` (span mid-word) -> deny" \
    "echo a${BTC}${DQC}${BTC}; cp /tmp/src.txt ${DQC}$WT_REPO/pwned-an.txt${DQC}" "$WT_DIR"

# --- CONTROL (ao): the identical command with no backtick anywhere. It denied
# before #8211 and must keep denying after -- the row that proves (al)-(an)
# are about the backtick span and nothing else. (The issue's own control row.)
assert_deny "cp-mv-continuation (ao) CONTROL: no backtick at all -> deny (unchanged baseline)" \
    "echo foobar; cp /tmp/src.txt ${DQC}$WT_REPO/pwned-ao.txt${DQC}" "$WT_DIR"

# --- SAFETY (ap)/(aq)/(ar): the same span ahead of the other three toks[1]-
# keyed write idioms, so the fix is proven at the gate they all share.
assert_deny "cp-mv-continuation (ap) SAFETY: \`\"\` span, escaping mv after the ; -> deny" \
    "echo ${BTC}${DQC}${BTC}; mv /tmp/src.txt ${DQC}$WT_REPO/pwned-ap.txt${DQC}" "$WT_DIR"

assert_deny "cp-mv-continuation (aq) SAFETY: \`\"\` span, escaping mkdir after the ; -> deny" \
    "echo ${BTC}${DQC}${BTC}; mkdir -p ${DQC}$WT_REPO/pwned-aq-dir${DQC}" "$WT_DIR"

assert_deny "cp-mv-continuation (ar) SAFETY: \`\"\` span, escaping sed -i after the ; -> deny" \
    "echo ${BTC}${DQC}${BTC}; sed -i ${SQC}${SQC} ${SQC}s/a/b/${SQC} ${DQC}$WT_REPO/pwned-ar.txt${DQC}" "$WT_DIR"

# --- PARITY (as): an ESCAPED backtick opens no span. mask_ws()'s pre-existing
# `esc` flag (#8025) consumes it before the new branch is reached, which is the
# same even/odd parity rule has_live_subst() (#7498) applies to the same
# question. The destination is a QUOTED path containing a literal space on
# purpose: that is the #4934 contract the escape has to preserve -- if the
# escaped backtick wrongly opened a span, the destination's `"` would not open
# one either, the space would split the token, and the surviving fragment
# (`as.txt"`) would resolve as a RELATIVE path inside the acting worktree and
# silently ALLOW. Real bash prints a literal backtick and runs the cp -> deny.
assert_deny "cp-mv-continuation (as) PARITY: \\\` opens no span; quoted dest with a space still masked -> deny" \
    "echo ${BS1}${BTC}x; cp /tmp/src.txt ${DQC}$WT_REPO/pwned as.txt${DQC}" "$WT_DIR"

# --- PARITY (at): the ladder partner of (as) -- the SAME text with an
# UNESCAPED backtick. The span is unterminated, so `btick` stays set to the end
# of the buffer, no later quote opens a span, and LESS whitespace is masked:
# the fail-CLOSED direction. ALLOW is the correct answer and is not a
# suppressed deny -- `bash -n` rejects this input outright ("unexpected EOF
# while looking for matching \`"), so nothing runs and there is no write to
# confine. It DENIED before #8211; this is a false positive the fix removes,
# and asserting it is what proves the branch discriminates on the escape.
assert_allow "cp-mv-continuation (at) PARITY: unterminated \`…\` span -- unrunnable by bash -> allow" \
    "echo ${BTC}x; cp /tmp/src.txt ${DQC}$WT_REPO/pwned at.txt${DQC}" "$WT_DIR"

# --- SAFETY (au): the same backtick span followed by a write that is
# legitimately INSIDE the worktree must not be denied. The fix changes which
# whitespace is masked, not whether in-worktree writes are allowed -- guards
# against it manufacturing a phantom write target.
assert_allow "cp-mv-continuation (au) SAFETY: \`\"\` span followed by an IN-worktree cp -> allow" \
    "echo ${BTC}${DQC}${BTC}; cp /tmp/src.txt $WT_DIR/src/" "$WT_DIR"

# --- PIN (av): mask_ws() must still mask whitespace inside an ORDINARY quoted
# span -- the #4934 contract this whole helper exists for. Without it the
# target splits at the space, the fragment `file.sh"` resolves relative to the
# worktree and the write into the main checkout is allowed. No backtick is
# involved, so the new branch must leave it completely alone -> deny.
assert_deny "cp-mv-continuation (av) PIN: quoted write target containing a space is still masked (#4934) -> deny" \
    "echo x > ${DQC}$WT_REPO/evil file.sh${DQC}" "$WT_DIR"

# --- PIN (aw): mask_gt() gets the same span state, and a `>` INSIDE the span
# stays LIVE -- it really is a redirection for the substituted command, and
# real bash writes the file. Masking it would drop a genuine write target, so
# this pins the one thing the mask_gt() half must NOT do -> deny.
assert_deny "cp-mv-continuation (aw) PIN: a > inside a \`…\` span is still a live redirect -> deny" \
    "echo ${BTC}cat /tmp/a > $WT_REPO/pwned-aw.txt${BTC}" "$WT_DIR"

echo ""
echo -e "${YELLOW}--- qsplit() CUT INSIDE AN UNQUOTED \$( … ) BODY displaces the cp/mv destination (#16861) ---${NC}"
# =========================================================================
#
# Fourth sibling, and the mirror image of the three above: (p)-(aw) each pin
# a statement boundary qsplit() DELETED. This one is about a boundary it
# creates in the wrong place. qsplit() has no `$(` branch, so a `;` / `&` /
# `|` / newline inside an unquoted `$( … )` command substitution is emitted
# as a statement boundary. That cut is load-bearing -- `echo $(x; cp a b)` is
# judged only because the cut hands `cp a b` to the scanners as its own
# segment (#16827) -- but it takes the OUTER command with it:
#
#     cp /tmp/a $(echo x; :) MAIN/oos/
#
# is cut into `cp /tmp/a $(echo x` and ` :) MAIN/oos/`. The cp/mv scan takes
# its destination from the LAST non-flag argument of a segment, which in
# segment 1 is now `x` -- a relative path inside the worktree -- and
# `MAIN/oos/` sits in segment 2, whose command word is `:)`. Fail-OPEN,
# measured: from a `.loom-managed` worktree the copy into the main checkout
# was ALLOWED, no ask, no telemetry, while real bash runs it as ONE command
# writing into `MAIN/oos/`.
#
# The #4921 floor (a `$`-led target fails closed) reached only the spellings
# whose FIRST inner command is one word: `$(true; echo)` leaves `$(true` in
# the destination slot. With `echo x; :` that slot holds `x`.
#
# THE FIX IS AN OUTER-VIEW PASS, NOT A SMARTER CUT (the cut cannot be removed,
# see above): extract_write_targets() runs the same scanner over an OUTER VIEW
# of the command -- dollarparen_outer_view() in the guard, every outermost
# `$( … )` body collapsed to `$(_)` when any body holds a separator -- so the
# row above reaches the cp/mv scan as `cp /tmp/a $(_) MAIN/oos/` (one command,
# internal operands opaque), and `MAIN/oos/` is judged and named. The
# first pass is unchanged, so the inner commands the cut exposes still reach
# the scanners: (cj)/(ck) pin that. (bq)/(br) are the same cut behind a
# `case` construct in the body, bare or behind the head of a compound command.
#
# DIRECTION (why these cases are not optional): the fourth pass only ADDS
# targets, so it can only turn an allow into a deny. The false DENY is
# therefore the edge to pin: (cl)-(cq) allowed before #16861 and must keep
# allowing. Each of (cl)-(co) would gain a phantom target if the walker
# masked a separator that is really OUTSIDE the body -- a level that never
# closes, a `$(` inside single quotes, an escaped `\$(`, the `;` of a
# subshell -- and (cp)/(cq) are the ordinary in-worktree / read-from-main
# shapes the pass must leave alone.

# CWD is the worktree itself, on the issue's fixture: a LINKED worktree, so
# the main checkout it belongs to is the one the confinement rule names.
WT16861_MAIN=$(make_wt_repo_linked)
WT16861_DIR="$WT16861_MAIN/.loom/worktrees/issue-1"
mkdir -p "$WT16861_MAIN/oos"
# What the deny has to say: the REAL destination, under the MAIN checkout.
_16861_NAMED="${WT16861_MAIN}/oos' resolves to the main repository checkout"

# --- CONTROL (ax): the issue's first row. No substitution at all -- the plain
# escaping cp. Denied before #16861 and must keep denying.
assert_deny "cp-mv-continuation (ax) CONTROL: plain cp into the main checkout -> deny (unchanged baseline)" \
    "cp /tmp/a $WT16861_MAIN/oos/a" "$WT16861_DIR"

# --- SAFETY (ay): the issue's second row, the reported shape. Allowed before
# #16861; now denied, and the deny names the directory rather than a fragment
# of the substitution.
assert_deny_reason_matches "cp-mv-continuation (ay) SAFETY: ';' inside an unquoted \$( … ) ahead of the destination denies, naming it" \
    'cp /tmp/a $(echo x; :) '"$WT16861_MAIN"'/oos/' "$_16861_NAMED" "$WT16861_DIR"

# --- SAFETY (az): the issue's third row. A path INSIDE the body is not the
# destination; the directory operand after the substitution is what is judged.
assert_deny_reason_matches "cp-mv-continuation (az) SAFETY: an absolute path INSIDE the \$( … ) is not judged; the directory after it is named" \
    'cp /tmp/a $(echo /etc/hosts; :) '"$WT16861_MAIN"'/oos/' "$_16861_NAMED" "$WT16861_DIR"

# --- CONTROL (ba)-(bc): the issue's three DENY controls. Each denies through
# the #4921 floor in the first pass, before the outer-view scan.
assert_deny "cp-mv-continuation (ba) CONTROL: double-quoted \$( … ) ahead of the destination still denies" \
    'cp /tmp/a "$(echo x; :)" '"$WT16861_MAIN"'/oos/' "$WT16861_DIR"
assert_deny "cp-mv-continuation (bb) CONTROL: a one-word first inner command (\$(true; echo)) still denies (#4921)" \
    'cp /tmp/a $(true; echo) '"$WT16861_MAIN"'/oos/' "$WT16861_DIR"
assert_deny "cp-mv-continuation (bc) CONTROL: '> \$( … )' operand ahead of the destination still denies (#4921)" \
    'cp /tmp/a > $(echo /tmp/log; :) '"$WT16861_MAIN"'/b' "$WT16861_DIR"

# --- CONTROL (bd): the issue's ALLOW row. The destination is outside the
# main checkout and outside the worktree: allowed before, allowed after.
assert_allow "cp-mv-continuation (bd) CONTROL: destination after a \$( … ) that lands outside the main checkout -> allow" \
    'cp /tmp/a $(echo /tmp/x) /tmp/outside-16861/' "$WT16861_DIR"

# --- SAFETY (be)-(bj): every other separator qsplit() cuts on, each inside
# the body, each displacing the destination the same way.
assert_deny_reason_matches "cp-mv-continuation (be) SAFETY: '|' inside an unquoted \$( … ) denies, naming the destination" \
    'cp /tmp/a $(echo x | cat) '"$WT16861_MAIN"'/oos/' "$_16861_NAMED" "$WT16861_DIR"
assert_deny_reason_matches "cp-mv-continuation (bf) SAFETY: '&&' inside an unquoted \$( … ) denies, naming the destination" \
    'cp /tmp/a $(echo x && echo y) '"$WT16861_MAIN"'/oos/' "$_16861_NAMED" "$WT16861_DIR"
assert_deny_reason_matches "cp-mv-continuation (bg) SAFETY: '&' (background) inside an unquoted \$( … ) denies, naming the destination" \
    'cp /tmp/a $(sleep 1 & echo x) '"$WT16861_MAIN"'/oos/' "$_16861_NAMED" "$WT16861_DIR"
# (bh) is a CONTROL: its first fragment, `"$(echo x`, is `$`-led, so the
# first pass already fails closed on it (#4921) and keeps the reason.
assert_deny "cp-mv-continuation (bh) CONTROL: '|' inside a double-quoted \$( … ) still denies (#4921)" \
    'cp /tmp/a "$(echo x | cat)" '"$WT16861_MAIN"'/oos/' "$WT16861_DIR"
assert_deny_reason_matches "cp-mv-continuation (bi) SAFETY: a newline inside an unquoted \$( … ) denies, naming the destination" \
    "cp /tmp/a \$(echo x${NL}:) $WT16861_MAIN/oos/" "$_16861_NAMED" "$WT16861_DIR"
assert_deny_reason_matches "cp-mv-continuation (bj) SAFETY: mv twin of (ay) denies, naming the destination" \
    'mv /tmp/a $(echo x; :) '"$WT16861_MAIN"'/oos/' "$_16861_NAMED" "$WT16861_DIR"

# --- SAFETY (bk): a RELATIVE destination after the cut, resolved through a
# tracked `cd` into the main checkout. The first pass sees a ONE-argument cp
# (`cp $(x` -- nothing but the command word and one fragment), so it emits
# nothing for it and this deny can only come from the outer-view scan. It also
# proves that pass threads the cwd the way the first one does.
assert_deny_reason_matches "cp-mv-continuation (bk) SAFETY: relative destination after the cut under a cd into the main checkout -> deny" \
    'cd '"$WT16861_MAIN"'/oos && cp $(x; q) b' "${WT16861_MAIN}/oos/b' resolves to the main repository checkout" "$WT16861_DIR"

# --- SAFETY (bl)-(bo): the body closes on ITS paren. In each row the paren
# that would close it early sits inside quotes, arithmetic or a nested
# backtick, and the real closer comes after a `;`. Closing early leaves that
# `;` live and the destination stranded in the next segment -- the (ay) bug
# again -- so each of these allowed before #16861 too.
assert_deny_reason_matches "cp-mv-continuation (bl) SAFETY: ')' inside double quotes in the body does not close it -> deny" \
    'cp /tmp/a $(echo ")"; echo x) '"$WT16861_MAIN"'/oos/' "$_16861_NAMED" "$WT16861_DIR"
assert_deny_reason_matches "cp-mv-continuation (bm) SAFETY: ')' inside single quotes in the body does not close it -> deny" \
    "cp /tmp/a \$(echo ')'; echo x) $WT16861_MAIN/oos/" "$_16861_NAMED" "$WT16861_DIR"
assert_deny_reason_matches "cp-mv-continuation (bn) SAFETY: a nested \$( … ) with its own ';' does not close the outer body -> deny" \
    'cp /tmp/a $(echo x $(echo p q; r); echo z) '"$WT16861_MAIN"'/oos/' "$_16861_NAMED" "$WT16861_DIR"
assert_deny_reason_matches "cp-mv-continuation (bo) SAFETY: '\$(( … ))' arithmetic in the body balances; the ';' after it does not cut -> deny" \
    'cp /tmp/a $(echo $((1 + 1)); echo x) '"$WT16861_MAIN"'/oos/' "$_16861_NAMED" "$WT16861_DIR"

# --- SAFETY (bp): a backtick inside the body hides a ')'. Parsed lazily, it
# is opaque to the next backtick, so that paren cannot close the body early.
assert_deny_reason_matches "cp-mv-continuation (bp) SAFETY: ')' inside a backtick span in the body does not close it -> deny" \
    'cp /tmp/a $(echo `)`; echo x) '"$WT16861_MAIN"'/oos/' "$_16861_NAMED" "$WT16861_DIR"

# --- SAFETY (bq): a `case` construct in the body. bash does not read the `)`
# after `in` as the end of the substitution, so neither may the walker: read
# that way the body closed at `x)`, the `;;` stayed a live boundary and the
# destination was stranded after `esac)`. Allowed before #16861.
assert_deny_reason_matches "cp-mv-continuation (bq) SAFETY: the ')' after 'in' of a case in the body ends a pattern, not the body -> deny" \
    'cp /tmp/a $(case x in x) echo n;; esac) '"$WT16861_MAIN"'/oos/' "$_16861_NAMED" "$WT16861_DIR"
# --- SAFETY (br): several branches, a glob pattern, and a quoted word after
# `case` -- one body, closed by its own paren.
assert_deny_reason_matches "cp-mv-continuation (br) SAFETY: a case with a '*' branch in the body -> deny" \
    'cp /tmp/a $(case "$OSTYPE" in darwin*) echo n;; *) echo m;; esac) '"$WT16861_MAIN"'/oos/' "$_16861_NAMED" "$WT16861_DIR"

# --- SAFETY (bu)/(bv): the same `case` behind the head of a compound command,
# or `!`. Those words keep the NEXT word in command position, so the `case`
# is still recognised as one. Each allowed before #16861.
assert_deny_reason_matches "cp-mv-continuation (bu) SAFETY: a case after 'then' inside the body -> deny" \
    'cp /tmp/a $(if true; then case x in x) echo n;; esac; fi) '"$WT16861_MAIN"'/oos/' "$_16861_NAMED" "$WT16861_DIR"
assert_deny_reason_matches "cp-mv-continuation (bv) SAFETY: a case after 'do' and after '!' inside the body -> deny" \
    'cp /tmp/a $(for i in 1; do ! case $i in 1) echo n;; esac; done) '"$WT16861_MAIN"'/oos/' "$_16861_NAMED" "$WT16861_DIR"

# --- SAFETY (bs)/(bt): allowed before #16861, must keep allowing.
# (bs) `case`, `in` and `esac` are three ORDINARY WORDS here -- `case` is not
#      a command word -- so no pattern list opens. If one did, the `)` after
#      `:` would end a "pattern" instead of the body, the body would never
#      close, and the `;` before `echo "<main>/oos/y"` would be masked into
#      the cp: a phantom destination, a false deny.
assert_allow "cp-mv-continuation (bs) SAFETY: case / in / esac as plain words open no pattern list -> allow" \
    'cp /tmp/a $(echo case in esac; :) /tmp/outside-16861/; echo "'"$WT16861_MAIN"'/oos/y"' "$WT16861_DIR"
# (bt) the ordinary legitimate shape: a destination computed by a case, under
#      a literal directory outside the main checkout.
assert_allow "cp-mv-continuation (bt) SAFETY: a destination computed by a case in the body, under a literal /tmp directory -> allow" \
    'cp /tmp/a /tmp/outside-16861/$(case $OSTYPE in darwin*) echo mac;; *) echo linux;; esac)' "$WT16861_DIR"

# --- SAFETY (cj): the cut still EXPOSES the inner command (#16827 -- the
# constraint the fix lives under). A write idiom after the first separator in
# the body reaches the scanners as its own segment, before and after #16861.
assert_deny "cp-mv-continuation (cj) PIN: a cp INSIDE the body, after its first ';', is still judged -> deny" \
    'echo $(x; cp /tmp/a '"$WT16861_MAIN"'/oos/inner")' "$WT16861_DIR"
assert_deny "cp-mv-continuation (ck) PIN: a sed -i INSIDE the body, after its first ';', is still judged -> deny" \
    'echo $(x; sed -i s/a/b/ '"$WT16861_MAIN"'/oos/f)' "$WT16861_DIR"

# --- SAFETY (cl)-(co): allowed before #16861, must keep allowing. Each of
# (cl) and (co) run the outer-view scan. The other two keep a quoted or
# escaped dollar sign literal. All four preserve the outer statement boundary.
# (cl) the body closes on its `)`: the `;` after it is a real boundary, so
#     `echo "<main>/oos/y"` is a second statement, not a cp destination.
assert_allow "cp-mv-continuation (cl) SAFETY: ';' after the closing ')' still splits -> allow" \
    'cp /tmp/a $(echo x; :) /tmp/outside-16861/; echo "'"$WT16861_MAIN"'/oos/y"' "$WT16861_DIR"
# (cm) a `$(` inside single quotes is text: it opens nothing, so nothing after
#      it is inside a body.
assert_allow "cp-mv-continuation (cm) SAFETY: \$( inside single quotes opens no body -> allow" \
    'echo '\''$(foo; bar'\''; cp /tmp/a /tmp/outside-16861/; echo "'"$WT16861_MAIN"'/oos/y"' "$WT16861_DIR"
# (cn) an escaped `\$(` is text.
assert_allow "cp-mv-continuation (cn) SAFETY: escaped \$( opens no body -> allow" \
    'echo \$(foo; bar; cp /tmp/a /tmp/outside-16861/; echo "'"$WT16861_MAIN"'/oos/y"' "$WT16861_DIR"
# (co) a subshell's own `;` is a statement boundary: a bare `(` is not a body.
assert_allow "cp-mv-continuation (co) SAFETY: ';' inside a subshell after the body still splits -> allow" \
    'echo $(echo p; q); ( tee /tmp/outside-16861/f ; echo "'"$WT16861_MAIN"'/oos/y" )' "$WT16861_DIR"
# (cp) the ordinary in-worktree destination after the cut.
assert_allow "cp-mv-continuation (cp) SAFETY: destination after the cut, inside the worktree -> allow" \
    'cp /tmp/a $(echo x; :) src/' "$WT16861_DIR"
# (cq) a SOURCE in the main checkout is a read, not a write.
assert_allow "cp-mv-continuation (cq) SAFETY: a main-checkout SOURCE before the body, destination outside -> allow" \
    'cp '"$WT16861_MAIN"'/oos/a $(echo x; :) /tmp/outside-16861/' "$WT16861_DIR"

# --- (cs)-(cw) a file READ inside the substitution is not an outer write
# target (review of #16895). `src/` is the literal prefix; the fallback reads
# the main checkout's VERSION. Allowed on base, must stay allowed.
_16861_RD='$(cat local-version 2>/dev/null || cat '"$WT16861_MAIN"'/VERSION)'
assert_allow "cp-mv-continuation (cs) cp: read inside a destination substitution -> allow" \
    "cp source src/$_16861_RD" "$WT16861_DIR"
assert_allow "cp-mv-continuation (ct) mv twin of (cs) -> allow" \
    "mv source src/$_16861_RD" "$WT16861_DIR"
assert_allow "cp-mv-continuation (cu) mkdir -p twin of (cs) -> allow" \
    "mkdir -p src/$_16861_RD" "$WT16861_DIR"
assert_allow "cp-mv-continuation (cv) tee twin of (cs) -> allow" \
    "echo x | tee src/$_16861_RD" "$WT16861_DIR"
assert_allow "cp-mv-continuation (cw) sed -i twin of (cs) -> allow" \
    "sed -i s/a/b/ src/$_16861_RD" "$WT16861_DIR"

# --- (cx)-(dn) GNU `-t` / `--target-directory`: the option names the
# destination directory. A copy reads its source list. A move removes its
# sources, so the guard must be able to resolve where they are.
_16861_SRC='$(cat files.local 2>/dev/null || cat files.default)'
assert_allow "cp-mv-continuation (cx) cp -t src/ with \$( … ) source list -> allow" \
    "cp -t src/ $_16861_SRC" "$WT16861_DIR"
assert_deny_reason_matches "cp-mv-continuation (cy) mv -t src/ with \$( … ) source list -> deny unresolved move source" \
    "mv -t src/ $_16861_SRC" 'write target .*unexpanded shell variable' "$WT16861_DIR"
assert_allow "cp-mv-continuation (cz) cp --target-directory src/ with \$( … ) source list -> allow" \
    "cp --target-directory src/ $_16861_SRC" "$WT16861_DIR"
assert_deny_reason_matches "cp-mv-continuation (da) mv --target-directory src/ with \$( … ) source list -> deny unresolved move source" \
    "mv --target-directory src/ $_16861_SRC" 'write target .*unexpanded shell variable' "$WT16861_DIR"
assert_allow "cp-mv-continuation (db) cp -tsrc/ with literal source + \$( … ) source -> allow" \
    "cp -tsrc/ report.txt $_16861_SRC" "$WT16861_DIR"
assert_deny_reason_matches "cp-mv-continuation (dc) mv -tsrc/ with literal source + \$( … ) source -> deny unresolved move source" \
    "mv -tsrc/ report.txt $_16861_SRC" 'write target .*unexpanded shell variable' "$WT16861_DIR"
assert_allow "cp-mv-continuation (dd) cp --target-directory=src/ with literal source + \$( … ) source -> allow" \
    "cp --target-directory=src/ report.txt $_16861_SRC" "$WT16861_DIR"
assert_deny_reason_matches "cp-mv-continuation (de) mv --target-directory=src/ with literal source + \$( … ) source -> deny unresolved move source" \
    "mv --target-directory=src/ report.txt $_16861_SRC" 'write target .*unexpanded shell variable' "$WT16861_DIR"
assert_allow "cp-mv-continuation (df) cp -rt src/ and -rtsrc/ clustered short flags -> allow" \
    "cp -rt src/ $_16861_SRC && cp -rtsrc/ report.txt $_16861_SRC" "$WT16861_DIR"
assert_deny_reason_matches "cp-mv-continuation (dg) mv -t src/ -- with \$( … ) source list -> deny unresolved move source" \
    "mv -t src/ -- $_16861_SRC" 'write target .*unexpanded shell variable' "$WT16861_DIR"
assert_deny_reason_matches "cp-mv-continuation (dh) SAFETY: cp -t MAIN/oos/ with \$( … ) source denies, naming MAIN/oos" \
    "cp -t $WT16861_MAIN/oos/ $_16861_SRC" "$_16861_NAMED" "$WT16861_DIR"
assert_deny_reason_matches "cp-mv-continuation (di) SAFETY: mv -t MAIN/oos/ with \$( … ) source denies, naming MAIN/oos" \
    "mv -t $WT16861_MAIN/oos/ $_16861_SRC" "$_16861_NAMED" "$WT16861_DIR"
assert_deny_reason_matches "cp-mv-continuation (dj) SAFETY: cp -tMAIN/oos/ attached form denies, naming MAIN/oos" \
    "cp -t$WT16861_MAIN/oos/ report.txt $_16861_SRC" "$_16861_NAMED" "$WT16861_DIR"
assert_deny_reason_matches "cp-mv-continuation (dk) SAFETY: cp --target-directory MAIN/oos/ denies, naming MAIN/oos" \
    "cp --target-directory $WT16861_MAIN/oos/ $_16861_SRC" "$_16861_NAMED" "$WT16861_DIR"
assert_deny_reason_matches "cp-mv-continuation (dl) SAFETY: mv --target-directory=MAIN/oos/ attached form denies, naming MAIN/oos" \
    "mv --target-directory=$WT16861_MAIN/oos/ report.txt $_16861_SRC" "$_16861_NAMED" "$WT16861_DIR"
assert_deny_reason_matches "cp-mv-continuation (dm) SAFETY: cp \$( … ) -t MAIN/oos/ (option after source) denies, naming MAIN/oos" \
    'cp $(echo x; :) -t '"$WT16861_MAIN"'/oos/' "$_16861_NAMED" "$WT16861_DIR"
assert_deny_reason_matches "cp-mv-continuation (dn) SAFETY: '--' ends options so a later '-t' does not spoof target-directory -> deny" \
    "cp /tmp/a -- -t /tmp/outside-16861/ $WT16861_MAIN/oos/" "$_16861_NAMED" "$WT16861_DIR"

# Copy a fixture from the main checkout into the worktree. A suffix
# resembling a directory option must leave the source in its read role.
for flag in -S -bS --su --suf --suff --suffi --suffix; do
    assert_allow "cp $flag consumes an option-looking backup suffix" \
        "cp $flag -t $WT16861_MAIN/reference.txt src/" "$WT16861_DIR"
done
assert_allow "cp consumes a quoted suffix flag across a redirection" \
    "cp '-S' 2>/dev/null --target-directory $WT16861_MAIN/reference.txt src/" "$WT16861_DIR"
assert_allow "cp consumes -- as a suffix before a real directory option" \
    "cp -S -- -t src/ $WT16861_MAIN/reference.txt" "$WT16861_DIR"
assert_allow "cp attached suffix leaves the next directory option active" \
    "cp --suffix=.bak -t src/ $WT16861_MAIN/reference.txt" "$WT16861_DIR"
for tool in cp mv; do
    for suffix in "-t$WT16861_MAIN/metadata" "--target-directory=$WT16861_MAIN/metadata"; do
        assert_allow "$tool treats a directory-looking attached spelling as suffix data" \
            "$tool -S $suffix report.txt src/" "$WT16861_DIR"
    done
done
# These rows are input to the guard only. The source cannot exist, and the
# expected reason identifies the directory the parser selected.
for args in '-S -t' '-bS -t' '--suffix -t' '-S -tfoo' '-S --target-directory=foo'; do
    assert_deny_reason_matches "cp selects the final fixture directory with $args" \
        "cp $args /dev/null/fixture $WT16861_MAIN/oos/" "$_16861_NAMED" "$WT16861_DIR"
done
assert_deny_reason_matches "mv selects the final fixture directory with a spaced suffix" \
    "mv -S -t /dev/null/fixture $WT16861_MAIN/oos/" "$_16861_NAMED" "$WT16861_DIR"
assert_deny_reason_matches "cp selects the explicit fixture directory following a suffix" \
    "cp -S -- -t $WT16861_MAIN/oos/ /dev/null/fixture" "$_16861_NAMED" "$WT16861_DIR"
assert_deny_reason_matches "cp preserves the final operand in POSIX option order" \
    "POSIXLY_CORRECT=1 cp /dev/null/fixture -S $WT16861_MAIN/oos/" "$_16861_NAMED" "$WT16861_DIR"
for option in '--sparse auto' '--sp auto' '--no-preserve mode' '--no-p mode'; do
    assert_deny_reason_matches "cp keeps the fixture destination before trailing $option" \
        "cp /dev/null/fixture $WT16861_MAIN/oos/ $option" "$_16861_NAMED" "$WT16861_DIR"
done

# The attached target-directory option is classified after shell quote
# removal, so a quoted or abbreviated spelling still names the destination
# (#16895 review). cp and mv are both checked; the destination is outside the
# worktree, so a destination the scanner omits would be allowed.
for tool in cp mv; do
    for opt in "\"--target-directory=$WT16861_MAIN/oos/\"" "'--target-directory=$WT16861_MAIN/oos/'" \
               "--target-directory=\"$WT16861_MAIN/oos/\"" "\"--target=$WT16861_MAIN/oos/\"" \
               "--target=$WT16861_MAIN/oos/" "\"-t$WT16861_MAIN/oos/\"" "-t\"$WT16861_MAIN/oos/\""; do
        assert_deny_reason_matches "$tool quoted/abbreviated attached directory option $opt names the destination" \
            "$tool alpha beta $opt" "$_16861_NAMED" "$WT16861_DIR"
    done
done
assert_deny_reason_matches "cp quoted --target-directory with an expansion still names the destination" \
    "D=$WT16861_MAIN/oos; cp alpha beta \"--target-directory=\$D/\"" "$_16861_NAMED" "$WT16861_DIR"
# A later masked print statement must not re-judge an earlier permitted write
# without the assignment its eval body made (#16890).
_16890_CMD='eval "$(cat <<EOF
X=/tmp
EOF
)"
cat > "$X/y.txt"
printf "%s\n" "$(printf first; printf second)"'
assert_allow "an eval-body assignment still resolves a later write after a trailing masked print" \
    "$_16890_CMD" "$WT16861_DIR"

# The guard receives these as text. Paths in the temporary main checkout
# represent protected fixtures, and the harness never executes a file move.
protected_source="$WT16861_MAIN/reference.txt"
source_reason="reference.txt' resolves to the main repository checkout"
assert_allow "mv checks each local source with a leading directory option" \
    'mv -t output first "second file" third' "$WT16861_DIR"
assert_allow "mv checks a local basename without treating the substitution read as a source" \
    'mv -t output "src/$(cat '"$protected_source"')"' "$WT16861_DIR"
assert_allow "cp reads a protected source with a leading directory option" \
    "cp --target-directory=output first '$protected_source' third" "$WT16861_DIR"
assert_deny_reason_matches "mv checks a middle source with an explicit destination" \
    "mv --target-directory=output first '$protected_source' third" "$source_reason" "$WT16861_DIR"
assert_deny_reason_matches "mv checks the source of a two-operand rename" \
    "mv '$protected_source' output" "$source_reason" "$WT16861_DIR"
for tool in cp mv; do
    for option in '-t output' '-toutput' '--target-directory=output'; do
        assert_deny_reason_matches "$tool checks the POSIX destination after $option" \
            "POSIXLY_CORRECT=1 $tool first $option '$WT16861_MAIN/oos/'" "$_16861_NAMED" "$WT16861_DIR"
    done
    assert_deny_reason_matches "$tool checks the GNU directory after the first operand" \
        "$tool first -t '$WT16861_MAIN/oos/' last" "$_16861_NAMED" "$WT16861_DIR"
    assert_allow "$tool accepts both locally confined interpretations" \
        "$tool first -t output last" "$WT16861_DIR"
done
assert_deny_reason_matches "mv checks an option value that is a source in POSIX order" \
    "mv first -S '$protected_source' last" "$source_reason" "$WT16861_DIR"
many_sources=""
for ((i = 1; i <= 24; i++)); do many_sources+=" local-$i"; done
assert_deny_reason_matches "mv checks sources beyond the first twenty" \
    "mv -t output $many_sources '$protected_source'" "$source_reason" "$WT16861_DIR"

# A leading parenthesis opens a case arm. Parentheses inside an extended
# pattern still balance, and a nested case can start in the arm body.
assert_allow "case arm with an optional opener and esac as a data word" \
    'cp report.txt $(case x in (x) echo esac;; y);; esac) src/' "$WT16861_DIR"
assert_allow "case fall-through and extended pattern with an optional opener" \
    'cp report.txt $(case x in (x) echo esac;;& (@(y|z)) echo y;; esac) src/' "$WT16861_DIR"
assert_deny_reason_matches "nested case with an optional opener preserves the final destination word" \
    'cp report.txt $(case x in (x) case y in y) echo x;; esac;; a) echo x;; esac) $fixture_destination' \
    'write target .*fixture_destination' "$WT16861_DIR"

# --- (do)-(dp) assignment-position `X=$(a; b) cmd` (#16861 Builder note): the
# outer view collapses `X=$(a; b) tee ...` into one segment, exposing `tee`.
assert_deny_reason_matches "cp-mv-continuation (do) SAFETY: ';' inside an assignment \$( … ) before tee into MAIN/oos -> deny" \
    'X=$(echo hi; :) tee "'"$WT16861_MAIN"'/oos/evil.sh"' "${WT16861_MAIN}/oos/evil.sh' resolves to the main repository checkout" "$WT16861_DIR"
assert_allow "cp-mv-continuation (dp) SAFETY: ';' inside an assignment \$( … ) before in-worktree tee -> allow" \
    'X=$(echo hi; :) tee src/ok.txt' "$WT16861_DIR"

# --- (cr) the worktree-isolation opt-out still turns the new deny off.
assert_allow_env "cp-mv-continuation (cr) PIN: LOOM_GUARD_WORKTREE_ISOLATION=0 still allows (ay)" \
    "LOOM_GUARD_WORKTREE_ISOLATION=0" 'cp /tmp/a $(echo x; :) '"$WT16861_MAIN"'/oos/' "$WT16861_DIR"

echo ""
echo -e "${YELLOW}--- BLOCK PRE-CHECK: cp / mv separated from their operands by a TAB (#16974) ---${NC}"
# =========================================================================
#
# Every row above assumes the command reaches extract_write_targets() at all.
# It does so only when the worktree-write-confinement pre-check finds one of
# a few literal substrings in COMMAND_ASK_SCAN, and its cp / mv triggers were
# spelled `cp ` / `mv ` -- the command word plus a SPACE, because the bare
# two-letter sequences are common in prose. A tab is the other blank bash
# lexes between a command word and its operands, so `cp<TAB>src<TAB>dest`
# failed that pattern and, holding no `>` / `tee` / `sed` / `mkdir` / `<<`
# either, never entered the block: a copy into the main checkout from a
# managed worktree ALLOWED -- no deny, no ask, no telemetry -- where the
# spaced twin denies. Space and tab are the complete set of intra-command
# blanks: a newline after the command word ends the command instead of
# introducing an operand.
#
# CWD is the linked managed worktree of the issue's fixture (make_wt_repo_linked).

TABC=$'\t'
WT_TAB_REPO=$(make_wt_repo_linked)
WT_TAB_DIR="$WT_TAB_REPO/.loom/worktrees/issue-1"
WT_TAB_DENY_RE="BLOCKED: Bash-tool write to '${WT_TAB_REPO}/defaults/hooks/[^/']+' resolves to the main repository checkout"

# --- CONTROL (dq): the issue's first row. Space-separated; denied before
# #16974 and must keep denying after.
assert_deny "cp-mv-continuation (dq) CONTROL: space-separated cp into the main checkout -> deny (unchanged baseline)" \
    "cp /tmp/a $WT_TAB_REPO/defaults/hooks/p.sh" "$WT_TAB_DIR"

# --- SAFETY (dr): the reported shape. cp, a TAB, two operands -> must DENY,
# and the reason must name the real destination.
assert_deny_reason_matches "cp-mv-continuation (dr) SAFETY: cp<TAB>src<TAB>main-checkout dest -> deny naming the destination" \
    "cp${TABC}/tmp/a${TABC}$WT_TAB_REPO/defaults/hooks/p.sh" "$WT_TAB_DENY_RE" "$WT_TAB_DIR"

# --- SAFETY (ds): same via mv ------------------------------------------------
assert_deny_reason_matches "cp-mv-continuation (ds) SAFETY: mv<TAB>src<TAB>main-checkout dest -> deny naming the destination" \
    "mv${TABC}/tmp/a${TABC}$WT_TAB_REPO/defaults/hooks/p.sh" "$WT_TAB_DENY_RE" "$WT_TAB_DIR"

# --- SAFETY (dt): a flag and several tab-separated sources; the LAST operand
# is the destination that gets named.
assert_deny_reason_matches "cp-mv-continuation (dt) SAFETY: cp<TAB>-r<TAB>src<TAB>src<TAB>main-checkout dest -> deny naming the last operand" \
    "cp${TABC}-r${TABC}/tmp/d1${TABC}/tmp/d2${TABC}$WT_TAB_REPO/defaults/hooks/d" "$WT_TAB_DENY_RE" "$WT_TAB_DIR"

# --- SAFETY (du): the issue's fourth row -- a TAB-separated stdin redirect
# adds no other trigger, so this allowed before #16974.
assert_deny_reason_matches "cp-mv-continuation (du) SAFETY: cp<TAB>...<TAB>< <TAB>/dev/null -> deny naming the destination" \
    "cp${TABC}/tmp/a${TABC}$WT_TAB_REPO/defaults/hooks/p.sh${TABC}<${TABC}/dev/null" "$WT_TAB_DENY_RE" "$WT_TAB_DIR"

# --- PIN (dv)/(dw): an OUTPUT redirect enters the block through the `>`
# trigger regardless, so both denied before #16974 too. They pin that the
# destination judged is the cp destination -- not `/dev/null`, which a
# tab-separated operator could otherwise displace into the destination slot.
assert_deny_reason_matches "cp-mv-continuation (dv) PIN: cp<TAB>...<TAB>> <TAB>/dev/null -> deny still names the cp destination" \
    "cp${TABC}/tmp/a${TABC}$WT_TAB_REPO/defaults/hooks/p.sh${TABC}>${TABC}/dev/null" "$WT_TAB_DENY_RE" "$WT_TAB_DIR"

assert_deny_reason_matches "cp-mv-continuation (dw) PIN: cp<TAB>...<TAB>2><TAB>/dev/null -> deny still names the cp destination" \
    "cp${TABC}/tmp/a${TABC}$WT_TAB_REPO/defaults/hooks/p.sh${TABC}2>${TABC}/dev/null" "$WT_TAB_DENY_RE" "$WT_TAB_DIR"

# --- SAFETY (dx): a second statement behind a `;`, so the TAB after `cp` is
# the only thing keeping the command out of the block.
assert_deny "cp-mv-continuation (dx) SAFETY: echo; cp<TAB>src<TAB>main-checkout dest -> deny" \
    "echo x; cp${TABC}/tmp/a${TABC}$WT_TAB_REPO/defaults/hooks/p.sh" "$WT_TAB_DIR"

# --- SAFETY (dy): the TAB form across a backslash-newline continuation -----
assert_deny "cp-mv-continuation (dy) SAFETY: cp<TAB>src<TAB>\\ + newline + main-checkout dest -> deny" \
    "cp${TABC}/tmp/a${TABC}\\
$WT_TAB_REPO/defaults/hooks/p.sh" "$WT_TAB_DIR"

# --- PARITY (dz)-(eb): a TAB must widen the trigger only. A destination that
# is legitimate behind spaces -- the acting worktree, /tmp -- stays legitimate
# behind tabs.
assert_allow "cp-mv-continuation (dz) PARITY: cp<TAB>src<TAB>own-worktree dest -> allow" \
    "cp${TABC}/tmp/a${TABC}$WT_TAB_DIR/src/p.sh" "$WT_TAB_DIR"

assert_allow "cp-mv-continuation (ea) PARITY: cp<TAB>src<TAB>/tmp dest -> allow" \
    "cp${TABC}/tmp/a${TABC}/tmp/loom-tab-dest-bh.sh" "$WT_TAB_DIR"

assert_allow "cp-mv-continuation (eb) PARITY: mv<TAB>src<TAB>own-worktree dest -> allow" \
    "mv${TABC}/tmp/a${TABC}$WT_TAB_DIR/src/p.sh" "$WT_TAB_DIR"

# --- PIN (ec)/(ed): the letters cp / mv in prose with no blank after them
# engage nothing. Both allowed before #16974; the differential sweep is what
# proves the pre-check itself stayed quiet on them.
assert_allow "cp-mv-continuation (ec) PIN: prose holding the letters cp / mv with no blank after them -> allow" \
    "echo cpr${TABC}mvn${TABC}scpv${TABC}amvax${TABC}are-words" "$WT_TAB_DIR"

assert_allow "cp-mv-continuation (ed) PIN: cp at the very end of the command, no operand -> allow" \
    "echo about to run: cp" "$WT_TAB_DIR"

echo ""

# =========================================================================

print_summary
