#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — a segment's
# command word, found past the words that may precede it (#17130).
#
# Four sites decide by COMMAND WORD: lifecycle_or_cloud_reason() (the
# system-lifecycle hard deny and the az/gcloud delete ask), systemctl_ask_reason(),
# ssh_cat_ask_reason() and printenv_ask_reason(). Each used to strip a bare
# leading `sudo` and an `env` wrapper, then read toks[1]: `sudo -n halt` read
# `-n`, `X=1 halt` read `X=1`, `command halt` read `command`, and each was
# ALLOWED where its bare form denies or asks. The four now resolve the command
# word with the shared prefix-word recognizer (cmd_is_prefix(), #15523) and the
# option/operand walk of the primary-checkout tier (pcm_cmdidx()):
# cmd_word_toks(), in _CMDPREFIX_AWK.
#
# Every row runs with the guard's cwd inside a `.loom-managed` linked worktree
# (make_wt_repo_linked, the fixture the issue was reproduced in). A deny must
# carry its bare form's message; an ask must carry its bare form's decision tag
# (an ask message is only "Command requires confirmation: <command>").
#
# Usage: ./tests/hooks/test-guard-destructive-prefix-words.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

PW_REPO=$(make_wt_repo_linked)
PW_WT="$PW_REPO/.loom/worktrees/issue-1"
PW_LOG="$PW_REPO/pw-decisions.jsonl"

# pw_case <deny|ask|allow> <description> <command> [<reason>]
#   Runs <command> with cwd = the linked worktree and the decision log on
#   (the log tag is the only place an ask site names itself).
#     deny  -- the message must CONTAIN <reason> (the bare form's message);
#     ask   -- the decision tag must BE <reason> (the bare form's tag);
#     allow -- exit 0 and no decision.
pw_case() {
    local verdict="$1" desc="$2" cmd="$3" want="${4:-}"
    TOTAL=$((TOTAL + 1))
    local output exit_code=0 got tag reason ok=1
    : > "$PW_LOG"
    output=$(make_input "$cmd" "$PW_WT" | \
             LOOM_WORKTREE_PATH="$PW_WT" LOOM_GUARD_DECISION_LOG=1 \
             LOOM_GUARD_DECISION_LOG_FILE="$PW_LOG" "$GUARD" 2>&1) || exit_code=$?
    # No output at all is the guard's silent allow.
    got="allow"; tag=""; reason=""
    if [[ -n "$output" ]]; then
        got=$(printf '%s' "$output" | jq -r '.hookSpecificOutput.permissionDecision // "allow"' 2>/dev/null) \
            || got="non-json-output"
        reason=$(printf '%s' "$output" | jq -r '.hookSpecificOutput.permissionDecisionReason // empty' 2>/dev/null) \
            || reason=""
    fi
    if [[ -s "$PW_LOG" ]]; then
        tag=$(tail -n 1 "$PW_LOG" | jq -r '.pattern // empty' 2>/dev/null) || tag=""
    fi
    case "$verdict" in
        deny)
            [[ "$got" == "deny" && "$reason" == *"$want"* ]] || ok=0 ;;
        ask)
            [[ "$got" == "ask" && "$tag" == "$want" ]] || ok=0 ;;
        allow)
            [[ "$exit_code" -eq 0 && "$got" == "allow" ]] || ok=0 ;;
        *)
            echo "pw_case: unknown verdict '$verdict'" >&2; return 1 ;;
    esac
    if [[ "$ok" -eq 1 ]]; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: $desc"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: $desc"
        echo -e "       Command: $cmd"
        echo -e "       Expected: $verdict${want:+ ($want)}"
        echo -e "       Got: $got (exit $exit_code) tag='$tag' reason='$reason'"
    fi
}

echo -e "${YELLOW}--- System-lifecycle deny (lifecycle_or_cloud_reason) ---${NC}"
# =========================================================================
# Bare and already-handled wrappers keep their verdict and message.

pw_case deny "bare halt denies" \
    "halt" "system lifecycle command: halt"
