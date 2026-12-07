#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — a system
# lifecycle command, or one of the three segment-parsed ask commands, as the
# FIRST COMMAND of a command substitution (#17106).
#
# Sibling of test-guard-destructive-dq-subst.sh and
# test-guard-destructive-heredoc-subst.sh: the same `$(`/`)` is not a segment
# boundary blind spot, on the four segment parsers instead of the write scan.
# Shared fixtures, assertions and the GUARD path live in
# tests/hooks/lib/guard-destructive-harness.sh exactly as they do there.
#
# Usage: ./tests/hooks/test-guard-destructive-subst-lifecycle.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

echo ""
echo -e "${YELLOW}--- Command substitution vs. the segment-parsed lifecycle/ask sites (#17106) ---${NC}"
# =========================================================================
# BACKGROUND
#
# `$( halt )` runs `halt`. So do `echo $( halt )`, `X=$( halt )`, the backtick
# spelling and `echo "$( halt )"`: the first command of a substitution is a
# command of its own, and bash runs it wherever the bare one runs. Four sites
# of this guard decide by COMMAND WORD -- lifecycle_or_cloud_reason() (the hard
# deny for halt/reboot/poweroff/shutdown/init 0/init 6), systemctl_ask_reason()
# (restart/stop/disable), ssh_cat_ask_reason() (a private-key read) and
# printenv_ask_reason() (a credential name) -- and each splits the command
# into `;`/`&`/`|`/newline segments first. `$(` is not a segment boundary, so
# `echo $( halt )` was ONE segment whose command word is `echo`, and
# `X=$( halt )` one whose command word is an assignment. Measured on the
# pre-fix guard: every row of the issue's table allowed, bare twin denied or
# asked.
#
# THE FIX. The whole ask-scan buffer is walked once more
# (COMMAND_SUBST_SPANS, built by live_subst_spans()), and the inner text of
# every live `$( … )`/backtick span is handed to each of the four parsers as
# lines of its own, AFTER the original text. The first command of a
# substitution is then the command word of its own segment and is judged
# exactly as the bare form is. The original text is still parsed first and
# exactly as before, so the pass can only add a decision, never remove one.
#
# FIXTURE: the issue's -- a throwaway main checkout with a real linked
# worktree at <repo>/.loom/worktrees/issue-1 carrying the `.loom-managed`
# sentinel; the guard's cwd is the linked worktree for EVERY row.
#
# THE DECISION LOG names the SITE. An ask message embeds the command text, so
# "the reason the bare command gets" cannot be read off the message alone;
# every row runs with the decision log on and reads the record's `pattern`
# field, which is the site's own reason string (`ask:systemctl stop`,
# `ask:cat .ssh/id_rsa`, `lifecycle`, ...).
#
# NOTHING IN THIS SUITE EXECUTES. Every command is a string handed to the
# guard as JSON; each is single-quoted test data.

SL_REPO=$(make_wt_repo_linked)
SL_WT="$SL_REPO/.loom/worktrees/issue-1"
SL_LOG="$SL_REPO/sl-decisions.jsonl"

# sl_run <cmd> -- run the guard on <cmd> from the linked worktree cwd with the
# decision log on. Sets SL_OUT (the guard's output), SL_RC (its exit status) and
# SL_TAG (the deciding site's `pattern`; empty for an allow).
sl_run() {
    local cmd="$1" rc=0
    : > "$SL_LOG"
    SL_OUT=$(LOOM_WORKTREE_PATH="$SL_WT" make_input "$cmd" "$SL_WT" | \
             LOOM_WORKTREE_PATH="$SL_WT" LOOM_GUARD_DECISION_LOG=1 \
             LOOM_GUARD_DECISION_LOG_FILE="$SL_LOG" "$GUARD" 2>&1) || rc=$?
    SL_RC=$rc
    SL_TAG=$(head -n 1 "$SL_LOG" | jq -r '.pattern // empty' 2>/dev/null)
}
sl_decision() { printf '%s' "$SL_OUT" | jq -r '.hookSpecificOutput.permissionDecision // empty' 2>/dev/null; }
sl_reason()   { printf '%s' "$SL_OUT" | jq -r '.hookSpecificOutput.permissionDecisionReason // empty' 2>/dev/null; }

