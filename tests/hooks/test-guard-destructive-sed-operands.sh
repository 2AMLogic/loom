#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — `sed -i` script
# options vs. file operands under worktree-write-confinement (#11074), and
# the in-place flag in its other spellings: `--in-place`, `-si` (#17261).
#
# Sibling of test-guard-destructive-write-confinement.sh, which owns the rest
# of the #4178 Bash-tool write-confinement surface.
# Shared fixtures, assertions and the GUARD path live in
# tests/hooks/lib/guard-destructive-harness.sh exactly as they do there.
#
# Usage: ./tests/hooks/test-guard-destructive-sed-operands.sh

set -euo pipefail
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

echo -e "${YELLOW}--- sed -i script options vs. file operands (#11074) ---${NC}"
# =========================================================================
# #11074 — `-e`/`-f`/`--expression`/`--file` ARGUMENTS are script text or a
# script file, never file operands, and their presence means there is NO
# positional script: every remaining non-option token is a write target.
#
# Both directions are pinned:
#   * the option argument must not become a phantom target (ALLOW on /tmp)
#   * the first real file operand must not be swallowed as a positional
#     script (DENY on a checkout target) -- including the ATTACHED forms
#     (`-es/a/b/`, `-nes/a/b/`, `--expression=...`, `--file=...`), which carry
#     the script in the same token and so consume nothing after them.
# =========================================================================

WT_REPO=$(make_wt_repo)
EXT="/tmp/loom-test-$$-11074.txt"

# --- Separate-argument forms ---------------------------------------------
assert_allow "sed-operands (#11074): sed -i with multiple -e and an external /tmp target allows" \
    "sed -i -e 's/a/b/' -e 's/c/d/' $EXT" "$WT_REPO"
assert_deny "sed-operands (#11074): sed -i with multiple -e and a main-checkout target still denies" \
    "sed -i -e 's/a/b/' -e 's/c/d/' $WT_REPO/f" "$WT_REPO"
assert_deny "sed-operands (#11074): sed -i with multiple -e and a checkout-relative target still denies" \
    "sed -i -e 's/a/b/' -e 's/c/d/' README.md" "$WT_REPO"
assert_allow "sed-operands (#11074): sed -i -f script.sed with external /tmp target allows" \
    "sed -i -f script.sed $EXT" "$WT_REPO"
assert_deny "sed-operands (#11074): sed -i -f script.sed with checkout-relative target denies" \
    "sed -i -f script.sed README.md" "$WT_REPO"
assert_allow "sed-operands (#11074): sed -i --expression/--file space-separated forms with external target allow" \
    "sed -i --expression 's/a/b/' --expression 's/c/d/' --file s.sed $EXT" "$WT_REPO"
assert_deny "sed-operands (#11074): sed -i --expression space-separated with checkout target denies" \
    "sed -i --expression 's/a/b/' --expression 's/c/d/' README.md" "$WT_REPO"
assert_allow "sed-operands (#11074): sed -i -e single script with external target allows" \
    "sed -i -e 's/a/b/' $EXT" "$WT_REPO"
assert_deny "sed-operands (#11074): sed -i single positional script with checkout target still denies" \
    "sed -i 's/a/b/' README.md" "$WT_REPO"

# --- Attached forms: script in-token, nothing after it consumed -----------
assert_allow "sed-operands (#11074): attached -es/a/b/ + --expression= with external target allow" \
    "sed -i -es/a/b/ --expression=s/c/d/ $EXT" "$WT_REPO"
assert_allow "sed-operands (#11074): attached -nes/a/b/ + --file= with external target allow" \
    "sed -i -nes/a/b/ --file=s.sed $EXT" "$WT_REPO"
assert_deny "sed-operands (#11074): attached -es/a/b/ with checkout-relative target denies" \
    "sed -i -es/a/b/ README.md" "$WT_REPO"
assert_deny "sed-operands (#11074): attached -nes/a/b/ with checkout-relative target denies" \
    "sed -i -nes/a/b/ README.md" "$WT_REPO"
assert_deny "sed-operands (#11074): attached --file=s.sed with checkout-relative target denies" \
    "sed -i --file=s.sed README.md" "$WT_REPO"
assert_deny "sed-operands (#11074): attached --expression=s/a/b/ with checkout-relative target denies" \
    "sed -i --expression=s/a/b/ README.md" "$WT_REPO"
assert_deny "sed-operands (#11074): attached -es/a/b/ with absolute main-checkout target denies" \
    "sed -i -es/a/b/ $WT_REPO/f" "$WT_REPO"