pw_case deny "CONTROL: sudo halt denies (#17130 control)" \
    "sudo halt" "system lifecycle command: halt"
pw_case deny "env FOO=bar halt denies (#3586)" \
    "env FOO=bar halt" "system lifecycle command: halt"
pw_case deny "bare shutdown denies with its own message" \
    "shutdown now" "system lifecycle command: shutdown"

# sudo with a flag or a value-taking option (#17130).

pw_case deny "sudo -n halt denies" \
    "sudo -n halt" "system lifecycle command: halt"
pw_case deny "sudo -u root halt denies" \
    "sudo -u root halt" "system lifecycle command: halt"
pw_case deny "sudo -n shutdown now denies" \
    "sudo -n shutdown now" "system lifecycle command: shutdown"
pw_case deny "sudo -u root reboot denies" \
    "sudo -u root reboot" "system lifecycle command: reboot"
pw_case deny "sudo -n poweroff denies" \
    "sudo -n poweroff" "system lifecycle command: poweroff"
pw_case deny "sudo -n init 0 denies" \
    "sudo -n init 0" "system lifecycle command: init 0"
pw_case deny "sudo -u root init 6 denies" \
    "sudo -u root init 6" "system lifecycle command: init 6"
pw_case deny "sudo -E -H halt denies (two no-value flags)" \
    "sudo -E -H halt" "system lifecycle command: halt"
pw_case deny "sudo -nE halt denies (bundled short flags)" \
    "sudo -nE halt" "system lifecycle command: halt"
pw_case deny "sudo -- halt denies" \
    "sudo -- halt" "system lifecycle command: halt"
pw_case deny "doas -n halt denies" \
    "doas -n halt" "system lifecycle command: halt"
pw_case deny "doas -u root halt denies" \
    "doas -u root halt" "system lifecycle command: halt"

# A bare NAME=value assignment (#17130).

pw_case deny "X=1 halt denies" \
    "X=1 halt" "system lifecycle command: halt"
pw_case deny "FOO=bar shutdown now denies" \
    "FOO=bar shutdown now" "system lifecycle command: shutdown"
pw_case deny "two assignments then reboot deny" \
    "LC_ALL=C FOO=bar reboot" "system lifecycle command: reboot"
pw_case deny "an assignment whose quoted value has a blank is still one word" \
    'MSG="going down now" shutdown -h +5' "system lifecycle command: shutdown"

# Prefix words (#17130): the shell keywords and the process launchers of
# cmd_is_prefix().

pw_case deny "command halt denies" \
    "command halt" "system lifecycle command: halt"
pw_case deny "exec halt denies" \
    "exec halt" "system lifecycle command: halt"
pw_case deny "timeout 5 halt denies" \
    "timeout 5 halt" "system lifecycle command: halt"
pw_case deny "nohup halt denies" \
    "nohup halt" "system lifecycle command: halt"
pw_case deny "nice halt denies" \
    "nice halt" "system lifecycle command: halt"
pw_case deny "time halt denies" \
    "time halt" "system lifecycle command: halt"
pw_case deny "! halt denies" \
    "! halt" "system lifecycle command: halt"
pw_case deny "setsid -w halt denies" \
    "setsid -w halt" "system lifecycle command: halt"
pw_case deny "xargs halt denies" \
    "xargs halt" "system lifecycle command: halt"

# The option / operand walk after a launcher (the pcm_cmdidx() rule): its
# options, its numeric operands, and the operand of a lone short option or of
# a long option without `=`; an option with an attached value takes nothing.

pw_case deny "nice -n 10 halt denies" \
    "nice -n 10 halt" "system lifecycle command: halt"
pw_case deny "nice -n10 halt denies (attached value)" \
    "nice -n10 halt" "system lifecycle command: halt"
pw_case deny "ionice -c 3 halt denies" \
    "ionice -c 3 halt" "system lifecycle command: halt"
pw_case deny "timeout --signal=TERM 5 halt denies (attached value)" \
    "timeout --signal=TERM 5 halt" "system lifecycle command: halt"