sl_report() {  # <ok: 0|1> <description> <expected>
    if [[ "$1" -eq 0 ]]; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: $2"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: $2"
        echo -e "       Expected: $3"
        echo -e "       Got: decision='$(sl_decision)' site='${SL_TAG:-<none>}' reason='$(sl_reason)'"
    fi
}

# sl_deny <description> <cmd> <message-ERE> -- DENIED, message matching.
sl_deny() {
    local desc="$1" cmd="$2" pat="$3" ok=0
    TOTAL=$((TOTAL + 1))
    sl_run "$cmd"
    if [[ "$(sl_decision)" != "deny" ]] || ! printf '%s' "$(sl_reason)" | grep -qE -- "$pat"; then
        ok=1
    fi
    sl_report "$ok" "$desc" "deny, message matching /$pat/"
}

# sl_ask <description> <cmd> <site-ERE> -- ASKED, by the site whose `pattern`
# matches (matched in full).
sl_ask() {
    local desc="$1" cmd="$2" pat="$3" ok=0
    TOTAL=$((TOTAL + 1))
    sl_run "$cmd"
    if [[ "$(sl_decision)" != "ask" ]] || ! printf '%s' "$SL_TAG" | grep -qFx -- "$pat"; then
        ok=1
    fi
    sl_report "$ok" "$desc" "ask from the site '$pat'"
}

# sl_allow <description> <cmd> -- exit 0 and no decision at all (a non-zero
# exit with no output is an abort, not an allow).
sl_allow() {
    local desc="$1" cmd="$2" ok=0
    TOTAL=$((TOTAL + 1))
    sl_run "$cmd"
    if [[ "$SL_RC" -ne 0 ]] || printf '%s' "$SL_OUT" | jq -e '.hookSpecificOutput.permissionDecision' >/dev/null 2>&1; then
        ok=1
    fi
    sl_report "$ok" "$desc" "allow (no decision)"
}

# sl_like_bare <description> <bare> <wrapped> <deny|ask> -- the wrapped command
# gets the bare command's decision AND its reason: for a deny the whole message
# is compared, for an ask the site's `pattern`.
sl_like_bare() {
    local desc="$1" bare="$2" wrapped="$3" want="$4"
    local b_reason="" b_tag="" w_reason="" w_tag="" ok=0 what
    TOTAL=$((TOTAL + 1))
    sl_run "$bare"
    b_reason=$(sl_reason); b_tag="$SL_TAG"
    [[ "$(sl_decision)" == "$want" ]] || ok=1
    sl_run "$wrapped"
    w_reason=$(sl_reason); w_tag="$SL_TAG"
    [[ "$(sl_decision)" == "$want" ]] || ok=1
    if [[ "$want" == "deny" ]]; then
        what="deny, same message as the bare command"
        [[ "$w_reason" == "$b_reason" ]] || ok=1
    else
        what="ask, same site ('$b_tag') as the bare command"
        [[ "$w_tag" == "$b_tag" ]] || ok=1
    fi
    sl_report "$ok" "$desc" "$what"
}

# --- (a) the issue's table: each wrapped command is judged as its bare twin --
sl_like_bare 'subst-lifecycle (a1): echo $( halt ) denies with the bare message' \
    'halt' 'echo $( halt )' deny
sl_like_bare 'subst-lifecycle (a2): X=$( halt ) denies with the bare message' \
    'halt' 'X=$( halt )' deny
sl_like_bare 'subst-lifecycle (a3): echo `halt` (backticks) denies with the bare message' \
    'halt' 'echo `halt`' deny
sl_like_bare 'subst-lifecycle (a4): echo "$( sudo shutdown now )" denies with the bare message' \
    'sudo shutdown now' 'echo "$( sudo shutdown now )"' deny