assert_deny "sed-operands (#11074): attached -nes/a/b/ with absolute main-checkout target denies" \
    "sed -i -nes/a/b/ $WT_REPO/f" "$WT_REPO"
assert_deny "sed-operands (#11074): attached --file=s.sed with absolute main-checkout target denies" \
    "sed -i --file=s.sed $WT_REPO/f" "$WT_REPO"
assert_deny "sed-operands (#11074): attached --expression=s/a/b/ with absolute main-checkout target denies" \
    "sed -i --expression=s/a/b/ $WT_REPO/f" "$WT_REPO"
# `-ie` stays GNU suffix `e` + positional script: the checkout target denies.
assert_deny "sed-operands (#11074): -ie (suffix e) + positional script with checkout target denies" \
    "sed -ie 's/a/b/' README.md" "$WT_REPO"

# --- BSD `-i ''` suffix token ------------------------------------------------
assert_allow "sed-operands (#11074): BSD sed -i '' -e with external target allows" \
    "sed -i '' -e 's/a/b/' -e 's/c/d/' $EXT" "$WT_REPO"
assert_deny "sed-operands (#11074): BSD sed -i '' -e with checkout target still denies" \
    "sed -i '' -e 's/a/b/' -e 's/c/d/' README.md" "$WT_REPO"
assert_deny "sed-operands (#11074): BSD sed -i '' attached -es/a/b/ with checkout target denies" \
    "sed -i '' -es/a/b/ README.md" "$WT_REPO"
assert_deny "sed-operands (#11074): BSD sed -i '' positional script with checkout target still denies" \
    "sed -i '' 's/a/b/' README.md" "$WT_REPO"

# --- `--` ends options: every later token is a file operand ----------------
# GNU sed treats `-e`/`-f`/`--file=...` AFTER `--` as filenames; reading them as
# script options would swallow the real target (`-- -e README.md`).
assert_deny "sed-operands (#11074): sed -i -e ... -- -e README.md (-- terminates options) denies" \
    "sed -i -e s/a/b/ -- -e README.md" "$WT_REPO"
assert_deny "sed-operands (#11074): sed -i -e ... -- -f README.md denies" \
    "sed -i -e s/a/b/ -- -f README.md" "$WT_REPO"
assert_deny "sed-operands (#11074): sed -i -e ... -- --file=x README.md denies" \
    "sed -i -e s/a/b/ -- --file=x README.md" "$WT_REPO"
assert_deny "sed-operands (#11074): sed -i -e ... -- --expression README.md denies" \
    "sed -i -e s/a/b/ -- --expression README.md" "$WT_REPO"
assert_deny "sed-operands (#11074): sed -i -e ... -- -es/a/b/ README.md denies" \
    "sed -i -e s/a/b/ -- -es/a/b/ README.md" "$WT_REPO"
assert_deny "sed-operands (#11074): sed -i -e ... -- with absolute main-checkout target denies" \
    "sed -i -e s/a/b/ -- $WT_REPO/f" "$WT_REPO"
assert_deny "sed-operands (#11074): sed -i -- positional script then checkout target denies" \
    "sed -i -- s/a/b/ README.md" "$WT_REPO"
assert_allow "sed-operands (#11074): sed -i -e ... -- with external /tmp target allows" \
    "sed -i -e s/a/b/ -- $EXT" "$WT_REPO"
assert_allow "sed-operands (#11074): sed -i -- positional script with external /tmp target allows" \
    "sed -i -- s/a/b/ $EXT" "$WT_REPO"

rm -rf "$WT_REPO"

echo ""

# =========================================================================
# #17261 — the in-place flag in its OTHER spellings. `has_i` was set only for
# the bare `-i` and for a token STARTING with `-i`, so GNU sed's long form
# `--in-place[=SUFFIX]` (and every getopt_long abbreviation of it) and a
# short cluster whose `i` is not in first position (`-si`, `-Ei`, `-ni.bak`)
# emitted no file target: a main-checkout file was ALLOWED for a real
# in-place edit.
#
# Both directions are pinned:
#   * each in-place spelling DENIES on a main-checkout target, naming the file
#   * an `i` that is NOT the in-place flag — after `-e`/`-f` (it is their
#     script argument) or `-l` (its line-length argument) — emits no write
#     target, so a main-checkout READ still allows
#   * the controls the issue names keep allowing
#
# Fixture: a real linked managed worktree (make_wt_repo_linked), the issue's:
# IP_WT is the acting cwd, IP_MAIN its main checkout.
#
# A leading redirection before the command word (`2>/dev/null sed …`), the
# issue's fifth row, is #17168's concern, not this one.
# =========================================================================