pw_case deny "timeout -s TERM 5 halt denies (value as the next word)" \
    "timeout -s TERM 5 halt" "system lifecycle command: halt"
pw_case deny "timeout 5s halt denies (duration with a suffix)" \
    "timeout 5s halt" "system lifecycle command: halt"
pw_case deny "env -i FOO=bar halt denies" \
    "env -i FOO=bar halt" "system lifecycle command: halt"
pw_case deny "env -u NAME halt denies" \
    "env -u NAME halt" "system lifecycle command: halt"
pw_case deny "env -- FOO=bar halt denies" \
    "env -- FOO=bar halt" "system lifecycle command: halt"

# Stacked: every kind of prefix word in one segment.

pw_case deny "assignment, sudo with a flag, env with an assignment, nohup" \
    "X=1 sudo -n env FOO=bar nohup halt" "system lifecycle command: halt"
pw_case deny "assignment, sudo with an option operand, timeout with a duration" \
    "X=1 sudo -u root timeout 5 halt" "system lifecycle command: halt"
pw_case deny "the keyword and the launcher of the primary-checkout tier stack" \
    "time command sudo -n halt" "system lifecycle command: halt"

# The second command of the line is a segment of its own.

pw_case deny "prefixed halt after && denies" \
    "echo hi && sudo -n halt" "system lifecycle command: halt"
pw_case deny "prefixed halt after ; on the next line denies" \
    $'echo hi\nX=1 command halt' "system lifecycle command: halt"

# The cloud-delete ask is the other arm of the same parser (#4216).

pw_case ask "CONTROL: az group delete asks (cloud-delete-ask)" \
    "az group delete --name x" "cloud-delete-ask"
pw_case ask "sudo -n az group delete asks" \
    "sudo -n az group delete --name x" "cloud-delete-ask"
pw_case ask "X=1 gcloud projects delete asks" \
    "X=1 gcloud projects delete p1" "cloud-delete-ask"
pw_case allow "sudo -n az group list allows (no delete)" \
    "sudo -n az group list"

# A prefix word that does not lead to a lifecycle word.

pw_case allow "sudo -n true allows (#17130 control)" \
    "sudo -n true"
pw_case allow "sudo -u deployer git status allows (#17130 control)" \
    "sudo -u deployer git status"
pw_case allow "X=1 echo hi allows (#17130 control)" \
    "X=1 echo hi"
pw_case allow "command echo hi allows (#17130 control)" \
    "command echo hi"
pw_case allow "timeout 5 ls allows" \
    "timeout 5 ls"
pw_case allow "env FOO=bar echo hi allows" \
    "env FOO=bar echo hi"
pw_case allow "nice -n 10 git status allows" \
    "nice -n 10 git status"
pw_case allow "X=1 git init allows (init is not the command word)" \
    "X=1 git init"
pw_case allow "time git init allows (init is an argument of git)" \
    "time git init"
pw_case allow "a longer word is not the command" \
    "sudo -n uptime"

# KNOWN COST of the rule (fail-closed, stated rather than hidden). The command
# word is looked for BEFORE the option logic, so a flag that takes no operand
# cannot hide it (`sudo -n halt`). The other side of that rule: a lifecycle
# word after a lone short flag, or right after the word that flag seems to
# take, is read as the command. `command -v <word>` only prints a path, and
# `echo` is the command of the second row. Both deny.
pw_case deny "KNOWN COST: command -v shutdown denies (the word is read as the command)" \
    "command -v shutdown" "system lifecycle command: shutdown"
pw_case deny "KNOWN COST: sudo -n echo halt denies (echo read as the operand of -n)" \
    "sudo -n echo halt" "system lifecycle command: halt"

echo ""
echo -e "${YELLOW}--- systemctl restart/stop/disable ask (systemctl_ask_reason) ---${NC}"
# =========================================================================

pw_case ask "CONTROL: systemctl stop nginx asks" \
    "systemctl stop nginx" "ask:systemctl stop"