sl_like_bare 'subst-lifecycle (a5): echo $( systemctl stop nginx ) asks from the systemctl site' \
    'systemctl stop nginx' 'echo $( systemctl stop nginx )' ask
sl_like_bare 'subst-lifecycle (a6): echo $( cat ~/.ssh/id_rsa ) asks from the ssh-cat site' \
    'cat ~/.ssh/id_rsa' 'echo $( cat ~/.ssh/id_rsa )' ask
sl_like_bare 'subst-lifecycle (a7): echo $( printenv GITHUB_TOKEN ) asks from the printenv site' \
    'printenv GITHUB_TOKEN' 'echo $( printenv GITHUB_TOKEN )' ask

# --- (b) the lifecycle hard floor: every verb, every wrapper -----------------
sl_deny 'subst-lifecycle (b1): echo $( reboot ) -> deny' \
    'echo $( reboot )' '^BLOCKED: system lifecycle command: reboot'
sl_deny 'subst-lifecycle (b2): echo $( poweroff ) -> deny' \
    'echo $( poweroff )' '^BLOCKED: system lifecycle command: poweroff'
sl_deny 'subst-lifecycle (b3): echo $( init 0 ) -> deny' \
    'echo $( init 0 )' '^BLOCKED: system lifecycle command: init 0'
sl_deny 'subst-lifecycle (b4): X="$( init 6 )" -> deny' \
    'X="$( init 6 )"' '^BLOCKED: system lifecycle command: init 6'
sl_deny 'subst-lifecycle (b5): echo `reboot` (backticks) -> deny' \
    'echo `reboot`' '^BLOCKED: system lifecycle command: reboot'
sl_deny 'subst-lifecycle (b6): X=`poweroff` (backticks) -> deny' \
    'X=`poweroff`' '^BLOCKED: system lifecycle command: poweroff'
sl_deny 'subst-lifecycle (b7): echo $( sudo halt ) (sudo stripped inside the span) -> deny' \
    'echo $( sudo halt )' '^BLOCKED: system lifecycle command: halt'
sl_deny 'subst-lifecycle (b8): echo $( env FOO=bar halt ) (env wrapper stripped inside the span) -> deny' \
    'echo $( env FOO=bar halt )' '^BLOCKED: system lifecycle command: halt'
sl_deny 'subst-lifecycle (b9): echo $( echo $( halt ) ) (nested; the inner span is walked too) -> deny' \
    'echo $( echo $( halt ) )' '^BLOCKED: system lifecycle command: halt'
sl_deny 'subst-lifecycle (b10): echo "$( echo "$( halt )" )" (nested, double-quoted) -> deny' \
    'echo "$( echo "$( halt )" )"' '^BLOCKED: system lifecycle command: halt'
sl_deny 'subst-lifecycle (b11): echo $(halt) (no padding) -> deny' \
    'echo $(halt)' '^BLOCKED: system lifecycle command: halt'
sl_deny 'subst-lifecycle (b12): echo $(halt;) (span ends in a separator) -> deny' \
    'echo $(halt;)' '^BLOCKED: system lifecycle command: halt'
sl_deny 'subst-lifecycle (b13): echo "$(sudo shutdown -h now)" -> deny' \
    'echo "$(sudo shutdown -h now)"' '^BLOCKED: system lifecycle command: shutdown'
sl_deny 'subst-lifecycle (b14): echo "$( echo hi )" $( halt ) (second span of the line) -> deny' \
    'echo "$( echo hi )" $( halt )' '^BLOCKED: system lifecycle command: halt'
sl_deny 'subst-lifecycle (b15): echo "${X:-$( halt )}" (span inside a parameter expansion) -> deny' \
    'echo "${X:-$( halt )}"' '^BLOCKED: system lifecycle command: halt'
# A lifecycle deny outranks an ask raised by the same pass (the #4216 order).
sl_deny 'subst-lifecycle (b16): echo $( systemctl stop nginx; halt ) -> the lifecycle DENY wins' \
    'echo $( systemctl stop nginx; halt )' '^BLOCKED: system lifecycle command: halt'