IP_MAIN=$(make_wt_repo_linked)
IP_WT="$IP_MAIN/.loom/worktrees/issue-1"
printf 'a\n' > "$IP_MAIN/f.sh"
: > "$IP_WT/src/ok.sh"

# ip_deny_names <description> <option-token> — `sed <option-token> s/a/b/
# <main>/f.sh` from the linked worktree cwd is DENIED, and the deny names the
# file: the reason matches  write to '<main>/f.sh' resolves to the main
# repository checkout.  ip_allow — the same command shape, expected to allow.
ip_deny_names() {
    assert_deny_reason_matches "$1" "sed $2 s/a/b/ $IP_MAIN/f.sh" \
        "write to '$IP_MAIN/f\\.sh' resolves to the main repository checkout" "$IP_WT"
}
ip_allow() {
    assert_allow "$1" "sed $2 s/a/b/ $IP_MAIN/f.sh" "$IP_WT"
}

# --- The issue's rows: in-place spellings the scanner did not know ---------
ip_deny_names "sed-operands (#17261 control): -i on a main-checkout target denies, file named" \
    '-i'
ip_deny_names "sed-operands (#17261): --in-place on a main-checkout target denies, file named" \
    '--in-place'
ip_deny_names "sed-operands (#17261): --in-place=.bak on a main-checkout target denies, file named" \
    '--in-place=.bak'
ip_deny_names "sed-operands (#17261): short cluster -si on a main-checkout target denies, file named" \
    '-si'

# --- The same flag: other cluster orders and suffixes ----------------------
ip_deny_names "sed-operands (#17261): cluster -Ei (uppercase flag before i) on a main-checkout target denies" \
    '-Ei'
ip_deny_names "sed-operands (#17261): cluster -ni.bak (attached suffix after a flag) on a main-checkout target denies" \
    '-ni.bak'
ip_deny_names "sed-operands (#17261): cluster -nEi on a main-checkout target denies" \
    '-nEi'

# --- getopt_long abbreviations of --in-place: `--i` is unambiguous (no
# other long option starts with i), so each prefix is the same flag ---------
ip_deny_names "sed-operands (#17261): abbreviated --i (= --in-place) on a main-checkout target denies" \
    '--i'
ip_deny_names "sed-operands (#17261): abbreviated --in-plac=.bak on a main-checkout target denies" \
    '--in-plac=.bak'

# --- Combined with the #11074 script options and `--`: the file operands are
# still found on both sides of the new spellings ----------------------------
assert_deny_reason_matches "sed-operands (#17261): --in-place with a separate -e script denies, file named" \
    "sed --in-place -e 's/a/b/' $IP_MAIN/f.sh" \
    "write to '$IP_MAIN/f\\.sh' resolves to the main repository checkout" "$IP_WT"
assert_deny_reason_matches "sed-operands (#17261): -si with an attached --expression= script denies, file named" \
    "sed -si --expression=s/a/b/ $IP_MAIN/f.sh" \
    "write to '$IP_MAIN/f\\.sh' resolves to the main repository checkout" "$IP_WT"
assert_deny_reason_matches "sed-operands (#17261): --in-place then -- (positional script, file operand) denies, file named" \
    "sed --in-place -- s/a/b/ $IP_MAIN/f.sh" \
    "write to '$IP_MAIN/f\\.sh' resolves to the main repository checkout" "$IP_WT"

# --- An `i` that is NOT the in-place flag: no write target is emitted, so a
# main-checkout file is only read ------------------------------------------------
ip_allow "sed-operands (#17261): -ei (i is the -e script argument) is not in-place: main-checkout read allows" \
    '-ei'
ip_allow "sed-operands (#17261): -nei (i follows -e in the cluster) is not in-place: main-checkout read allows" \
    '-nei'
ip_allow "sed-operands (#17261): -l50i (i is inside the -l line-length argument) is not in-place: main-checkout read allows" \
    '-l50i'

# --- Controls the issue names keep allowing ---------------------------------
assert_allow "sed-operands (#17261): sed -n 1p on a main-checkout file (a read) allows" \
    "sed -n 1p $IP_MAIN/f.sh" "$IP_WT"
assert_allow "sed-operands (#17261): sed --in-place on a worktree file allows" \
    "sed --in-place s/a/b/ src/ok.sh" "$IP_WT"
assert_allow "sed-operands (#17261): sed -si on an external /tmp target allows" \
    "sed -si s/a/b/ $EXT" "$IP_WT"

rm -rf "$IP_MAIN"

echo ""

# =========================================================================

print_summary