pw_case ask "CONTROL: sudo systemctl stop nginx asks (#5214)" \
    "sudo systemctl stop nginx" "ask:systemctl stop"
pw_case ask "env FOO=bar systemctl restart nginx asks (#5214)" \
    "env FOO=bar systemctl restart nginx" "ask:systemctl restart"

pw_case ask "sudo -n systemctl stop nginx asks" \
    "sudo -n systemctl stop nginx" "ask:systemctl stop"
pw_case ask "sudo -u root systemctl stop nginx asks" \
    "sudo -u root systemctl stop nginx" "ask:systemctl stop"
pw_case ask "sudo -n systemctl restart nginx asks with the verb of the command" \
    "sudo -n systemctl restart nginx" "ask:systemctl restart"
pw_case ask "X=1 systemctl disable sshd asks" \
    "X=1 systemctl disable sshd" "ask:systemctl disable"
pw_case ask "command systemctl disable sshd asks" \
    "command systemctl disable sshd" "ask:systemctl disable"
pw_case ask "timeout 5 systemctl stop nginx asks" \
    "timeout 5 systemctl stop nginx" "ask:systemctl stop"
pw_case ask "doas -u root systemctl stop nginx asks" \
    "doas -u root systemctl stop nginx" "ask:systemctl stop"
pw_case ask "nohup systemctl restart \"my service\" asks (a later quoted argument)" \
    'nohup systemctl restart "my service"' "ask:systemctl restart"

pw_case allow "systemctl status nginx allows (verb not in the set)" \
    "systemctl status nginx"
pw_case allow "sudo -n systemctl status nginx allows" \
    "sudo -n systemctl status nginx"
pw_case allow "sudo -n systemctl start nginx allows" \
    "sudo -n systemctl start nginx"
pw_case allow "X=1 systemctl allows (no verb)" \
    "X=1 systemctl"

# Quoted data keeps its verdict: a runbook excerpt whose own line reads like a
# service command is literal text, not a command (#17130 review).
pw_case allow "quoted multiline --body with a sudo -n systemctl line allows" \
    'gh pr comment 1 --body "Example:
sudo -n systemctl stop example.service
End of example."'
pw_case allow "quoted heredoc fed to cat with a sudo -n systemctl line allows" \
    "cat <<'EOF'
Example:
sudo -n systemctl stop example.service
End of example.
EOF"
pw_case allow "one-line quoted --body with a sudo -n systemctl text allows" \
    'gh pr comment 1 --body "sudo -n systemctl stop example.service"'

# A launcher's own numeric operand is not an `init` runlevel (stale token slot).
pw_case allow "timeout 6 init (a duration, no runlevel argument) allows" \
    "timeout 6 init"
pw_case allow "timeout 6 env -i git init allows" \
    "timeout 6 env -i git init"
pw_case deny "CONTROL: timeout 6 init 6 still denies" \
    "timeout 6 init 6" "system lifecycle command: init 6"

echo ""
echo -e "${YELLOW}--- .ssh private-key read ask (ssh_cat_ask_reason) ---${NC}"
# =========================================================================

pw_case ask "CONTROL: cat ~/.ssh/id_rsa asks" \
    "cat ~/.ssh/id_rsa" "ask:cat .ssh/id_rsa"
pw_case ask "CONTROL: sudo cat ~/.ssh/id_rsa asks" \
    "sudo cat ~/.ssh/id_rsa" "ask:cat .ssh/id_rsa"
pw_case ask "env FOO=bar cat ~/.ssh/id_rsa asks (#3586)" \
    "env FOO=bar cat ~/.ssh/id_rsa" "ask:cat .ssh/id_rsa"

pw_case ask "sudo -n cat ~/.ssh/id_rsa asks" \
    "sudo -n cat ~/.ssh/id_rsa" "ask:cat .ssh/id_rsa"
pw_case ask "sudo -u root cat ~/.ssh/id_rsa asks" \
    "sudo -u root cat ~/.ssh/id_rsa" "ask:cat .ssh/id_rsa"