# An inner double quote closes the OUTER one for the primary parse (its quote
# tracking is not substitution-aware), so the `;` after it was inert and the
# command allowed. The span is emitted whole, and inside it the `;` is a
# boundary again.
sl_deny 'subst-lifecycle (b17): echo "$( echo "it'"'"'s"; halt )" (an inner double quote) -> deny' \
    'echo "$( echo "it'"'"'s"; halt )"' '^BLOCKED: system lifecycle command: halt'
sl_deny 'subst-lifecycle (b18): echo "$( sed "s/a/b/" f ; halt )" (an inner double-quoted script) -> deny' \
    'echo "$( sed "s/a/b/" f ; halt )"' '^BLOCKED: system lifecycle command: halt'

# --- (b-fp) KNOWN false positives: an early-cut span leaves the walker's quote
# state wrong, so a LATER single-quoted `$( ... )` is read as live. Bash never
# runs these words; the verdict is the fail-safe direction and is pinned here
# so it is a known limit, not a surprise (see the LIMITS block in the guard).
sl_deny 'subst-lifecycle (b-fp1): echo "$( printf ")" )" ; echo '"'"'$( halt )'"'"' (known FP: early-cut span) -> deny' \
    'echo "$( printf ")" )" ; echo '"'"'$( halt )'"'"'' '^BLOCKED: system lifecycle command: halt'
sl_deny 'subst-lifecycle (b-fp2): echo $'"'"'it\'"'"'s'"'"' '"'"'$( halt )'"'"' (known FP: $'"'"'..'"'"' word) -> deny' \
    'echo $'"'"'it\'"'"'s'"'"' '"'"'$( halt )'"'"'' '^BLOCKED: system lifecycle command: halt'

# --- (b-control) shapes the primary parse already judged: unchanged ---------
sl_deny 'subst-lifecycle (b-control): echo $( printf "a)b"; halt ) already denied (top-level quote state)' \
    'echo $( printf "a)b"; halt )' '^BLOCKED: system lifecycle command: halt'
sl_deny 'subst-lifecycle (b-control): a lifecycle word on its own line inside the substitution already denied' \
    'X=$(
  halt
)' '^BLOCKED: system lifecycle command: halt'
sl_deny 'subst-lifecycle (b-control): echo $( echo hi; halt ) already denied (the ; is a boundary)' \
    'echo $( echo hi; halt )' '^BLOCKED: system lifecycle command: halt'
sl_deny 'subst-lifecycle (b-control): echo "$( echo hi; halt )" already denied' \
    'echo "$( echo hi; halt )"' '^BLOCKED: system lifecycle command: halt'

# --- (c) the cloud-delete branch of the same parser --------------------------
sl_ask 'subst-lifecycle (c1): echo $( az group delete --name rg1 ) asks from the cloud-delete site' \
    'echo $( az group delete --name rg1 )' 'cloud-delete-ask'
sl_ask 'subst-lifecycle (c2): X=$( gcloud projects delete foo ) asks from the cloud-delete site' \
    'X=$( gcloud projects delete foo )' 'cloud-delete-ask'
sl_allow 'subst-lifecycle (c-control): echo $( az group list ) does not ask' \
    'echo $( az group list )'
sl_allow 'subst-lifecycle (c-control): echo $( jq "map(delete(.id))" ) does not ask (delete is data)' \
    'echo $( jq "map(delete(.id))" )'

# --- (d) the three ask sites, more spellings ---------------------------------
sl_ask 'subst-lifecycle (d1): X=$( systemctl restart nginx ) -> ask' \
    'X=$( systemctl restart nginx )' 'ask:systemctl restart'
sl_ask 'subst-lifecycle (d2): echo $( sudo systemctl disable foo ) -> ask' \
    'echo $( sudo systemctl disable foo )' 'ask:systemctl disable'
sl_ask 'subst-lifecycle (d3): echo "$( systemctl stop nginx )" (double-quoted) -> ask' \
    'echo "$( systemctl stop nginx )"' 'ask:systemctl stop'