pw_case ask "X=1 cat ~/.ssh/id_ed25519 asks with its own basename" \
    "X=1 cat ~/.ssh/id_ed25519" "ask:cat .ssh/id_ed25519"
pw_case ask "command cat ~/.ssh/id_rsa asks" \
    "command cat ~/.ssh/id_rsa" "ask:cat .ssh/id_rsa"
pw_case ask "timeout 5 cat ~/.ssh/id_rsa asks" \
    "timeout 5 cat ~/.ssh/id_rsa" "ask:cat .ssh/id_rsa"
pw_case ask "nohup cat /home/u/.ssh/id_rsa asks" \
    "nohup cat /home/u/.ssh/id_rsa" "ask:cat .ssh/id_rsa"
pw_case ask "stdbuf -oL cat ~/.ssh/id_rsa asks" \
    "stdbuf -oL cat ~/.ssh/id_rsa" "ask:cat .ssh/id_rsa"
pw_case ask "time cat ~/.ssh/notes.txt asks (unrecognized filename)" \
    "time cat ~/.ssh/notes.txt" "ask:cat .ssh/notes.txt"

# The #5824 allowlist survives the prefix words.

pw_case allow "sudo -n cat ~/.ssh/config allows (#5824 allowlist)" \
    "sudo -n cat ~/.ssh/config"
pw_case allow "sudo -u root cat ~/.ssh/known_hosts allows (#5824 allowlist)" \
    "sudo -u root cat ~/.ssh/known_hosts"
pw_case allow "X=1 cat ~/.ssh/authorized_keys allows (#5824 allowlist)" \
    "X=1 cat ~/.ssh/authorized_keys"
pw_case allow "cat without an .ssh operand allows" \
    "sudo -n cat /etc/hosts"

echo ""
echo -e "${YELLOW}--- printenv credential-name ask (printenv_ask_reason) ---${NC}"
# =========================================================================

pw_case ask "CONTROL: printenv GITHUB_TOKEN asks" \
    "printenv GITHUB_TOKEN" "ask:printenv GITHUB_TOKEN"
pw_case ask "CONTROL: sudo printenv GITHUB_TOKEN asks (#6245)" \
    "sudo printenv GITHUB_TOKEN" "ask:printenv GITHUB_TOKEN"

pw_case ask "sudo -n printenv GITHUB_TOKEN asks" \
    "sudo -n printenv GITHUB_TOKEN" "ask:printenv GITHUB_TOKEN"
pw_case ask "sudo -u root printenv CLAUDE_API_KEY asks with its own name" \
    "sudo -u root printenv CLAUDE_API_KEY" "ask:printenv CLAUDE_API_KEY"
pw_case ask "X=1 printenv GITHUB_TOKEN asks" \
    "X=1 printenv GITHUB_TOKEN" "ask:printenv GITHUB_TOKEN"
pw_case ask "command printenv ACCOUNT_KEY_PROD asks" \
    "command printenv ACCOUNT_KEY_PROD" "ask:printenv ACCOUNT_KEY_PROD"
pw_case ask "timeout 5 printenv AWS_SECRET_ACCESS_KEY asks" \
    "timeout 5 printenv AWS_SECRET_ACCESS_KEY" "ask:printenv AWS_SECRET_ACCESS_KEY"

# The #6245 allowlist and the option skip survive the prefix words.

pw_case allow "sudo -n printenv LOOM_TOKEN_NAME allows (#6245 allowlist)" \
    "sudo -n printenv LOOM_TOKEN_NAME"
pw_case allow "sudo -n printenv LOOM_TOKEN_MODE allows (#6245 allowlist)" \
    "sudo -n printenv LOOM_TOKEN_MODE"
pw_case allow "X=1 printenv HOME allows" \
    "X=1 printenv HOME"

echo ""
echo -e "${YELLOW}--- Quoted data keeps its verdict ---${NC}"
# =========================================================================
# The false-positive class #3584 / #5214 / #5824 / #6245 fixed for these
# sites: a phrase that is QUOTED is an argument of its own command, never a
# command word, whatever precedes it in the segment.