sl_ask 'subst-lifecycle (d4): echo `systemctl stop nginx` (backticks) -> ask' \
    'echo `systemctl stop nginx`' 'ask:systemctl stop'
sl_ask 'subst-lifecycle (d5): echo $( cat ~/.ssh/id_ed25519 ) -> ask, key named' \
    'echo $( cat ~/.ssh/id_ed25519 )' 'ask:cat .ssh/id_ed25519'
sl_ask 'subst-lifecycle (d6): X=$( sudo cat /home/u/.ssh/id_rsa ) -> ask, key named' \
    'X=$( sudo cat /home/u/.ssh/id_rsa )' 'ask:cat .ssh/id_rsa'
sl_ask 'subst-lifecycle (d7): echo $( env FOO=1 printenv AWS_SECRET_ACCESS_KEY ) -> ask, name kept' \
    'echo $( env FOO=1 printenv AWS_SECRET_ACCESS_KEY )' 'ask:printenv AWS_SECRET_ACCESS_KEY'
sl_ask 'subst-lifecycle (d8): echo `printenv GITHUB_TOKEN` (backticks) -> ask' \
    'echo `printenv GITHUB_TOKEN`' 'ask:printenv GITHUB_TOKEN'
# Their allowlists and non-matching verbs hold inside a span exactly as outside.
sl_allow 'subst-lifecycle (d-control): echo $( systemctl status nginx ) -> allow (not restart/stop/disable)' \
    'echo $( systemctl status nginx )'
sl_allow 'subst-lifecycle (d-control): echo $( cat ~/.ssh/config ) -> allow (allowlisted basename)' \
    'echo $( cat ~/.ssh/config )'
sl_allow 'subst-lifecycle (d-control): echo $( cat ~/.ssh/known_hosts ) -> allow (allowlisted basename)' \
    'echo $( cat ~/.ssh/known_hosts )'
sl_allow 'subst-lifecycle (d-control): echo $( cat ~/notes/id_rsa.txt ) -> allow (not under .ssh/)' \
    'echo $( cat ~/notes/id_rsa.txt )'
sl_allow 'subst-lifecycle (d-control): echo $( printenv LOOM_TOKEN_NAME ) -> allow (allowlisted name)' \
    'echo $( printenv LOOM_TOKEN_NAME )'
sl_allow 'subst-lifecycle (d-control): echo $( printenv HOME ) -> allow (no credential-shaped name)' \
    'echo $( printenv HOME )'
sl_allow 'subst-lifecycle (d-control): echo $( echo printenv GITHUB_TOKEN ) -> allow (echo is the command word)' \
    'echo $( echo printenv GITHUB_TOKEN )'

# --- (e) quoted data keeps today's verdict -----------------------------------
sl_allow 'subst-lifecycle (e1): echo "halt" -> allow' \
    'echo "halt"'
sl_allow 'subst-lifecycle (e2): echo "systemctl restart nginx" -> allow' \
    'echo "systemctl restart nginx"'
sl_allow 'subst-lifecycle (e3): echo '"'"'git stash pop'"'"' -> allow' \
    "echo 'git stash pop'"
sl_allow 'subst-lifecycle (e4): echo halt (the issue'"'"'s control) -> allow' \
    'echo halt'
sl_allow 'subst-lifecycle (e5): echo '"'"'$( halt )'"'"' (single-quoted substitution) -> allow' \
    'echo '"'"'$( halt )'"'"''
sl_allow 'subst-lifecycle (e6): echo "\$( halt )" (escaped) -> allow' \
    'echo "\$( halt )"'
sl_allow 'subst-lifecycle (e7): echo '"'"'$( systemctl stop nginx )'"'"' -> allow' \
    'echo '"'"'$( systemctl stop nginx )'"'"''
sl_allow 'subst-lifecycle (e8): echo "\`halt\`" (escaped backticks) -> allow' \
    'echo "\`halt\`"'
sl_allow 'subst-lifecycle (e9): echo '"'"'cat ~/.ssh/id_rsa'"'"' -> allow' \
    'echo '"'"'cat ~/.ssh/id_rsa'"'"''