pw_case allow "echo \"sudo -n halt\" allows" \
    'echo "sudo -n halt"'
pw_case allow "echo 'sudo -n systemctl stop nginx' allows" \
    "echo 'sudo -n systemctl stop nginx'"
pw_case allow "an assignment, then echo of the quoted phrase allows" \
    'X=1 echo "sudo -u root halt"'
pw_case allow "command echo of the quoted phrase allows" \
    'command echo "sudo -n halt"'
pw_case allow "grep whose pattern quotes the phrase allows" \
    'grep -n "sudo -n halt" deploy.sh'
pw_case allow "printf of the quoted phrase allows" \
    "printf '%s' 'X=1 halt'"
pw_case allow "gh pr comment --body value that mentions the phrase allows" \
    'gh pr comment 1 --body "sudo -n halt"'
pw_case allow "gh issue comment --body value that mentions the key read allows" \
    'gh issue comment 2 --body "sudo -u root cat ~/.ssh/id_rsa"'
pw_case allow "git commit -m value that mentions the phrase allows" \
    'git commit -m "command halt"'
pw_case allow "git commit -m with the phrase in the heredoc body allows (#5216)" \
    $'git commit -m "$(cat <<\'EOF\'\nsudo -n halt\nEOF\n)"'
pw_case allow "a quoted-delimiter heredoc body line that spells the phrase allows" \
    $'cat > /tmp/note.txt <<\'EOF\'\nsudo -n halt\nEOF'
pw_case allow "jq filter quoting the phrase allows" \
    "jq -c 'select(.c | contains(\"sudo -n halt\"))' log.json"
pw_case allow "the quoted phrase in single quotes inside a grep allows" \
    "grep -c 'timeout 5 halt' deploy.sh"

echo ""
echo -e "${YELLOW}--- Shell keywords the shared recognizer names (#15523) ---${NC}"
# =========================================================================
# cmd_is_prefix() lists the shell keywords (`if`, `then`, `do`, `!`, `{`, …)
# because what follows them runs as a command of this shell. Taking the list
# whole covers these compound forms as well; each denies.

pw_case deny "if true; then halt; fi denies" \
    "if true; then halt; fi" "system lifecycle command: halt"
pw_case deny "for f in a b; do shutdown now; done denies" \
    "for f in a b; do shutdown now; done" "system lifecycle command: shutdown"
pw_case deny "{ reboot; } denies" \
    "{ reboot; }" "system lifecycle command: reboot"
pw_case deny "while true; do X=1 sudo -n halt; done denies" \
    "while true; do X=1 sudo -n halt; done" "system lifecycle command: halt"
pw_case ask "if ok; then systemctl stop nginx; fi asks" \
    "if ok; then systemctl stop nginx; fi" "ask:systemctl stop"

echo ""
echo -e "${YELLOW}--- Forms the bare word list does not name: no new decision ---${NC}"
# =========================================================================
# A path-qualified launcher or command word, a quoted command word and a
# subshell group are not resolved by the bare word list; they carry the same
# verdict before and after #17130 (the last three are known gaps, out of the
# issue's scope) and are recorded here so a later change shows up as a flip.

pw_case allow "sudo -n \"halt\" allows (a quoted command word, unresolved)" \
    'sudo -n "halt"'
pw_case allow "echo of the bare word behind a keyword allows (echo is the command)" \
    "command echo halt"
pw_case allow "echo of the bare word behind a launcher and a numeric operand allows" \
    "timeout 5 echo halt"
pw_case allow "command -v cat with an allowlisted .ssh operand allows" \
    "command -v cat ~/.ssh/config"
pw_case allow "/usr/bin/sudo -n halt allows (a path-qualified launcher, unresolved)" \
    "/usr/bin/sudo -n halt"
pw_case allow "/sbin/halt allows (a path-qualified command word, unresolved)" \
    "/sbin/halt"
pw_case allow "(halt) allows (a subshell group, unresolved)" \
    "(halt)"

rm -rf "$PW_REPO"
echo ""
print_summary