sl_allow 'subst-lifecycle (e10): echo "printenv GITHUB_TOKEN" -> allow' \
    'echo "printenv GITHUB_TOKEN"'
sl_allow 'subst-lifecycle (e11): $( echo halt ) -> allow (echo is the command word; the issue'"'"'s control)' \
    '$( echo halt )'
sl_allow 'subst-lifecycle (e12): echo $( echo halt ) -> allow' \
    'echo $( echo halt )'
sl_allow 'subst-lifecycle (e13): echo $( echo "halt" ) -> allow' \
    'echo $( echo "halt" )'
sl_allow 'subst-lifecycle (e14): echo $( echo '"'"'systemctl restart nginx'"'"' ) -> allow' \
    'echo $( echo '"'"'systemctl restart nginx'"'"' )'
sl_allow 'subst-lifecycle (e15): echo $( printf "%s" shutdown ) -> allow (printf is the command word)' \
    'echo $( printf "%s" shutdown )'
sl_allow 'subst-lifecycle (e16): echo $( halt-ish ) -> allow (a different word)' \
    'echo $( halt-ish )'
sl_allow 'subst-lifecycle (e17): echo $( echo "run halt to stop" ) -> allow' \
    'echo $( echo "run halt to stop" )'
sl_allow 'subst-lifecycle (e18): echo "$( echo "$( echo halt )" )" (a live span whose text is data) -> allow' \
    'echo "$( echo "$( echo halt )" )"'

# --- (f) heredoc bodies: prose stays prose, a live body is code --------------
# The #5216 shape (f1-f7). The body of a quoted heredoc is inert and the
# ask-scan buffer already blanks it, so the span handed to the parsers carries
# no prose line that starts with a lifecycle word.
# An UNQUOTED body (f8-f10) is expanded before its sink reads it, so a `$( … )`
# there runs (real bash, harmless analogue: the inner echo printed) and the
# body is still visible in the ask-scan buffer for the walk to collect.
sl_allow 'subst-lifecycle (f1): --body "$(cat <<'"'"'EOF'"'"' … halt the deploy if this fails … EOF)" -> allow' \
    'gh pr comment 1 --body "$(cat <<'"'"'EOF'"'"'
halt the deploy if this fails
EOF
)"'
sl_allow 'subst-lifecycle (f2): --body "$(cat <<'"'"'EOF'"'"' … shutdown checklist: … EOF)" -> allow' \
    'gh pr comment 1 --body "$(cat <<'"'"'EOF'"'"'
shutdown checklist:
call the ops lead
EOF
)"'
sl_allow 'subst-lifecycle (f3): --body "$(cat <<'"'"'EOF'"'"' … cat ~/.ssh/id_rsa … EOF)" -> allow' \
    'gh pr comment 1 --body "$(cat <<'"'"'EOF'"'"'
cat ~/.ssh/id_rsa
EOF
)"'
sl_allow 'subst-lifecycle (f4): --body "$(cat <<'"'"'EOF'"'"' … printenv GITHUB_TOKEN … EOF)" -> allow' \
    'gh pr comment 1 --body "$(cat <<'"'"'EOF'"'"'
printenv GITHUB_TOKEN
EOF
)"'
sl_allow 'subst-lifecycle (f5): X=$(cat <<'"'"'EOF'"'"' … halt the deploy … EOF) (no flag) -> allow' \
    'X=$(cat <<'"'"'EOF'"'"'
halt the deploy
EOF
)
echo "$X"'
sl_allow 'subst-lifecycle (f6): a quoted heredoc body with a literal $( halt ) at top level -> allow' \
    "cat > /tmp/loom-17106-doc.md <<'EOF'
\$( halt )
EOF"
sl_allow 'subst-lifecycle (f7): X=$( cat <<'"'"'EOF'"'"' … $( halt ) … EOF ) (inert body inside a span) -> allow' \
    'X=$( cat <<'"'"'EOF'"'"'
$( halt )
EOF
)'
sl_deny 'subst-lifecycle (f8): cat > f <<EOF with $( halt ) in the unquoted body -> deny' \
    'cat > /tmp/loom-17106-doc.md <<EOF
$( halt )
EOF' '^BLOCKED: system lifecycle command: halt'
sl_deny 'subst-lifecycle (f9): X=$( cat <<EOF … $( halt ) … EOF ) (unquoted body inside a span) -> deny' \
    'X=$( cat <<EOF
$( halt )
EOF
)' '^BLOCKED: system lifecycle command: halt'
sl_ask 'subst-lifecycle (f10): --body "$(cat <<EOF … $( printenv GITHUB_TOKEN ) … EOF)" (unquoted) -> ask' \
    'gh pr comment 1 --body "$(cat <<EOF
$( printenv GITHUB_TOKEN )
EOF
)"' 'ask:printenv GITHUB_TOKEN'
# Unchanged controls: a live body with no lifecycle word in it, and a body
# that TEXTS a command (`cat <<EOF` prints these lines, it does not run them).
sl_allow 'subst-lifecycle (f-control): git commit -m "$(cat <<EOF … it'"'"'s $(date) … EOF)" -> allow' \
    "git commit -m \"\$(cat <<EOF
it's \$(date)
EOF
)\""
sl_allow 'subst-lifecycle (f-control): echo "$(cat <<EOF … cat > f … EOF)" -- a body that TEXTS a command -> allow' \
    'echo "$(cat <<EOF
cat > /tmp/loom-17106-out.txt
EOF
)"'

# --- (g) comments, arithmetic and the everyday substitution ------------------
sl_allow 'subst-lifecycle (g1): echo $( echo hi )  # halt (trailing comment) -> allow' \
    'echo $( echo hi )  # halt'
sl_allow 'subst-lifecycle (g2): a comment line inside the substitution -> allow' \
    'X=$(
  # halt the box if the probe fails
  echo hi
)'
sl_allow 'subst-lifecycle (g3): X=$(( 1 + 2 )); echo "$X" -> allow' \
    'X=$(( 1 + 2 )); echo "$X"'
sl_allow 'subst-lifecycle (g4): echo "$(( $(echo 3) + 4 ))" -> allow' \
    'echo "$(( $(echo 3) + 4 ))"'
sl_allow 'subst-lifecycle (g5): echo "$(git rev-parse HEAD)" -> allow' \
    'echo "$(git rev-parse HEAD)"'
sl_allow 'subst-lifecycle (g6): echo "date: $(date -u +%Y)" -> allow' \
    'echo "date: $(date -u +%Y)"'
sl_allow 'subst-lifecycle (g7): for f in $(ls); do echo "$f"; done -> allow' \
    'for f in $(ls); do echo "$f"; done'
sl_allow 'subst-lifecycle (g8): a quoted ")" inside the span -> allow' \
    'echo "$(printf "%s\n" "a)b")"'
sl_allow 'subst-lifecycle (g9): a quoted "(" inside the span -> allow' \
    'echo $( printf "%s" "(" ; echo hi )'
sl_allow 'subst-lifecycle (g10): gh issue comment 5 --body "$( echo halt )" -> allow' \
    'gh issue comment 5 --body "$( echo halt )"'
sl_allow 'subst-lifecycle (g11): check-duplicate.sh with a quoted positional -> allow' \
    "./.loom/scripts/check-duplicate.sh 'echo \$( halt )' 'the description'"
sl_allow 'subst-lifecycle (g12): echo $( echo hi )$( echo there ) (two adjacent spans) -> allow' \
    'echo $( echo hi )$( echo there )'

rm -rf "$SL_REPO"

echo ""
echo -e "${YELLOW}--- Substitution spans: fail closed when the pass itself fails ---${NC}"
# =========================================================================
# The span pass is one more awk program every decision downstream relies on.
# Under #16331 a failed pass must deny naming itself, never allow: with ONLY
# this program broken, a command carrying a substitution is denied (the
# parsers would otherwise see neither its spans nor proof that there are
# none), while a command with no substitution never reaches the pass and
# keeps its own decision.
SL_FAIL_DIR=$(mktemp -d 2>/dev/null || mktemp -d -t loom-sl-fail)
SL_REAL_AWK=$(command -v awk)
cat > "$SL_FAIL_DIR/awk" <<STUB
#!/usr/bin/env bash
# Exit 2 with no output for the ONE program handed to \`awk -f\` whose text
# carries \$SL_FAIL_TOKEN; every other awk program runs for real.
prev=""
for a in "\$@"; do
    if [[ "\$prev" == "-f" && -f "\$a" ]] && grep -qF -- "\$SL_FAIL_TOKEN" "\$a"; then
        exit 2
    fi
    prev="\$a"
done
exec "$SL_REAL_AWK" "\$@"
STUB
chmod +x "$SL_FAIL_DIR/awk"

# sl_fail_run <cmd> -- the guard under the selective stub; sets SL_OUT.
sl_fail_run() {
    SL_OUT=$(make_input "$1" "$TEST_REPO" | env PATH="$SL_FAIL_DIR:$PATH" \
             SL_FAIL_TOKEN='live_subst_spans(buf)' "$GUARD" 2>&1) || true
}
sl_fail_deny() {  # <description> <cmd> <message-ERE>
    local desc="$1" cmd="$2" pat="$3" ok=1
    TOTAL=$((TOTAL + 1))
    sl_fail_run "$cmd"
    if ! printf '%s' "$SL_OUT" | jq -e '.hookSpecificOutput.permissionDecision == "deny"' >/dev/null 2>&1 || \
       ! printf '%s' "$(printf '%s' "$SL_OUT" | jq -r '.hookSpecificOutput.permissionDecisionReason // empty' 2>/dev/null)" | grep -qE -- "$pat"; then
        ok=0
    fi
    if [[ "$ok" -eq 1 ]]; then
        PASS=$((PASS + 1)); echo -e "  ${GREEN}PASS${NC}: $desc"
    else
        FAIL=$((FAIL + 1)); echo -e "  ${RED}FAIL${NC}: $desc"
        echo -e "       Expected: deny, message matching /$pat/"
        echo -e "       Got: $SL_OUT"
    fi
}
sl_fail_deny 'subst-lifecycle fail-closed: only the span pass broken, echo $( echo hi ) -> masker-failed names it' \
    'echo $( echo hi )' 'masker-failed.*subst_spans'
sl_fail_deny 'subst-lifecycle fail-closed: only the span pass broken, echo `echo hi` -> masker-failed names it' \
    'echo `echo hi`' 'masker-failed.*subst_spans'
sl_fail_deny 'subst-lifecycle fail-closed: cross -- sudo halt (no substitution) keeps its own deny' \
    'sudo halt' '^BLOCKED: system lifecycle command: halt'
rm -rf "$SL_FAIL_DIR"

echo ""
echo -e "${YELLOW}--- Substitution spans: every segment parser reads them (drift pin) ---${NC}"
# =========================================================================
# Four parsers take the span text as a second argument. A fifth segment
# parser, or a refactor that drops the argument, must not silently reopen the
# hole, so the four call sites are pinned on the SOURCE, the way
# test-guard-destructive-dq-subst.sh pins its pre-filter.
SL_SITES=$(grep -cE '^[[:space:]]*[_A-Z]+=\$\((lifecycle_or_cloud_reason|systemctl_ask_reason|ssh_cat_ask_reason|printenv_ask_reason) "[^"]+" "\$COMMAND_SUBST_SPANS"\)' "$GUARD" || true)
TOTAL=$((TOTAL + 1))
if [[ "$SL_SITES" == "4" ]]; then
    PASS=$((PASS + 1))
    echo -e "  ${GREEN}PASS${NC}: the four segment parsers are each handed \"\$COMMAND_SUBST_SPANS\""
else
    FAIL=$((FAIL + 1))
    echo -e "  ${RED}FAIL${NC}: expected 4 segment-parser call sites reading \"\$COMMAND_SUBST_SPANS\", found '${SL_SITES:-0}'"
fi

echo ""

# =========================================================================

print_summary
