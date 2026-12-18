#!/usr/bin/env bash
# Test suite for defaults/hooks/guard-destructive-generic.sh — the
# tmpfs-scratch-dir category (issue #17469; forward-port of Repo Skills
# repo#454 and repo#462).
#
# Shared fixtures, assertions and the hermetic baseline live in
# tests/hooks/lib/guard-destructive-harness.sh.
#
# The guard classifies a resolved build/scratch dir against the kernel's
# mount table and denies when it lands on a RAM-backed filesystem. There is
# no portable way for a test to create a real tmpfs mount (and a test that
# only ran on a tmpfs-having Linux host would never run on a developer Mac),
# so every case here drives a FIXTURE mount table through
# REPO_GUARD_MOUNTS_FILE / LOOM_GUARD_MOUNTS_FILE.
#
# Contract families, straight from the issue's acceptance criteria:
#   - deny:  an assignment that resolves onto a tmpfs/ramfs mount is denied,
#            classified by mount fs type (never by path name), for each of
#            the four explicit shapes and the two ambient ones;
#   - allow: a disk-backed path, prose that merely mentions the hazard, and
#            an unreadable/absent mount table are all silent;
#   - toggle: guards.tmpfsScratch, LOOM_GUARD_TMPFS_SCRATCH and
#            REPO_GUARD_TMPFS_SCRATCH each disable the category, without
#            weakening any other guard;
#   - fallback: the dispatcher's vendored path carries the category, so a
#            standalone-Loom repo and a capability-gap canonical guard both
#            keep denying (the gap #17469 is about).
#
# Usage: ./tests/hooks/test-guard-destructive-tmpfs-scratch.sh

set -euo pipefail

# Own one root for all fixtures, including every nested repo. Prefer /var/tmp
# so the test cwd is on disk both in the fixture table and on most hosts.
if ! FIXTURE_PARENT="$(cd -- /var/tmp && pwd -P)" ||
   ! TMPFS_WORK="$(mktemp -d "${FIXTURE_PARENT%/}/loom-tmpfs-suite.XXXXXX" 2>/dev/null)"; then
    FIXTURE_PARENT="$(cd -- "${TMPDIR:-/tmp}" && pwd -P)" || exit 1
    TMPFS_WORK="$(mktemp -d "${FIXTURE_PARENT%/}/loom-tmpfs-suite.XXXXXX")" || exit 1
fi
[[ "$TMPFS_WORK" == "${FIXTURE_PARENT%/}"/loom-tmpfs-suite.* && -d "$TMPFS_WORK" &&
   -O "$TMPFS_WORK" && ! -L "$TMPFS_WORK" ]] || exit 1
: > "$TMPFS_WORK/.tmpfs-fixture" || exit 1
cleanup() {
    if [[ -d "$TMPFS_WORK" && -O "$TMPFS_WORK" && ! -L "$TMPFS_WORK" &&
          -f "$TMPFS_WORK/.tmpfs-fixture" ]]; then
        rm -rf -- "$TMPFS_WORK"
    fi
}
trap cleanup EXIT

# The common harness creates its default repo in TMPDIR during sourcing.
# Keep it under our root too, and retain the harness's abort diagnostics.
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
TMPDIR="$TMPFS_WORK" . "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"
trap '_guard_harness_on_exit "$?" "$BASH_COMMAND"; cleanup' EXIT
[[ "$TEST_REPO" == "$TMPFS_WORK/"* ]] || exit 1
DISPATCHER_SRC="$REPO_ROOT/defaults/hooks/guard-destructive.sh"

# ---------------------------------------------------------------------------
# Fixtures
# ---------------------------------------------------------------------------

# A fixture /proc/mounts. The tmpfs `/tmp` row is load-bearing: the guard
# must classify by mount TYPE, so an entirely ordinary-looking path on a
# systemd-style tmpfs /tmp has to be caught exactly like /dev/shm is. The
# other rows each exercise one property of the lookup:
#   ramfs            classified like tmpfs
#   /mnt/ram\040disk an escaped, disk-backed sibling of /mnt/ram
#   /mnt/build\040fast an escaped RAM mount under the disk-backed /mnt
#   /dev/shm, twice  a later mount at the same mountpoint is an overmount
#                    that shadows the earlier one (ties go to the LAST entry)
#   /home, /var/tmp  disk-backed rows for the silent cases
TMPFS_FIXTURE_MOUNTS="$TMPFS_WORK/mounts"
cat > "$TMPFS_FIXTURE_MOUNTS" <<'EOF'
/dev/sda1 / ext4 rw,relatime 0 0
proc /proc proc rw,nosuid,nodev,noexec 0 0
/dev/sdb1 /var/tmp ext4 rw,relatime 0 0
tmpfs /dev/shm tmpfs rw,nosuid,nodev 0 0
tmpfs /tmp tmpfs rw,nosuid,nodev,size=8G 0 0
tmpfs /private/tmp tmpfs rw,nosuid,nodev,size=8G 0 0
ramfs /mnt/ram ramfs rw,relatime 0 0
/dev/sdb2 /mnt/ram\040disk ext4 rw,relatime 0 0
tmpfs /mnt/build\040fast tmpfs rw,relatime 0 0
/dev/sda2 /home ext4 rw,relatime 0 0
EOF

# Keep the fixture root disk-backed in the mount table even when it had to
# be allocated below a mock tmpfs like /tmp. Escape it as /proc/mounts does.
fixture_mount="$(printf '%s' "$TMPFS_WORK" | sed -e 's/\\/\\134/g' -e 's/ /\\040/g' -e $'s/\t/\\\\011/g')"
printf '/dev/sdb3 %s ext4 rw 0 0\n' "$fixture_mount" >> "$TMPFS_FIXTURE_MOUNTS"
TMPFS_CWD="$TMPFS_WORK/repo"
mkdir -p "$TMPFS_CWD"
git -C "$TMPFS_CWD" init -q >/dev/null 2>&1

# An EMPTY $CARGO_HOME. The guard falls back to `$CARGO_HOME/config.toml`
# when resolving the ambient target dir, so a real one on the machine running
# this suite would leak into every bare `cargo` case. A case that WANTS that
# arm passes its own CARGO_HOME=… after the cwd (env applies assignments left
# to right, so the later one wins).
TMPFS_EMPTY_CARGO_HOME="$TMPFS_WORK/empty-cargo-home"
mkdir -p "$TMPFS_EMPTY_CARGO_HOME"

# run_guard_tmpfs <cmd> <cwd> [ENV=VALUE...]
# Runs the guard with the fixture mount table plus any extra assignments.
# Keep the exit status and the stdout verdict independent of diagnostics.
TMPFS_STDERR="$TMPFS_WORK/hook.stderr"
run_guard_tmpfs() {
    local cmd="$1" cwd="${2:-$TMPFS_CWD}"
    shift 2
    make_input "$cmd" "$cwd" \
        | env REPO_GUARD_MOUNTS_FILE="$TMPFS_FIXTURE_MOUNTS" \
              CARGO_HOME="$TMPFS_EMPTY_CARGO_HOME" \
              "$@" "$GUARD" 2>"$TMPFS_STDERR"
}

# assert_tmpfs_deny <description> <cmd> [cwd] [ENV=VALUE...]
assert_tmpfs_deny() {
    local description="$1" cmd="$2" cwd="${3:-$TMPFS_CWD}"
    TOTAL=$((TOTAL + 1))
    local output rc=0
    output=$(run_guard_tmpfs "$cmd" "$cwd" "${@:4}") || rc=$?
    if [[ "$rc" == 0 ]] && jq -e '.hookSpecificOutput | .permissionDecision == "deny" and
        (.permissionDecisionReason | test("RAM-backed (tmpfs|ramfs) mount"))' <<< "$output" >/dev/null 2>&1; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: $description"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: $description"
        echo -e "       Command: $cmd (cwd: $cwd)"
        echo -e "       Expected: deny"
        echo -e "       Got (exit $rc): $output"
        cat "$TMPFS_STDERR"
    fi
}

# assert_tmpfs_allow <description> <cmd> [cwd] [ENV=VALUE...]
assert_tmpfs_allow() {
    local description="$1" cmd="$2" cwd="${3:-$TMPFS_CWD}"
    TOTAL=$((TOTAL + 1))
    local output rc=0
    output=$(run_guard_tmpfs "$cmd" "$cwd" "${@:4}") || rc=$?
    if [[ "$rc" == 0 && -z "$output" ]]; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: $description"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: $description"
        echo -e "       Command: $cmd (cwd: $cwd)"
        echo -e "       Expected: allow (no decision)"
        echo -e "       Got (exit $rc): $output"
        cat "$TMPFS_STDERR"
    fi
}

# Exercise the actual assertion with a hook that either crashes or emits
# invalid stdout. Neither case can be mistaken for a successful silent allow.
ASSERTION_HOOK="$TMPFS_WORK/assertion-hook"
cat > "$ASSERTION_HOOK" <<'STUB'
#!/usr/bin/env bash
cat >/dev/null
case "$FIXTURE_VERDICT" in
    crash) echo "simulated hook failure" >&2; exit 42 ;;
    invalid) echo "not JSON"; exit 0 ;;
    deny) echo '{"hookSpecificOutput":{"permissionDecision":"deny"}}'; exit 0 ;;
    allow) exit 0 ;;
esac
STUB
chmod +x "$ASSERTION_HOOK"
for fixture_verdict in crash invalid deny allow; do
    TOTAL=$((TOTAL + 1))
    if (
        GUARD="$ASSERTION_HOOK"
        PASS=0 FAIL=0 TOTAL=0
        assert_tmpfs_allow "fixture $fixture_verdict" 'cargo build' "$TMPFS_CWD" "FIXTURE_VERDICT=$fixture_verdict"
        if [[ "$fixture_verdict" == allow ]]; then
            [[ "$PASS" == 1 && "$FAIL" == 0 ]]
        else
            [[ "$PASS" == 0 && "$FAIL" == 1 ]]
        fi
    ) > "$TMPFS_WORK/assertion-result"; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: allow assertion handles $fixture_verdict"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: allow assertion handles $fixture_verdict"
        cat "$TMPFS_WORK/assertion-result"
    fi
done

# make_tmpfs_repo <config-json> — a git repo in the owned fixture root
# whose .loom/config.json holds the given JSON. Echoes
# the repo path, which becomes the guard's cwd / resolved REPO_ROOT.
make_tmpfs_repo() {
    local dir
    dir="$(mktemp -d "$TMPFS_WORK/repo.XXXXXX")" || return 1
    [[ "$dir" == "$TMPFS_WORK"/repo.* && -d "$dir" && -O "$dir" && ! -L "$dir" ]] || return 1
    git -C "$dir" init -q >/dev/null 2>&1 || return 1
    mkdir -p "$dir/.loom" || return 1
    printf '%s' "$1" > "$dir/.loom/config.json" || return 1
    printf '%s' "$dir"
}

TMPFS_OFF_REPO=$(make_tmpfs_repo '{"guards":{"tmpfsScratch":false}}')
TMPFS_ON_REPO=$(make_tmpfs_repo '{"guards":{"tmpfsScratch":true}}')
TMPFS_ABSENT_REPO=$(make_tmpfs_repo '{"champion":{"auto_merge_max_lines":200}}')
TMPFS_BAD_REPO=$(make_tmpfs_repo '{ this is not valid json ')

# Run failed allocations from a disposable checkout canary. In the nested
# failure case the suite has already allocated its own root and must clean it.
ALLOCATION_TEST="$TMPFS_WORK/allocation-test"
mkdir -p "$ALLOCATION_TEST/bin" "$ALLOCATION_TEST/caller/.loom"
printf '%s\n' 'caller config' > "$ALLOCATION_TEST/caller/.loom/config.json"
cat > "$ALLOCATION_TEST/bin/mktemp" <<'STUB'
#!/usr/bin/env bash
if [[ "${2:-}" == $FAIL_TEMPLATE ]]; then
    echo 'simulated fixture allocation failure' >&2
    exit 1
fi
if [[ "${2:-}" == */loom-tmpfs-suite.* ]]; then
    root="$("$REAL_MKTEMP" "$@")" || exit "$?"
    printf '%s\n' "$root" > "$ALLOCATION_RECEIPT"
    printf '%s\n' "$root"
else
    exec "$REAL_MKTEMP" "$@"
fi
STUB
chmod +x "$ALLOCATION_TEST/bin/mktemp"

assert_allocation_failure() {
    local suite="$1" template="$2" expected="$3" rc=0 out allocated
    : > "$ALLOCATION_TEST/root"
    out=$(cd "$ALLOCATION_TEST/caller" &&
        env PATH="$ALLOCATION_TEST/bin:$PATH" REAL_MKTEMP="$(command -v mktemp)" \
            FAIL_TEMPLATE="$template" ALLOCATION_RECEIPT="$ALLOCATION_TEST/root" \
            bash "$REPO_ROOT/tests/hooks/$suite" 2>&1) || rc=$?
    allocated="$(cat "$ALLOCATION_TEST/root")"
    TOTAL=$((TOTAL + 1))
    if [[ "$rc" -eq "$expected" && "$out" == *"simulated fixture allocation failure"* &&
          ( "$template" != '*/repo.*' || -n "$allocated" ) &&
          ( -z "$allocated" || ! -e "$allocated" ) ]] &&
       grep -qx 'caller config' "$ALLOCATION_TEST/caller/.loom/config.json"; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: $suite stops on fixture allocation failure ($template)"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: $suite fixture failure ($template), exit $rc: $out"
    fi
}

assert_allocation_failure test-guard-destructive-tmpfs-scratch.sh '*/loom-tmpfs-suite.*' 1
assert_allocation_failure test-guard-destructive-tmpfs-scratch.sh '*/repo.*' 1
assert_allocation_failure test-guard-vendored-superset.sh '*/loom-guard-superset.*' 2

# A dangerous payload assembled so no literal appears in this file (which
# would trip a running guard when the file is edited/scanned elsewhere).
DANGER="rm -r""f /"

# ---------------------------------------------------------------------------
echo ""
echo -e "${YELLOW}--- tmpfs-scratch-dir: an assignment onto a RAM-backed mount denies (repo#454) ---${NC}"
# ---------------------------------------------------------------------------

assert_tmpfs_deny "CARGO_TARGET_DIR into /dev/shm denies (the loom#8512 incident shape)" \
    "CARGO_TARGET_DIR=/dev/shm/loom-build cargo build --release"

assert_tmpfs_deny "classification is by mount TYPE: a tmpfs /tmp denies too" \
    "CARGO_TARGET_DIR=/tmp/cargo-target cargo build"

assert_tmpfs_deny "TMPDIR into a tmpfs denies (generic scratch root, any build tool)" \
    "TMPDIR=/dev/shm/scratch make -j8"

assert_tmpfs_deny "--target-dir <path> (space-separated) into a tmpfs denies" \
    "cargo build --target-dir /dev/shm/t"

assert_tmpfs_deny "--target-dir=<path> (equals form) into a tmpfs denies" \
    "cargo check --target-dir=/tmp/t"

assert_tmpfs_deny "a ramfs mount denies exactly like tmpfs" \
    "CARGO_TARGET_DIR=/mnt/ram/build cargo test"

assert_tmpfs_deny "export CARGO_TARGET_DIR=<tmpfs> denies (same hazard, different hat)" \
    "export CARGO_TARGET_DIR=/dev/shm/x && cargo build"

assert_tmpfs_deny "env-wrapped assignment denies" \
    "env CARGO_TARGET_DIR=/dev/shm/x cargo build"

assert_tmpfs_deny "sudo -E env TMPDIR=<tmpfs> denies" \
    "sudo -E env TMPDIR=/dev/shm/s make"

assert_tmpfs_deny "the assignment is found in a later shell segment too" \
    "cd /home/u/repo && CARGO_TARGET_DIR=/dev/shm/b cargo build"

assert_tmpfs_deny "a quoted assignment value is unquoted before classifying" \
    "CARGO_TARGET_DIR='/dev/shm/b' cargo build"

assert_tmpfs_deny ".. traversal into a tmpfs is normalized, not evaded" \
    "CARGO_TARGET_DIR=/home/u/../../dev/shm/x cargo build"

assert_tmpfs_deny "longest-prefix wins: a path under tmpfs /dev/shm is not classified by /" \
    "CARGO_TARGET_DIR=/dev/shm cargo build"

assert_tmpfs_deny "an octal-escaped space in a mountpoint is decoded before matching" \
    "CARGO_TARGET_DIR='/mnt/build fast/t' cargo build"

assert_tmpfs_deny "the equals flag keeps an escaped space inside its value" \
    'cargo build --target-dir=/mnt/build\ fast/new'

assert_tmpfs_allow "a quoted assignment selects the disk mount with a space in its name" \
    'CARGO_TARGET_DIR="/mnt/ram disk/t" cargo build'

assert_tmpfs_allow "a quoted flag operand selects the disk mount with a space in its name" \
    'cargo build --target-dir "/mnt/ram disk/t"'

assert_tmpfs_allow "joining quoted and unquoted fragments preserves the target path" \
    'cargo build --target-dir=/mnt/"ram disk"/t'

assert_tmpfs_allow "a quoted TOML assignment selects the disk mount with a space in its name" \
    'echo "target-dir = \"/mnt/ram disk/t\"" >> .cargo/config.toml'

assert_tmpfs_deny "a quoted TOML assignment selects the RAM mount with a space in its name" \
    'echo "target-dir = \"/mnt/build fast/t\"" >> .cargo/config.toml'

assert_tmpfs_deny "writing a tmpfs build.target-dir into .cargo/config.toml denies" \
    'echo "target-dir = \"/dev/shm/t\"" >> .cargo/config.toml'

assert_tmpfs_deny "the same config write via tee denies" \
    "printf 'target-dir = \"/dev/shm/t\"\n' | tee -a .cargo/config.toml"

assert_tmpfs_deny "a literal printf substitution is associated with its attached redirect" \
    "printf 'build.target-dir = \"%s\"\n' /dev/shm/t>.cargo/config.toml"

assert_tmpfs_allow "a superseded stdout redirect does not receive the config data" \
    "echo 'build.target-dir = \"/dev/shm/t\"' > .cargo/config.toml > notes.md"

assert_tmpfs_allow "redirecting only stderr does not write stdout to the Cargo config" \
    "echo 'build.target-dir = \"/dev/shm/t\"' 2> .cargo/config.toml"

assert_tmpfs_deny "the same config write via sed -i denies" \
    "sed -i 's|^target-dir.*|target-dir = \"/dev/shm/t\"|' .cargo/config.toml"

assert_tmpfs_allow "sed can replace a RAM target with a disk target in Cargo config" \
    "sed -i 's|target-dir = \"/dev/shm/old\"|target-dir = \"disk-target\"|' .cargo/config.toml"

assert_tmpfs_deny "sed cannot replace a disk target with a RAM target in Cargo config" \
    "sed -i 's|target-dir = \"disk-target\"|target-dir = \"/dev/shm/new\"|' .cargo/config.toml"

assert_tmpfs_allow "sed -e reads only the replacement even with an escaped delimiter in the search" \
    "sed -i -e 's/target-dir = \"\\/dev\\/shm\\/old\"/target-dir = \"disk-target\"/' .cargo/config.toml"

assert_tmpfs_deny "sed -i with a separate suffix and attached script writes its literal replacement" \
    "sed -i '' -e's|target-dir = \"disk-target\"|target-dir = \"/dev/shm/new\"|' .cargo/config"

assert_tmpfs_allow "a separate Cargo config write does not inspect an unrelated sed replacement" \
    "sed -i 's|old|target-dir = \"/dev/shm/unrelated\"|' notes.md; echo 'target-dir = \"disk-target\"' > .cargo/config.toml"

assert_tmpfs_deny "a literal heredoc written into Cargo config denies" \
    "$(printf 'cat > .cargo/config.toml <<EOF\n[build]\ntarget-dir = "/dev/shm/heredoc"\nEOF')"

assert_tmpfs_deny "a complete Cargo config write can use a top-level dotted build key" \
    "printf 'build . target-dir = \"/dev/shm/dotted\"\n' > .cargo/config.toml"

assert_tmpfs_allow "writing a complete alias table does not set Cargo's build target" \
    "$(printf 'cat > .cargo/config.toml <<EOF\n[alias]\ntarget-dir = "/dev/shm/alias"\nEOF')"

assert_tmpfs_allow "overwriting a Cargo config with a top-level bare key does not set its build target" \
    "printf 'target-dir = \"/dev/shm/bare\"\n' | tee .cargo/config.toml"

assert_tmpfs_allow "a separate Cargo config write does not inspect an unrelated heredoc" \
    "$(printf 'cat > notes.md <<EOF\ntarget-dir = "/dev/shm/unrelated"\nEOF\necho '\''target-dir = "disk-target"'\'' > .cargo/config.toml')"

# A cross invocation reads cargo's own config/env, so it is classified too.
assert_tmpfs_deny "cross counts as a cargo command word for --target-dir" \
    "cross test --target-dir /dev/shm/x"

# The deny must name a sanctioned on-disk alternative and the opt-out, not
# merely refuse.
TOTAL=$((TOTAL + 1))
_tmpfs_msg=$(run_guard_tmpfs "CARGO_TARGET_DIR=/dev/shm/x cargo build" \
    | jq -r '.hookSpecificOutput.permissionDecisionReason // ""' 2>/dev/null || echo "")
if [[ "$_tmpfs_msg" == *"$TMPFS_CWD/target"* && "$_tmpfs_msg" == *"on-disk"* && \
      "$_tmpfs_msg" == *"guards.tmpfsScratch"* ]]; then
    PASS=$((PASS + 1))
    echo -e "  ${GREEN}PASS${NC}: the deny names the sanctioned on-disk location and the guards.tmpfsScratch opt-out"
else
    FAIL=$((FAIL + 1))
    echo -e "  ${RED}FAIL${NC}: the deny names the sanctioned on-disk location and the guards.tmpfsScratch opt-out"
    echo -e "       Expected the message to name an on-disk $TMPFS_CWD/target and guards.tmpfsScratch"
    echo -e "       Got: $_tmpfs_msg"
fi

# The decision log records the category's stable rule tag, the key
# `loom-daemon guards status` maps back to guards.tmpfsScratch (#10434).
TOTAL=$((TOTAL + 1))
_tmpfs_log="$TMPFS_WORK/decisions.log"
run_guard_tmpfs "TMPDIR=/dev/shm/s make" "$TMPFS_CWD" \
    LOOM_GUARD_DECISION_LOG=1 LOOM_GUARD_DECISION_LOG_FILE="$_tmpfs_log" >/dev/null
_tmpfs_tag=$(tail -1 "$_tmpfs_log" 2>/dev/null | jq -r '.pattern // empty' 2>/dev/null || true)
if [[ "$_tmpfs_tag" == "tmpfs-scratch-dir:TMPDIR" ]]; then
    PASS=$((PASS + 1))
    echo -e "  ${GREEN}PASS${NC}: the decision log records the stable rule tag tmpfs-scratch-dir:TMPDIR"
else
    FAIL=$((FAIL + 1))
    echo -e "  ${RED}FAIL${NC}: the decision log records the stable rule tag tmpfs-scratch-dir:TMPDIR"
    echo -e "       Got: ${_tmpfs_tag:-<no record>}"
fi

# Overmount tie: a LATER mount at the same mountpoint shadows the earlier one.
# A second fixture table mounts /dev/shm ext4 after the tmpfs row.
TMPFS_OVERMOUNT="$TMPFS_WORK/overmount"
sed 's|^tmpfs /dev/shm tmpfs rw,nosuid,nodev 0 0$|&\n/dev/sdc1 /dev/shm ext4 rw 0 0|' \
    "$TMPFS_FIXTURE_MOUNTS" > "$TMPFS_OVERMOUNT"
if grep -q '^/dev/sdc1 /dev/shm ext4' "$TMPFS_OVERMOUNT"; then
    assert_tmpfs_allow "a later disk-backed overmount of /dev/shm shadows the tmpfs row" \
        "CARGO_TARGET_DIR=/dev/shm/x cargo build" "$TMPFS_CWD" REPO_GUARD_MOUNTS_FILE="$TMPFS_OVERMOUNT"
else
    echo -e "  ${YELLOW}INFO${NC}: overmount fixture row not written; case skipped"
fi
rm -f "$TMPFS_OVERMOUNT"

# ---------------------------------------------------------------------------
echo ""
echo -e "${YELLOW}--- tmpfs-scratch-dir: a disk-backed path, prose and the unmeasurable are silent ---${NC}"
# ---------------------------------------------------------------------------

assert_tmpfs_allow "an on-disk CARGO_TARGET_DIR is silent" \
    "CARGO_TARGET_DIR=/home/u/repo/target cargo build --release"

assert_tmpfs_allow "an on-disk --target-dir is silent" \
    "cargo build --target-dir /home/u/other/target"

assert_tmpfs_allow "an on-disk TMPDIR is silent" \
    "TMPDIR=/home/u/tmp make"

assert_tmpfs_allow "a plain cargo build with no assignment is silent" \
    "cargo build --release"

assert_tmpfs_allow "a relative target-dir on the disk-backed cwd is silent" \
    "cargo build --target-dir target"

assert_tmpfs_allow "an on-disk build.target-dir config write is silent" \
    'echo "target-dir = \"/home/u/t\"" >> .cargo/config.toml'

assert_tmpfs_allow "prose merely mentioning a tmpfs target-dir is not a config write" \
    'echo "never set target-dir = /dev/shm/t, it pins RAM"'

# repo#461 review: shape 4's three substrings used to be checked
# independently ANYWHERE in the command, so a command that merely mentions
# all three without ever writing into a cargo config false-denied.
assert_tmpfs_allow "a PR comment describing the hazard is not itself a config write" \
    'gh pr comment 461 --body "the deny fires when target-dir = /dev/shm/t lands in .cargo/config.toml; use > /dev/null to hide"'

assert_tmpfs_allow "writing prose to an unrelated file that merely mentions both substrings is silent" \
    'echo "in .cargo/config.toml, target-dir = /dev/shm/t is a hazard" > notes.md'

assert_tmpfs_allow "an unexpanded shell variable is unknowable, so no opinion" \
    'CARGO_TARGET_DIR=$SCRATCH/x cargo build'

# repo#461 second review: shape 3's --target-dir scan is anchored to the
# segment's command word, so text that merely contains the flag is inert.
assert_tmpfs_allow "prose about --target-dir via a non-cargo command word is not a cargo invocation" \
    "echo cargo build --target-dir /dev/shm/x"

assert_tmpfs_allow "a sed -i doc edit mentioning --target-dir is not a cargo invocation" \
    'sed -i "s|old|cargo build --target-dir /dev/shm/x|" README.md'

assert_tmpfs_allow "a heredoc body mentioning --target-dir is not a cargo invocation" \
    "$(printf 'cat > /tmp/notes.md <<EOF\nUse cargo build --target-dir /dev/shm/x\nEOF')"

# …and the anchor must not weaken the genuine positives.
assert_tmpfs_deny "a real cargo invocation after an unrelated command still denies" \
    'python3 -c "print(1)" && cargo build --target-dir /dev/shm/x'

# The "already in RAM" exemption: when the acting cwd is itself on the same
# RAM mount, the assignment redirects nothing into RAM that wasn't already
# there, and the on-disk alternative the message would name does not exist.
assert_tmpfs_allow "a relative target-dir under an already-tmpfs cwd is exempt" \
    "cargo build --target-dir target" "/tmp/scratch-repo"

assert_tmpfs_allow "an absolute target-dir on the cwd's own RAM mount is exempt" \
    "CARGO_TARGET_DIR=/dev/shm/scratch-repo/target cargo build" "/dev/shm/scratch-repo"

# Unmeasurable must not deny: no /proc/mounts (macOS, a sandbox that hides
# it) means NO OPINION. Checked FIRST, before any config is read.
assert_tmpfs_allow "an absent mount table is silent (no /proc/mounts => no opinion)" \
    "CARGO_TARGET_DIR=/dev/shm/x cargo build" "$TMPFS_CWD" \
    REPO_GUARD_MOUNTS_FILE="$TMPFS_WORK/no-such-mount-table"

_tmpfs_unreadable="$TMPFS_WORK/unreadable-mounts"
printf 'tmpfs /dev/shm tmpfs rw 0 0\n' > "$_tmpfs_unreadable"
chmod 000 "$_tmpfs_unreadable" 2>/dev/null || true
if [[ -r "$_tmpfs_unreadable" ]]; then
    # Running as root (or on a filesystem that ignores mode bits): the chmod
    # cannot make the file unreadable, so this case cannot be staged.
    TOTAL=$((TOTAL + 1))
    PASS=$((PASS + 1))
    echo -e "  ${GREEN}PASS${NC}: an unreadable mount table is silent (SKIPPED: cannot revoke read access here)"
else
    assert_tmpfs_allow "an unreadable mount table is silent" \
        "CARGO_TARGET_DIR=/dev/shm/x cargo build" "$TMPFS_CWD" \
        REPO_GUARD_MOUNTS_FILE="$_tmpfs_unreadable"
fi
chmod 644 "$_tmpfs_unreadable" 2>/dev/null || true

# Both env spellings point the guard at the table; REPO_* wins over LOOM_*.
assert_tmpfs_deny "LOOM_GUARD_MOUNTS_FILE alone supplies the mount table" \
    "CARGO_TARGET_DIR=/dev/shm/x cargo build" "$TMPFS_CWD" \
    REPO_GUARD_MOUNTS_FILE= LOOM_GUARD_MOUNTS_FILE="$TMPFS_FIXTURE_MOUNTS"
# (An empty REPO_GUARD_MOUNTS_FILE is "unset" to \${X:-}, so the LOOM name applies.)

assert_tmpfs_allow "REPO_GUARD_MOUNTS_FILE wins over LOOM_GUARD_MOUNTS_FILE" \
    "CARGO_TARGET_DIR=/dev/shm/x cargo build" "$TMPFS_CWD" \
    LOOM_GUARD_MOUNTS_FILE="$TMPFS_FIXTURE_MOUNTS" REPO_GUARD_MOUNTS_FILE="$TMPFS_WORK/no-such-mount-table"

# ---------------------------------------------------------------------------
echo ""
echo -e "${YELLOW}--- tmpfs-scratch-dir: the ambient effective target dir (repo#462) ---${NC}"
# ---------------------------------------------------------------------------

# An exported CARGO_TARGET_DIR the guard inherits: the command is a bare
# `cargo build` and assigns nothing at all.
assert_tmpfs_deny "an ambient exported CARGO_TARGET_DIR on a bare cargo build denies" \
    "cargo build" "$TMPFS_CWD" CARGO_TARGET_DIR=/dev/shm/inherited

assert_tmpfs_deny "the ambient export is classified by mount TYPE too (tmpfs /tmp)" \
    "cargo build --release" "$TMPFS_CWD" CARGO_TARGET_DIR=/tmp/cargo-target

assert_tmpfs_deny "a ramfs ambient export denies, and cross counts as a cargo command word" \
    "cross test" "$TMPFS_CWD" CARGO_TARGET_DIR=/mnt/ram/build

assert_tmpfs_allow "an on-disk ambient export is silent" \
    "cargo build" "$TMPFS_CWD" CARGO_TARGET_DIR="$TMPFS_CWD/target"

# cargo's own precedence: anything explicit on the command SHADOWS the
# ambient value, so the guard must classify what the build will write to.
assert_tmpfs_allow "an explicit on-disk assignment shadows a tmpfs ambient export" \
    "CARGO_TARGET_DIR=$TMPFS_CWD/target cargo build" "$TMPFS_CWD" CARGO_TARGET_DIR=/dev/shm/x

assert_tmpfs_allow "an explicit on-disk --target-dir shadows a tmpfs ambient export" \
    "cargo build --target-dir $TMPFS_CWD/target" "$TMPFS_CWD" CARGO_TARGET_DIR=/dev/shm/x

# TMPDIR does not shadow the cargo target dir: the build still writes to the
# ambient one, so BOTH are hazards and the tmpfs TMPDIR denies outright.
assert_tmpfs_deny "a tmpfs TMPDIR next to a tmpfs ambient export still denies" \
    "TMPDIR=/dev/shm/s cargo build" "$TMPFS_CWD" CARGO_TARGET_DIR=/dev/shm/x

# The deny has to name the thing that actually has to change. "Drop the
# assignment" is unfollowable advice when the command carries no assignment.
TOTAL=$((TOTAL + 1))
_tmpfs_amb_msg=$(run_guard_tmpfs "cargo build" "$TMPFS_CWD" CARGO_TARGET_DIR=/dev/shm/x \
    | jq -r '.hookSpecificOutput.permissionDecisionReason // ""' 2>/dev/null || echo "")
if [[ "$_tmpfs_amb_msg" == *"unset CARGO_TARGET_DIR"* && \
      "$_tmpfs_amb_msg" == *"not by this command"* ]]; then
    PASS=$((PASS + 1))
    echo -e "  ${GREEN}PASS${NC}: the ambient deny says WHERE the value came from and what to change"
else
    FAIL=$((FAIL + 1))
    echo -e "  ${RED}FAIL${NC}: the ambient deny says WHERE the value came from and what to change"
    echo -e "       Got: $_tmpfs_amb_msg"
fi

# A pre-existing `[build] target-dir` in a config file. Real on-disk
# fixtures (the resolution stats config files on disk):
#   $TMPFS_CFG/repo/.cargo/config.toml   -> repo-local
#   $TMPFS_CFG/anc/.cargo/config.toml    -> found by walking up from anc/a/b
#   $TMPFS_CFG/home/config.toml          -> the $CARGO_HOME fallback
#   $TMPFS_CFG/plain/                    -> no config anywhere (control)
#   $TMPFS_CFG/ondisk/.cargo/config.toml -> an on-disk value
#   $TMPFS_CFG/rel/.cargo/config.toml    -> a value RELATIVE to the config file
TMPFS_CFG="$TMPFS_WORK/cfg"
mkdir -p "$TMPFS_CFG/repo/.cargo" "$TMPFS_CFG/anc/.cargo" "$TMPFS_CFG/anc/a/b" \
         "$TMPFS_CFG/home" "$TMPFS_CFG/plain" "$TMPFS_CFG/ondisk/.cargo" \
         "$TMPFS_CFG/rel/.cargo" "$TMPFS_CFG/wrongtable/.cargo"
printf '[build]\ntarget-dir = "/dev/shm/from-repo-config"\n' > "$TMPFS_CFG/repo/.cargo/config.toml"
printf '[build]\ntarget-dir = "/dev/shm/from-ancestor"\n'    > "$TMPFS_CFG/anc/.cargo/config.toml"
printf '[build]\ntarget-dir = "/dev/shm/from-cargo-home"\n'  > "$TMPFS_CFG/home/config.toml"
printf '[build]\ntarget-dir = "%s/target"\n' "$TMPFS_CWD"    > "$TMPFS_CFG/ondisk/.cargo/config.toml"
printf '[build]\ntarget-dir = "target"\n'                    > "$TMPFS_CFG/rel/.cargo/config.toml"

# Give each source its own RAM mount. In ondisk, ignoring the inline
# CARGO_BUILD_TARGET_DIR would select the disk-backed config and allow.
printf 'tmpfs %s tmpfs rw 0 0\n' "$fixture_mount/cfg/rel/target" \
    "$fixture_mount/cfg/ondisk/ramtarget" >> "$TMPFS_FIXTURE_MOUNTS"
assert_tmpfs_deny "a relative repo config selects its RAM-backed target" \
    'cargo build' "$TMPFS_CFG/rel"
assert_tmpfs_deny "a relative inline CARGO_BUILD_TARGET_DIR selects RAM over a disk-backed config" \
    'CARGO_BUILD_TARGET_DIR=ramtarget cargo build' "$TMPFS_CFG/ondisk"

# A worker can export a disk-backed CARGO_TARGET_DIR before the hook starts.
assert_tmpfs_allow "an inherited disk CARGO_TARGET_DIR shadows the relative repo config" \
    'cargo build' "$TMPFS_CFG/rel" CARGO_TARGET_DIR=disk
assert_tmpfs_allow "an inherited disk CARGO_TARGET_DIR shadows inline CARGO_BUILD_TARGET_DIR" \
    'CARGO_BUILD_TARGET_DIR=ramtarget cargo build' "$TMPFS_CFG/ondisk" CARGO_TARGET_DIR=disk
assert_tmpfs_deny "an inline CARGO_TARGET_DIR replaces the inherited disk target" \
    'CARGO_TARGET_DIR=ramtarget cargo build' "$TMPFS_CFG/ondisk" CARGO_TARGET_DIR=disk
assert_tmpfs_deny "a target-dir flag replaces the inherited disk target" \
    'cargo build --target-dir ramtarget' "$TMPFS_CFG/ondisk" CARGO_TARGET_DIR=disk

assert_tmpfs_deny "a pre-existing repo-local .cargo/config.toml target-dir denies" \
    "cargo build" "$TMPFS_CFG/repo"

# These are equivalent complete TOML documents. A missed project key would
# wrongly select the RAM-backed CARGO_HOME target in every allow case.
KEY_REPO="$TMPFS_CFG/key-spellings"
mkdir -p "$KEY_REPO/.cargo" "$KEY_REPO/src"
printf '[package]\nname = "guard-fixture"\nversion = "0.0.0"\n' > "$KEY_REPO/Cargo.toml"
printf 'fn main() {}\n' > "$KEY_REPO/src/main.rs"
for config in $'[build]\ntarget-dir = "target"' $'[build]\n"target-dir" = "target"' \
    'build = { jobs = 1, target-dir = "target" }' \
    '"build"."target\u002ddir" = "target"'; do
    printf '%s\n' "$config" > "$KEY_REPO/.cargo/config.toml"
    if command -v cargo >/dev/null 2>&1; then
        metadata=$(cd "$KEY_REPO" && CARGO_HOME="$TMPFS_CFG/home" cargo metadata --offline --no-deps --format-version 1)
        jq -e --arg target "$KEY_REPO/target" '.target_directory == $target' <<< "$metadata" >/dev/null
    fi
    assert_tmpfs_allow "Cargo's project target wins over the user target for ${config##*$'\n'}" \
        'cargo build' "$KEY_REPO" CARGO_HOME="$TMPFS_CFG/home"
done
printf 'build = { "target-dir" = "/dev/shm/inline-table" }\n' > "$KEY_REPO/.cargo/config.toml"
assert_tmpfs_deny "an inline build table selecting RAM still denies" 'cargo build' "$KEY_REPO"

assert_tmpfs_allow "an inherited CARGO_BUILD_TARGET_DIR overrides a RAM-backed config" \
    'cargo build' "$TMPFS_CFG/repo" CARGO_BUILD_TARGET_DIR=target

assert_tmpfs_allow "an inline CARGO_BUILD_TARGET_DIR overrides a RAM-backed config" \
    'env CARGO_BUILD_TARGET_DIR=target cargo build' "$TMPFS_CFG/repo"

assert_tmpfs_deny "an inline RAM-backed CARGO_BUILD_TARGET_DIR overrides a disk-backed export and config" \
    'CARGO_BUILD_TARGET_DIR=/dev/shm/inline cargo build' "$TMPFS_CFG/ondisk" CARGO_BUILD_TARGET_DIR=target

assert_tmpfs_deny "an inherited RAM-backed CARGO_BUILD_TARGET_DIR overrides a disk-backed config" \
    'cargo build' "$TMPFS_CFG/ondisk" CARGO_BUILD_TARGET_DIR=/dev/shm/inherited

assert_tmpfs_allow "an exported build target applies to a subsequent Cargo invocation" \
    'export CARGO_BUILD_TARGET_DIR=target && cargo build' "$TMPFS_CFG/repo"

assert_tmpfs_allow "unset removes the inherited build target for subsequent invocations" \
    'unset CARGO_BUILD_TARGET_DIR && cargo build' "$TMPFS_CFG/ondisk" CARGO_BUILD_TARGET_DIR=/dev/shm/inherited

assert_tmpfs_allow "an inline Cargo config value overrides a RAM-backed config and build-target environment" \
    "cargo --config 'build.target-dir=\"target\"' build" "$TMPFS_CFG/repo" CARGO_BUILD_TARGET_DIR=/dev/shm/inherited

assert_tmpfs_deny "a RAM-backed equals-form Cargo config argument overrides a disk-backed build-target environment" \
    "cargo build --config='build.target-dir=\"/dev/shm/cli\"'" "$TMPFS_CFG/ondisk" CARGO_BUILD_TARGET_DIR=target

assert_tmpfs_allow "CARGO_TARGET_DIR takes priority over the config layer including --config" \
    "cargo build --config 'build.target-dir=\"/dev/shm/cli\"'" "$TMPFS_CFG/repo" \
    CARGO_TARGET_DIR=target CARGO_BUILD_TARGET_DIR=/dev/shm/inherited

assert_tmpfs_allow "--target-dir takes priority over CARGO_TARGET_DIR and --config" \
    "cargo build --config 'build.target-dir=\"/dev/shm/cli\"' --target-dir target" "$TMPFS_CFG/repo" \
    CARGO_TARGET_DIR=/dev/shm/inherited

assert_tmpfs_deny "a command-local config option does not change the next build's target" \
    "cargo build --config 'build.target-dir=\"target\"' && cargo build" "$TMPFS_CFG/repo"

printf 'build.target-dir = "target"\n' > "$TMPFS_CFG/repo/.cargo/override.toml"
assert_tmpfs_allow "an explicit config file anchors a relative target at its containing directory's parent" \
    "cargo build --config 'build.target-dir=\"/dev/shm/cli\"' --config .cargo/override.toml" "$TMPFS_CFG/repo"

assert_tmpfs_deny "a later config argument setting the same key wins over an explicit config file" \
    "cargo build --config .cargo/override.toml --config 'build.target-dir=\"/dev/shm/cli\"'" "$TMPFS_CFG/repo"

assert_tmpfs_allow "Cargo help remains available when a build would target RAM" \
    'cargo build --help' "$TMPFS_CFG/repo"

assert_tmpfs_allow "Cargo metadata with a separate global color value remains available" \
    'cargo --color always metadata --offline' "$TMPFS_CFG/repo"

assert_tmpfs_allow "Cargo metadata with an equals-form global color value remains available" \
    'cargo --color=always metadata --offline' "$TMPFS_CFG/repo"

assert_tmpfs_allow "Cargo package cleanup with a separate global color value remains available" \
    'cargo --color always clean -p fixture --dry-run' "$TMPFS_CFG/repo"

assert_tmpfs_deny "a global color operand still leaves a Cargo build to check" \
    'cargo --color never build --offline' "$TMPFS_CFG/repo"

assert_tmpfs_allow "a dynamic equals-form target flag leaves the configured target shadowed" \
    'cargo build --target-dir="$TARGET"' "$TMPFS_CFG/repo"

assert_tmpfs_deny "test-runner arguments after -- still leave a Cargo build to check" \
    'cargo test -- --help' "$TMPFS_CFG/repo"

assert_tmpfs_allow "stdout redirection after the Cargo target flag leaves the override in effect" \
    'cargo build --offline --target-dir target >build.log' "$TMPFS_CFG/repo"

assert_tmpfs_allow "stdout redirection before the Cargo target flag leaves the override in effect" \
    'cargo build --offline >build.log --target-dir target' "$TMPFS_CFG/repo"

assert_tmpfs_allow "leading redirection and fd duplication leave the Cargo override in effect" \
    '>|build.log cargo build 2>&1 --target-dir=target' "$TMPFS_CFG/repo"

assert_tmpfs_deny "a redirect operand that looks like a Cargo flag is not an override" \
    "cargo build > '--target-dir'" "$TMPFS_CFG/repo"

assert_tmpfs_deny "a RAM target flag after redirection is still classified" \
    'cargo build >build.log --target-dir=/dev/shm/redirected' "$TMPFS_CFG/ondisk"

mkdir -p "$TMPFS_CFG/legacy/.cargo" "$TMPFS_CFG/legacy-home" "$TMPFS_CFG/relative-home"
printf '[build]\ntarget-dir = "/dev/shm/ignored"\n' > "$TMPFS_CFG/legacy/.cargo/config.toml"
printf '[build]\ntarget-dir = "target"\n' > "$TMPFS_CFG/legacy/.cargo/config"
assert_tmpfs_allow "Cargo selects .cargo/config when both filenames exist" \
    'cargo build' "$TMPFS_CFG/legacy"

printf '[alias]\nb = "build"\n' > "$TMPFS_CFG/legacy/.cargo/config"
assert_tmpfs_allow "a legacy config without a target still shadows its sibling TOML file" \
    'cargo build' "$TMPFS_CFG/legacy"

printf '[build]\ntarget-dir = "/dev/shm/ignored"\n' > "$TMPFS_CFG/legacy-home/config.toml"
printf '[build]\ntarget-dir = "target"\n' > "$TMPFS_CFG/legacy-home/config"
assert_tmpfs_allow "Cargo also selects legacy config in CARGO_HOME" \
    'cargo build' "$TMPFS_CFG/plain" CARGO_HOME="$TMPFS_CFG/legacy-home"

printf '[build]\ntarget-dir = "artifacts"\n' > "$TMPFS_CFG/relative-home/config.toml"
printf 'tmpfs %s/relative-home tmpfs rw 0 0\n' "$fixture_mount/cfg" >> "$TMPFS_FIXTURE_MOUNTS"
assert_tmpfs_allow "a relative Cargo home target resolves beside a RAM-backed CARGO_HOME" \
    'cargo build' "$TMPFS_CFG/plain" CARGO_HOME="$TMPFS_CFG/relative-home"

printf 'tmpfs %s/artifacts tmpfs rw 0 0\n' "$fixture_mount/cfg" >> "$TMPFS_FIXTURE_MOUNTS"
assert_tmpfs_deny "a relative Cargo home target beside CARGO_HOME still denies when on RAM" \
    'cargo build' "$TMPFS_CFG/plain" CARGO_HOME="../relative-home"

assert_tmpfs_deny "the config is found by walking UP to an ancestor, as cargo does" \
    "cargo build" "$TMPFS_CFG/anc/a/b"

assert_tmpfs_deny "the \$CARGO_HOME config is the lowest-precedence fallback" \
    "cargo build" "$TMPFS_CFG/plain" CARGO_HOME="$TMPFS_CFG/home"

mkdir -p "$TMPFS_CFG/disk home"
printf '[build]\ntarget-dir = "disk-target"\n' > "$TMPFS_CFG/disk home/config.toml"
assert_tmpfs_allow "an inline Cargo home replaces an inherited RAM target config" \
    'CARGO_HOME="../disk home" cargo build' "$TMPFS_CFG/plain" CARGO_HOME="$TMPFS_CFG/home"

assert_tmpfs_deny "a relative inline Cargo home supplies its RAM target config" \
    'CARGO_HOME=../home cargo build' "$TMPFS_CFG/plain" CARGO_HOME="$TMPFS_CFG/disk home"

assert_tmpfs_deny "an inline Cargo home applies only to its own invocation" \
    'CARGO_HOME="../disk home" cargo build && cargo build' "$TMPFS_CFG/plain" CARGO_HOME="$TMPFS_CFG/home"

assert_tmpfs_deny "an exported Cargo home applies to subsequent invocations" \
    'export CARGO_HOME=../home; cargo build' "$TMPFS_CFG/plain" CARGO_HOME="$TMPFS_CFG/disk home"

mkdir -p "$TMPFS_CFG/default-home/.cargo"
printf '[build]\ntarget-dir = "/dev/shm/default-cargo-home"\n' > "$TMPFS_CFG/default-home/.cargo/config.toml"
assert_tmpfs_deny "an empty inline Cargo home selects the default user config" \
    'CARGO_HOME= cargo build' "$TMPFS_CFG/plain" CARGO_HOME="$TMPFS_CFG/disk home" HOME="$TMPFS_CFG/default-home"

assert_tmpfs_deny "repo config still wins over an inline Cargo home config" \
    'CARGO_HOME="../disk home" cargo build' "$TMPFS_CFG/repo" CARGO_HOME="$TMPFS_EMPTY_CARGO_HOME"

assert_tmpfs_allow "an on-disk pre-existing config target-dir is silent" \
    "cargo build" "$TMPFS_CFG/ondisk"

assert_tmpfs_allow "no config anywhere means cargo's on-disk default: silent" \
    "cargo build" "$TMPFS_CFG/plain"

# Precedence again, this time config vs. command.
assert_tmpfs_allow "an explicit on-disk --target-dir shadows a tmpfs config target-dir" \
    "cargo build --target-dir $TMPFS_CWD/target" "$TMPFS_CFG/repo"

# Relative paths and Cargo's config lookup use the directory of each
# invocation. A CLI override has scope only in its own invocation.
TMPFS_TOOLS="$TMPFS_CFG/repo/tools with space"
mkdir -p "$TMPFS_TOOLS/.cargo" "$TMPFS_TOOLS/build-output"
printf '[build]\ntarget-dir = "target"\n' > "$TMPFS_TOOLS/.cargo/config.toml"
printf 'tmpfs %s tmpfs rw 0 0\n' "${TMPFS_TOOLS// /\\040}/build-output" >> "$TMPFS_FIXTURE_MOUNTS"

assert_tmpfs_allow "Cargo sees the child config when invoked directly in the child" \
    'cargo build' "$TMPFS_TOOLS"

assert_tmpfs_allow "Cargo sees the same child config after a quoted cd" \
    'cd "tools with space" && cargo build' "$TMPFS_CFG/repo"

assert_tmpfs_allow "Cargo sees the same disk-backed child config inside a subshell" \
    '(cd "tools with space" && cargo build)' "$TMPFS_CFG/repo"

assert_tmpfs_deny "Cargo sees the RAM-backed child config inside a subshell" \
    '(cd rel && cargo build)' "$TMPFS_CFG"

assert_tmpfs_deny "leaving a subshell restores the parent Cargo config" \
    '(cd "tools with space" && cargo build); cargo build' "$TMPFS_CFG/repo"

assert_tmpfs_allow "a multiline subshell restores the parent cwd after a standalone close" \
    "$(printf '(\ncd rel\nprintf "literal )"\ncargo build --target-dir disk-target\n)\ncargo build\n')" "$TMPFS_CFG"

assert_tmpfs_allow "a nested subshell restores the outer subshell cwd before Cargo runs" \
    '(cd "tools with space" && (cd ..); cargo build)' "$TMPFS_CFG/repo"

assert_tmpfs_allow "a subshell on the right side of a pipe keeps its own directory changes" \
    'printf input | (cd "tools with space" && cargo build)' "$TMPFS_CFG/repo"

assert_tmpfs_allow "a subshell does not export its Cargo home to the parent" \
    '(export CARGO_HOME=../home); cargo build' "$TMPFS_CFG/plain" CARGO_HOME="$TMPFS_CFG/disk home"

assert_tmpfs_deny "the next Cargo invocation looks up config from its own directory" \
    'cd "tools with space" && cargo build && cd .. && cargo build' "$TMPFS_CFG/repo"

assert_tmpfs_deny "a disk flag on the first invocation does not shadow config on the second" \
    'cargo build --target-dir target && cargo build' "$TMPFS_CFG/repo"

assert_tmpfs_deny "an inline disk target on the second invocation does not shadow the first" \
    'cargo build && CARGO_TARGET_DIR=target cargo build' "$TMPFS_CFG/repo"

assert_tmpfs_allow "the Cargo flag wins over the inline and inherited targets in its segment" \
    'CARGO_TARGET_DIR=/mnt/ram/build cargo build --target-dir target' "$TMPFS_CWD" CARGO_TARGET_DIR=/dev/shm/ambient

assert_tmpfs_allow "an exported disk target replaces the inherited target for later segments" \
    'export CARGO_TARGET_DIR=target && cargo build' "$TMPFS_CWD" CARGO_TARGET_DIR=/dev/shm/ambient

assert_tmpfs_deny "a relative flag resolves inside the directory reached by cd" \
    'cd "tools with space" && cargo build --target-dir build-output/new' "$TMPFS_CFG/repo"

assert_tmpfs_deny "a relative inherited target also resolves inside the directory reached by cd" \
    'cd "tools with space" && cargo build' "$TMPFS_CFG/repo" CARGO_TARGET_DIR=build-output/new

# Fixtures contain real symlinks but only simulated mount types.
TMPFS_RAM="$TMPFS_WORK/ram-mount"
mkdir -p "$TMPFS_RAM"
printf 'tmpfs %s tmpfs rw 0 0\n' "${TMPFS_RAM// /\\040}" >> "$TMPFS_FIXTURE_MOUNTS"
ln -s "$TMPFS_CWD" "$TMPFS_RAM/disk-link"
ln -s "$TMPFS_RAM" "$TMPFS_CWD/ram-link"
ln -s "$TMPFS_TOOLS" "$TMPFS_RAM/tools-link"
ln -s "$TMPFS_CFG/anc/a/b" "$TMPFS_CWD/ancestor-link"

# The logical parent of the link is the fixture repo. Its physical parent
# instead has a target directory on a separate fixture RAM mount.
mkdir -p "$TMPFS_CFG/outside/deep"
ln -s "$TMPFS_CFG/outside/deep" "$TMPFS_CWD/logical-link"
printf 'tmpfs %s/target tmpfs rw 0 0\n' "${TMPFS_CFG// /\\040}/outside" >> "$TMPFS_FIXTURE_MOUNTS"

assert_tmpfs_allow "cd .. after a symlink follows Bash's logical parent by default" \
    'cd logical-link && cd .. && cargo build --target-dir target'

assert_tmpfs_deny "cd -P .. follows the link's physical parent" \
    'cd logical-link && cd -P .. && cargo build --target-dir target'

assert_tmpfs_deny "cd -P into the link keeps a physical cwd for the next cd .." \
    'cd -P logical-link && cd .. && cargo build --target-dir target'

assert_tmpfs_allow "the final cd mode flag wins when -L follows -P" \
    'cd logical-link && cd -PL .. && cargo build --target-dir target'

assert_tmpfs_deny "set -o physical changes the default cd behavior across a link" \
    'cd logical-link && set -o physical && cd .. && cargo build --target-dir target'

assert_tmpfs_allow "cd -L overrides the physical shell default" \
    'cd logical-link && set -P && cd -L .. && cargo build --target-dir target'

assert_tmpfs_deny "each config write classifies a relative target against its own destination" \
    "echo 'build.target-dir = \"target\"' > .cargo/config.toml; echo 'build.target-dir = \"target\"' > '$TMPFS_RAM/.cargo/config'"

assert_tmpfs_allow "a missing target below a link on RAM resolves to disk" \
    "cargo build --target-dir '$TMPFS_RAM/disk-link/missing/nested'"

assert_tmpfs_deny "the mount is read from the physical parent of a missing target" \
    'cargo build --target-dir ram-link/missing/nested'

assert_tmpfs_allow "the cwd alias and target share the same physical RAM mount" \
    "cargo build --target-dir '$TMPFS_RAM/missing'" "$TMPFS_CWD/ram-link"

assert_tmpfs_allow "a symlinked cwd finds the child config at its physical location" \
    'cargo build' "$TMPFS_RAM/tools-link"

assert_tmpfs_deny "a symlinked cwd finds config in a physical ancestor" \
    'cargo build' "$TMPFS_CWD/ancestor-link"

# The deny must name the config FILE, since that is what has to be edited.
TOTAL=$((TOTAL + 1))
_tmpfs_cfg_msg=$(run_guard_tmpfs "cargo build" "$TMPFS_CFG/repo" \
    | jq -r '.hookSpecificOutput.permissionDecisionReason // ""' 2>/dev/null || echo "")
if [[ "$_tmpfs_cfg_msg" == *"$TMPFS_CFG/repo/.cargo/config.toml"* && \
      "$_tmpfs_cfg_msg" == *"RAM-backed"* ]]; then
    PASS=$((PASS + 1))
    echo -e "  ${GREEN}PASS${NC}: the ambient-config deny names the config file to edit"
else
    FAIL=$((FAIL + 1))
    echo -e "  ${RED}FAIL${NC}: the ambient-config deny names the config file to edit"
    echo -e "       Got: $_tmpfs_cfg_msg"
fi

# A `target-dir` under a table that is NOT [build] must not be read as one.
printf '[alias]\ntarget-dir = "/dev/shm/nope"\n' > "$TMPFS_CFG/wrongtable/.cargo/config.toml"
assert_tmpfs_allow "a target-dir outside the [build] table is not a target-dir" \
    "cargo build" "$TMPFS_CFG/wrongtable"

# Cargo accepts LF and CRLF, including whitespace inside a table header.
# A project target must beat a conflicting home target in each spelling.
mkdir -p "$TMPFS_CFG/table/.cargo"
for line_ending in LF CRLF; do
    ending=$'\n'
    [[ "$line_ending" != CRLF ]] || ending=$'\r\n'
    for table_header in '[build]' '[ build ] # comment' '["build"]'; do
        printf '%s%s%s%s' "$table_header" "$ending" 'target-dir = "target"' "$ending" \
            > "$TMPFS_CFG/table/.cargo/config.toml"
        assert_tmpfs_allow "Cargo project config overrides a RAM-backed home with $line_ending $table_header" \
            'cargo build' "$TMPFS_CFG/table" CARGO_HOME="$TMPFS_CFG/home"
    done
done
printf '[ build ]\r\ntarget-dir = "/dev/shm/project"\r\n' > "$TMPFS_CFG/table/.cargo/config.toml"
assert_tmpfs_deny "a RAM-backed target in a padded CRLF table still denies" \
    'cargo build' "$TMPFS_CFG/table" CARGO_HOME="$TMPFS_CFG/disk home"
assert_tmpfs_deny "a literal config write recognizes a padded CRLF table" \
    "printf '[ build ]\r\ntarget-dir = \"/dev/shm/replacement\"\r\n' > .cargo/config.toml" "$TMPFS_CFG/table"

# Included files have the same precedence as Cargo: later includes win,
# the containing file overrides its includes, and relative target paths
# are anchored at the parent of the directory of the supplying file.
INCLUDE_REPO="$TMPFS_CFG/includes"
mkdir -p "$INCLUDE_REPO/.cargo/nested" "$INCLUDE_REPO/src"
printf '[package]\nname = "guard-includes"\nversion = "0.0.0"\n' > "$INCLUDE_REPO/Cargo.toml"
printf 'fn main() {}\n' > "$INCLUDE_REPO/src/main.rs"
printf 'tmpfs %s tmpfs rw 0 0\n' "$fixture_mount/cfg/includes/.cargo/nested-ram" >> "$TMPFS_FIXTURE_MOUNTS"
printf 'build.target-dir = "target"\n' > "$INCLUDE_REPO/.cargo/outputs.toml"
printf 'build.target-dir = "/dev/shm/included"\n' > "$INCLUDE_REPO/.cargo/ram.toml"
printf 'build.target-dir = "nested-ram"\n' > "$INCLUDE_REPO/.cargo/nested/outputs.toml"
printf 'include = ["nested/outputs.toml"]\n' > "$INCLUDE_REPO/.cargo/chain.toml"
# The second iteration explicitly forces the rolling-upgrade Python path,
# independent of the binary on PATH. Its stdin includes a UTF-8 BOM.
for parser in loom-daemon "$TMPFS_WORK/no-daemon"; do
    printf 'include = ["outputs.toml"]\n' > "$INCLUDE_REPO/.cargo/config.toml"
    if command -v cargo >/dev/null 2>&1; then
        metadata=$(cd "$INCLUDE_REPO" && CARGO_HOME="$TMPFS_CFG/home" cargo metadata --offline --no-deps --format-version 1)
        jq -e --arg target "$INCLUDE_REPO/target" '.target_directory == $target' <<< "$metadata" >/dev/null
    fi
    assert_tmpfs_allow "an included project target wins over the RAM-backed Cargo home ($parser)" \
        'cargo build --offline' "$INCLUDE_REPO" CARGO_HOME="$TMPFS_CFG/home" LOOM_DAEMON_SELF_BIN="$parser"

    printf 'include = ["outputs.toml"]\n' > "$INCLUDE_REPO/.cargo/override.toml"
    assert_tmpfs_allow "an explicit config file resolves its included disk target ($parser)" \
        'cargo build --config .cargo/override.toml' "$INCLUDE_REPO" CARGO_HOME="$TMPFS_CFG/home" LOOM_DAEMON_SELF_BIN="$parser"
    assert_tmpfs_allow "an inline include resolves from the Cargo invocation directory ($parser)" \
        "cargo build --config 'include = [\".cargo/outputs.toml\"]'" "$INCLUDE_REPO" \
        CARGO_HOME="$TMPFS_CFG/home" LOOM_DAEMON_SELF_BIN="$parser"

    printf 'include = ["ram.toml", "outputs.toml"]\n' > "$INCLUDE_REPO/.cargo/config.toml"
    assert_tmpfs_allow "a later include wins over an earlier RAM target ($parser)" \
        'cargo build' "$INCLUDE_REPO" LOOM_DAEMON_SELF_BIN="$parser"

    printf 'include = ["outputs.toml", "ram.toml"]\n' > "$INCLUDE_REPO/.cargo/config.toml"
    assert_tmpfs_deny "a later RAM include wins over an earlier disk target ($parser)" \
        'cargo build' "$INCLUDE_REPO" LOOM_DAEMON_SELF_BIN="$parser"

    printf 'include = ["chain.toml"]\n' > "$INCLUDE_REPO/.cargo/config.toml"
    if command -v cargo >/dev/null 2>&1; then
        metadata=$(cd "$INCLUDE_REPO" && CARGO_HOME="$TMPFS_CFG/home" cargo metadata --offline --no-deps --format-version 1)
        jq -e --arg target "$INCLUDE_REPO/.cargo/nested-ram" '.target_directory == $target' <<< "$metadata" >/dev/null
    fi
    assert_tmpfs_deny "a recursive include anchors the target relative to its own file ($parser)" \
        'cargo build' "$INCLUDE_REPO" LOOM_DAEMON_SELF_BIN="$parser"
    TOTAL=$((TOTAL + 1))
    include_message=$(run_guard_tmpfs 'cargo build' "$INCLUDE_REPO" LOOM_DAEMON_SELF_BIN="$parser" \
        | jq -er '.hookSpecificOutput.permissionDecisionReason' 2>/dev/null) || include_message=""
    if [[ "$include_message" == *"$INCLUDE_REPO/.cargo/nested/outputs.toml"* ]]; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: the included config deny names the supplying file ($parser)"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: the included config deny names the supplying file ($parser): $include_message"
    fi

    printf 'include = ["ram.toml"]\n[build]\ntarget-dir = "target"\njobs = 1\n' > "$INCLUDE_REPO/.cargo/config.toml"
    assert_tmpfs_allow "the containing config overrides an included RAM target ($parser)" \
        'cargo build' "$INCLUDE_REPO" LOOM_DAEMON_SELF_BIN="$parser"

    printf 'include = [{ path = "not-created.toml", optional = true }, { path = "outputs.toml" }]\n' > "$INCLUDE_REPO/.cargo/config.toml"
    assert_tmpfs_allow "a missing optional include does not shadow a later project target ($parser)" \
        'cargo build' "$INCLUDE_REPO" CARGO_HOME="$TMPFS_CFG/home" LOOM_DAEMON_SELF_BIN="$parser"

    printf '\357\273\277[build]\ntarget-dir = "target"\njobs = 1\n' > "$INCLUDE_REPO/.cargo/config.toml"
    assert_tmpfs_allow "a UTF-8 BOM preserves a disk project target over a RAM home ($parser)" \
        'cargo build' "$INCLUDE_REPO" CARGO_HOME="$TMPFS_CFG/home" LOOM_DAEMON_SELF_BIN="$parser"
    printf '\357\273\277build.target-dir = "/dev/shm/bom"\n' > "$INCLUDE_REPO/.cargo/config.toml"
    assert_tmpfs_deny "a UTF-8 BOM preserves a RAM target ($parser)" \
        'cargo build' "$INCLUDE_REPO" LOOM_DAEMON_SELF_BIN="$parser"

    printf 'include = ["ram.toml"]\n' > "$INCLUDE_REPO/.cargo/config.toml"
    assert_tmpfs_allow "an inline include sees the literal replacement of its config ($parser)" \
        "printf '[build]\\ntarget-dir = \"target\"\\njobs = 1\\n' > .cargo/ram.toml && cargo build --config 'include = [\".cargo/ram.toml\"]'" \
        "$INCLUDE_REPO" CARGO_HOME="$TMPFS_CFG/home" LOOM_DAEMON_SELF_BIN="$parser"
    assert_tmpfs_allow "the build sees a multi-key replacement of an included file ($parser)" \
        "printf '[build]\\ntarget-dir = \"target\"\\njobs = 1\\n' > .cargo/ram.toml && cargo build" \
        "$INCLUDE_REPO" CARGO_HOME="$TMPFS_CFG/home" LOOM_DAEMON_SELF_BIN="$parser"

    for invalid_include in 'include = ["missing.toml"]' 'include = ["config.toml"]'; do
        printf '%s\n' "$invalid_include" > "$INCLUDE_REPO/.cargo/config.toml"
        TOTAL=$((TOTAL + 1))
        parse_failure=$(run_guard_tmpfs 'cargo build' "$INCLUDE_REPO" LOOM_DAEMON_SELF_BIN="$parser") || parse_failure=""
        if jq -e '.hookSpecificOutput | .permissionDecision == "deny" and (.permissionDecisionReason | contains("masker-failed"))' \
            <<< "$parse_failure" >/dev/null 2>&1; then
            PASS=$((PASS + 1))
            echo -e "  ${GREEN}PASS${NC}: required include failure remains a parser failure ($parser, $invalid_include)"
        else
            FAIL=$((FAIL + 1))
            echo -e "  ${RED}FAIL${NC}: required include failure remains a parser failure ($parser, $invalid_include): $parse_failure"
        fi
    done
done

# The hook sees the pre-command config. Only a proven full replacement can
# change the target it checks for a subsequent build.
repair_config="printf '[build]\ntarget-dir = \"target\"\n' > .cargo/config.toml"
assert_tmpfs_allow "Cargo sees a literal config replacement before its build" \
    "$repair_config && cargo build --offline" "$TMPFS_CFG/repo"
for parser in loom-daemon "$TMPFS_WORK/no-daemon"; do
    assert_tmpfs_allow "Cargo sees the entire multi-key replacement ($parser)" \
        "printf '[build]\\ntarget-dir = \"target\"\\njobs = 1\\n' > .cargo/config.toml && cargo build --offline" \
        "$TMPFS_CFG/repo" LOOM_DAEMON_SELF_BIN="$parser"
    assert_tmpfs_allow "a complete literal inline-table config replaces the RAM target ($parser)" \
        "printf 'build = { jobs = 1, target-dir = \"target\" }\\n' > .cargo/config.toml && cargo build" \
        "$TMPFS_CFG/repo" LOOM_DAEMON_SELF_BIN="$parser"
    assert_tmpfs_allow "a literal document can remove the RAM target altogether ($parser)" \
        "printf '[build]\\njobs = 1\\n' > .cargo/config.toml && cargo build" \
        "$TMPFS_CFG/repo" LOOM_DAEMON_SELF_BIN="$parser"
    assert_tmpfs_deny "a replacement without a target still falls back to Cargo home ($parser)" \
        "printf '[build]\\njobs = 1\\n' > .cargo/config.toml && cargo build" \
        "$TMPFS_CFG/repo" CARGO_HOME="$TMPFS_CFG/home" LOOM_DAEMON_SELF_BIN="$parser"
    assert_tmpfs_allow "printf percent data survives the config preview record ($parser)" \
        "printf 'build.target-dir = \"%s\"\\n' 'disk%0A' > .cargo/config.toml && cargo build" \
        "$TMPFS_CFG/repo" LOOM_DAEMON_SELF_BIN="$parser"
    assert_tmpfs_deny "a complete replacement that selects RAM is still denied ($parser)" \
        "printf 'build = { jobs = 1, target-dir = \"/dev/shm/replacement\" }\\n' > .cargo/config.toml && cargo build" \
        "$TMPFS_CFG/ondisk" LOOM_DAEMON_SELF_BIN="$parser"
done
mkdir -p "$TMPFS_CFG/link-preview/.cargo"
ln -s ../new.toml "$TMPFS_CFG/link-preview/.cargo/config.toml"
for parser in loom-daemon "$TMPFS_WORK/no-daemon"; do
    assert_tmpfs_allow "a literal replacement creates the target of a dangling config symlink ($parser)" \
        "$repair_config && cargo build" "$TMPFS_CFG/link-preview" \
        CARGO_HOME="$TMPFS_CFG/home" LOOM_DAEMON_SELF_BIN="$parser"
done
mkdir -p "$TMPFS_CFG/plain/.cargo"
assert_tmpfs_allow "a new project config can shadow a RAM-backed home before the build" \
    "$repair_config && cargo build --offline" "$TMPFS_CFG/plain" CARGO_HOME="$TMPFS_CFG/home"
assert_tmpfs_allow "Cargo sees the replacement across an AND-list line break" \
    "$repair_config &&"$'\n cargo build --offline' "$TMPFS_CFG/repo"
assert_tmpfs_allow "a config replacement is resolved from the directory where it runs" \
    "cd repo && $repair_config && cargo build" "$TMPFS_CFG"
assert_tmpfs_deny "a replacement after a build leaves its pre-command RAM target in effect" \
    "cargo build && $repair_config" "$TMPFS_CFG/repo"
assert_tmpfs_deny "a replacement on an alternate branch cannot establish the build target" \
    "true || $repair_config && cargo build" "$TMPFS_CFG/repo"
assert_tmpfs_deny "a newline after an OR operator still leaves the replacement conditional" \
    'true ||'$'\n '"$repair_config && cargo build" "$TMPFS_CFG/repo"
assert_tmpfs_deny "an append cannot replace an existing target-dir" \
    "printf '[build]\ntarget-dir = \"target\"\n' >> .cargo/config.toml && cargo build" "$TMPFS_CFG/repo"
assert_tmpfs_deny "a write to a different file leaves the RAM-backed config in effect" \
    "printf '[build]\ntarget-dir = \"target\"\n' > .cargo/other.toml && cargo build" "$TMPFS_CFG/repo"
printf '[build]\ntarget-dir = "/dev/shm/legacy"\n' > "$TMPFS_CFG/table/.cargo/config"
assert_tmpfs_deny "a literal replacement of a non-selected Cargo file leaves the legacy config in effect" \
    "$repair_config && cargo build" "$TMPFS_CFG/table"
assert_tmpfs_allow "replacing the selected legacy config changes the build target" \
    "${repair_config%.toml} && cargo build" "$TMPFS_CFG/table"
assert_tmpfs_deny "an explicit Cargo target takes priority over a repaired config" \
    "$repair_config && cargo build --target-dir /dev/shm/explicit" "$TMPFS_CFG/repo"

# The ambient path's gate: an ambient value only matters to a command that
# actually invokes cargo.
assert_tmpfs_allow "a non-cargo command does not consult the ambient target dir" \
    "make -j8" "$TMPFS_CWD" CARGO_TARGET_DIR=/dev/shm/x

assert_tmpfs_allow "echo cargo build is not a cargo invocation" \
    "echo cargo build" "$TMPFS_CWD" CARGO_TARGET_DIR=/dev/shm/x

assert_tmpfs_allow "a non-cargo command in a repo with a tmpfs config target-dir is silent" \
    "ls -la" "$TMPFS_CFG/repo"

# …and the prefixes tmpfs_command_targets() steps over are stepped over
# here too, so the anchor must not weaken the positives.
assert_tmpfs_deny "an env-prefixed bare cargo build still resolves the ambient value" \
    "env cargo build" "$TMPFS_CWD" CARGO_TARGET_DIR=/dev/shm/x

assert_tmpfs_deny "the cargo invocation is found in a later shell segment too" \
    "cd $TMPFS_CWD && cargo build" "$TMPFS_CWD" CARGO_TARGET_DIR=/dev/shm/x

# Unmeasurable must not deny, unchanged for the ambient shape.
assert_tmpfs_allow "an absent mount table is silent for the ambient shape too" \
    "cargo build" "$TMPFS_CWD" \
    REPO_GUARD_MOUNTS_FILE="$TMPFS_WORK/no-such-mount-table" CARGO_TARGET_DIR=/dev/shm/x

# The already-in-RAM exemption applies to the ambient shape as well.
assert_tmpfs_allow "an ambient export under the cwd's own RAM mount is exempt" \
    "cargo build" "/dev/shm/scratch-repo" CARGO_TARGET_DIR=/dev/shm/scratch-repo/target

# ---------------------------------------------------------------------------
echo ""
echo -e "${YELLOW}--- tmpfs-scratch-dir: the toggles disable only this category ---${NC}"
# ---------------------------------------------------------------------------

TMPFS_INCIDENT="CARGO_TARGET_DIR=/dev/shm/x cargo build"

# --- Config: guards.tmpfsScratch -------------------------------------------

assert_tmpfs_deny "config default-on: the incident shape denies (guards key absent)" \
    "$TMPFS_INCIDENT" "$TMPFS_ABSENT_REPO"

assert_tmpfs_deny "config explicit-on: the incident shape denies (guards.tmpfsScratch:true)" \
    "$TMPFS_INCIDENT" "$TMPFS_ON_REPO"

assert_tmpfs_deny "config malformed: falls through to guard ON" \
    "$TMPFS_INCIDENT" "$TMPFS_BAD_REPO"

assert_tmpfs_allow "config-off: guards.tmpfsScratch:false allows the explicit shape" \
    "$TMPFS_INCIDENT" "$TMPFS_OFF_REPO"

assert_tmpfs_allow "config-off: the ambient exported shape is allowed too" \
    "cargo build" "$TMPFS_OFF_REPO" CARGO_TARGET_DIR=/dev/shm/x

assert_tmpfs_allow "config-off: the ambient-config shape is allowed too" \
    "cargo build" "$TMPFS_CFG/repo" REPO_GUARD_TMPFS_SCRATCH=0

assert_tmpfs_allow "config-off: a disk-backed assignment stays silent" \
    "CARGO_TARGET_DIR=$TMPFS_CWD/target cargo build" "$TMPFS_OFF_REPO"

# --- Opting out must NOT weaken any other guard ----------------------------

assert_deny "config-off: the catastrophic floor still blocks" \
    "$DANGER" "$TMPFS_OFF_REPO"

assert_deny "config-off: force-push to main still blocked" \
    "git push --force origin main" "$TMPFS_OFF_REPO"

assert_deny "config-off: gh repo delete still blocked" \
    "gh repo delete myrepo --yes" "$TMPFS_OFF_REPO"

# The neighbouring cargo category keeps its own toggle.
_cargo_home_shared="$TMPFS_WORK/shared-cargo-home"
mkdir -p "$_cargo_home_shared"
printf '[build]\ntarget-dir = "%s/shared-target"\n' "$TMPFS_WORK" > "$_cargo_home_shared/config.toml"
assert_deny_env "config-off: the cargo-clean-scope deny is untouched (its own toggle)" \
    "CARGO_HOME=$_cargo_home_shared" "cargo clean" "$TMPFS_OFF_REPO"
assert_deny_env "the cargo-clean-scope check also applies after a global color option" \
    "CARGO_HOME=$_cargo_home_shared" "cargo --color always clean" "$TMPFS_OFF_REPO"

# --- Env: each spelling disables the category ------------------------------

assert_tmpfs_allow "LOOM_GUARD_TMPFS_SCRATCH=0 disables" \
    "$TMPFS_INCIDENT" "$TMPFS_ABSENT_REPO" LOOM_GUARD_TMPFS_SCRATCH=0

assert_tmpfs_allow "REPO_GUARD_TMPFS_SCRATCH=0 disables" \
    "$TMPFS_INCIDENT" "$TMPFS_ABSENT_REPO" REPO_GUARD_TMPFS_SCRATCH=0

assert_tmpfs_allow "LOOM_GUARD_TMPFS_SCRATCH=0 overrides config-on" \
    "$TMPFS_INCIDENT" "$TMPFS_ON_REPO" LOOM_GUARD_TMPFS_SCRATCH=0

assert_tmpfs_allow "REPO_GUARD_TMPFS_SCRATCH=0 overrides config-on" \
    "$TMPFS_INCIDENT" "$TMPFS_ON_REPO" REPO_GUARD_TMPFS_SCRATCH=0

assert_tmpfs_allow "LOOM_GUARD_TMPFS_SCRATCH=false disables (spelling)" \
    "$TMPFS_INCIDENT" "$TMPFS_ABSENT_REPO" LOOM_GUARD_TMPFS_SCRATCH=false

assert_tmpfs_allow "LOOM_GUARD_TMPFS_SCRATCH=no disables (spelling)" \
    "$TMPFS_INCIDENT" "$TMPFS_ABSENT_REPO" LOOM_GUARD_TMPFS_SCRATCH=no

assert_tmpfs_deny "LOOM_GUARD_TMPFS_SCRATCH=1 forces on over config-off" \
    "$TMPFS_INCIDENT" "$TMPFS_OFF_REPO" LOOM_GUARD_TMPFS_SCRATCH=1

assert_tmpfs_deny "REPO_GUARD_TMPFS_SCRATCH=1 forces on over config-off" \
    "$TMPFS_INCIDENT" "$TMPFS_OFF_REPO" REPO_GUARD_TMPFS_SCRATCH=1

assert_tmpfs_deny "REPO_GUARD_TMPFS_SCRATCH=1 wins over a disabling LOOM_* value" \
    "$TMPFS_INCIDENT" "$TMPFS_ABSENT_REPO" LOOM_GUARD_TMPFS_SCRATCH=0 REPO_GUARD_TMPFS_SCRATCH=1

assert_tmpfs_allow "REPO_GUARD_TMPFS_SCRATCH=0 wins over an enabling LOOM_* value" \
    "$TMPFS_INCIDENT" "$TMPFS_ABSENT_REPO" LOOM_GUARD_TMPFS_SCRATCH=1 REPO_GUARD_TMPFS_SCRATCH=0

# An unrecognized env value is ignored, not read as "off".
assert_tmpfs_deny "an unrecognized toggle value leaves the guard on" \
    "$TMPFS_INCIDENT" "$TMPFS_ABSENT_REPO" LOOM_GUARD_TMPFS_SCRATCH=maybe

# --- Env opt-out must NOT weaken any other guard ---------------------------

assert_deny_env "env-off: the catastrophic floor still blocks" \
    LOOM_GUARD_TMPFS_SCRATCH=0 "$DANGER" "$TMPFS_ABSENT_REPO"

assert_deny_env "env-off: force-push to main still blocked" \
    LOOM_GUARD_TMPFS_SCRATCH=0 "git push --force origin main" "$TMPFS_ABSENT_REPO"

# ---------------------------------------------------------------------------
echo ""
echo -e "${YELLOW}--- tmpfs-scratch-dir through the dispatcher (the #17469 fallback gap) ---${NC}"
# ---------------------------------------------------------------------------

# Repo Skills' installer unwires its own guard wherever Loom's dispatcher is
# wired. The vendored path needs the category when the standalone canonical
# hook is absent or fails a capability probe. The pinned v0.29.20 guard passes
# probe (c) and falls back at probe (d).

# make_dispatch_repo — an isolated fake repo with the real dispatcher and
# the real vendored guard in <repo>/.loom/hooks/. Echoes its path.
make_dispatch_repo() {
    local repo
    repo="$(make_tmpfs_repo '{}')" || return 1
    mkdir -p "$repo/.loom/hooks" "$repo/.claude/skills/repo/hooks" || return 1
    cp "$DISPATCHER_SRC" "$repo/.loom/hooks/guard-destructive.sh" || return 1
    cp "$GUARD" "$repo/.loom/hooks/guard-destructive-generic.sh" || return 1
    chmod +x "$repo/.loom/hooks/"*.sh || return 1
    printf '%s' "$repo"
}

# run_dispatch <repo> <cmd> [ENV=VALUE...] — the dispatcher, as wired.
run_dispatch() {
    local repo="$1" cmd="$2"
    shift 2
    make_input "$cmd" "$repo" \
        | env LOOM_PROJECT_ROOT="$repo" REPO_GUARD_MOUNTS_FILE="$TMPFS_FIXTURE_MOUNTS" \
              CARGO_HOME="$TMPFS_EMPTY_CARGO_HOME" "$@" \
              bash "$repo/.loom/hooks/guard-destructive.sh" 2>"$TMPFS_STDERR"
}

# assert_dispatch <verdict: deny|allow> <description> <repo> <cmd> <reason text> [ENV=VALUE...]
# The dispatcher is wired exactly as in a consumer repo, so its verdict is
# read the way Claude Code reads it: no output at all means allow.
assert_dispatch() {
    local want="$1" description="$2" repo="$3" cmd="$4" reason="$5" got="allow" out rc=0
    TOTAL=$((TOTAL + 1))
    out=$(run_dispatch "$repo" "$cmd" "${@:6}") || rc=$?
    if [[ -n "$out" ]]; then
        got="$(jq -er '.hookSpecificOutput.permissionDecision' <<< "$out" 2>/dev/null)" || got="unparseable"
    fi
    if [[ "$rc" == 0 && "$got" == "$want" && ( -z "$reason" || "$out" == *"$reason"* ) ]]; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: $description"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: $description"
        echo -e "       Expected: $want"
        echo -e "       Got (exit $rc): $out"
        cat "$TMPFS_STDERR"
    fi
}

# Standalone-Loom repo: no Repo Skills at all -> the vendored path runs.
DSP_REPO="$(make_dispatch_repo)"
assert_dispatch deny "standalone-Loom repo: the tmpfs assignment denies through the dispatcher" \
    "$DSP_REPO" "$TMPFS_INCIDENT" ""

assert_dispatch allow "standalone-Loom repo: a disk-backed assignment stays silent through the dispatcher" \
    "$DSP_REPO" "CARGO_TARGET_DIR=$DSP_REPO/target cargo build" ""

assert_dispatch allow "standalone-Loom repo: the toggle disables the category through the dispatcher" \
    "$DSP_REPO" "$TMPFS_INCIDENT" "" REPO_GUARD_TMPFS_SCRATCH=0

# This synthetic canonical hook passes the version and write-confinement
# probes and fails probe (c), which requires the search and jq-mask markers.
# The dispatcher uses the vendored hook to check the tmpfs assignment.
DSP_MARK="repo#""29"
printf '#!/usr/bin/env bash\n# fixed per %s\n# implements worktree-write-confinement\necho CANON-RAN\nexit 0\n' "$DSP_MARK" \
    > "$DSP_REPO/.claude/skills/repo/hooks/guard-destructive.sh"
chmod +x "$DSP_REPO/.claude/skills/repo/hooks/guard-destructive.sh"
DSP_OUT="$(run_dispatch "$DSP_REPO" "$TMPFS_INCIDENT")"
TOTAL=$((TOTAL + 1))
if ! grep -q 'CANON-RAN' <<< "$DSP_OUT" && \
      [[ "$(printf '%s' "$DSP_OUT" | jq -r '.hookSpecificOutput.permissionDecision // "allow"' 2>/dev/null)" == "deny" ]]; then
    PASS=$((PASS + 1))
    echo -e "  ${GREEN}PASS${NC}: capability-gap canonical guard is NOT run; the tmpfs assignment still denies on the vendored path"
else
    FAIL=$((FAIL + 1))
    echo -e "  ${RED}FAIL${NC}: capability-gap canonical guard is NOT run; the tmpfs assignment still denies on the vendored path"
    echo -e "       Got: $DSP_OUT"
fi

# A canonical guard that passes all four probes is the one the dispatcher
# defers to (#4894, #5916, #5974) — unchanged by #17469. Whether THAT guard
# carries the tmpfs category is the canonical side of the handoff; the
# reverse direction (the fallback lacking a canonical category) is what
# tests/hooks/test-guard-vendored-superset.sh enforces.
printf '#!/usr/bin/env bash\n# fixed per %s\n# implements worktree-write-confinement\n# masks --comment|--search and --arg|--argjson\n# denies gh-comment-body-literal-at\necho CANON-RAN\nexit 0\n' "$DSP_MARK" \
    > "$DSP_REPO/.claude/skills/repo/hooks/guard-destructive.sh"
DSP_OUT="$(run_dispatch "$DSP_REPO" "$TMPFS_INCIDENT")"
TOTAL=$((TOTAL + 1))
if grep -q 'CANON-RAN' <<< "$DSP_OUT"; then
    PASS=$((PASS + 1))
    echo -e "  ${GREEN}PASS${NC}: a canonical guard passing all four probes IS run (dispatcher contract unchanged)"
else
    FAIL=$((FAIL + 1))
    echo -e "  ${RED}FAIL${NC}: a canonical guard passing all four probes IS run (dispatcher contract unchanged)"
    echo -e "       Got: $DSP_OUT"
fi

# CI supplies the checksum-verified v0.29.20 guard used by the superset suite.
# It passes Quick Install's former check, and the dispatcher requires the
# additional comment-body marker. Exercise both fresh copy and reinstall.
if [[ -n "${LOOM_GUARD_SUPERSET_CANONICAL:-}" ]]; then
    copy_quick_install_hooks() (
        # shellcheck source=../../defaults/scripts/lib/guard-probes.sh
        source "$REPO_ROOT/defaults/scripts/lib/guard-probes.sh"
        # shellcheck source=../install/lib/quick-install-hooks.sh
        source "$REPO_ROOT/tests/install/lib/quick-install-hooks.sh"
        info() { :; }
        success() { :; }
        warning() { :; }
        install_hooks_and_cli "$REPO_ROOT" "$1"
    )
    for install_mode in fresh reinstall; do
        quick_repo="$(make_tmpfs_repo '{}')"
        if [[ "$install_mode" == reinstall ]]; then
            copy_quick_install_hooks "$quick_repo"
        fi
        canonical_dir="$quick_repo/.claude/skills/repo/hooks"
        mkdir -p "$canonical_dir"
        cp "$LOOM_GUARD_SUPERSET_CANONICAL" "$canonical_dir/guard-destructive.sh"
        copy_quick_install_hooks "$quick_repo"
        assert_dispatch deny "Quick Install ($install_mode) retains the vendored tmpfs guard with pinned Repo Skills" \
            "$quick_repo" "$TMPFS_INCIDENT" 'guards.tmpfsScratch:false in .loom/config.json'
    done
fi

# ---------------------------------------------------------------------------
echo ""
echo -e "${YELLOW}--- tmpfs-scratch-dir: fail closed on a failed awk pass (#16331) ---${NC}"
# ---------------------------------------------------------------------------

# tmpfs_command_targets() is an awk pass. A broken awk must not read as
# "no assignment": the status reaches _mask_failed and the final ALLOW
# refuses, naming the pass.
TMPFS_STUB_DIR="$TMPFS_WORK/stub-awk"
mkdir -p "$TMPFS_STUB_DIR"
printf '#!/usr/bin/env bash\nexit 2\n' > "$TMPFS_STUB_DIR/awk"
chmod +x "$TMPFS_STUB_DIR/awk"
_tmpfs_out=$(make_input "TMPDIR=/dev/shm/s make" "$TMPFS_CWD" \
    | env PATH="$TMPFS_STUB_DIR:$PATH" REPO_GUARD_MOUNTS_FILE="$TMPFS_FIXTURE_MOUNTS" \
          CARGO_HOME="$TMPFS_EMPTY_CARGO_HOME" "$GUARD" 2>&1 || true)
TOTAL=$((TOTAL + 1))
if printf '%s' "$_tmpfs_out" | jq -e '.hookSpecificOutput.permissionDecision == "deny"' >/dev/null 2>&1 && \
   printf '%s' "$_tmpfs_out" | jq -r '.hookSpecificOutput.permissionDecisionReason // ""' 2>/dev/null \
       | grep -q 'tmpfs_command_targets'; then
    PASS=$((PASS + 1))
    echo -e "  ${GREEN}PASS${NC}: a broken awk denies masker-failed and names tmpfs_command_targets"
else
    FAIL=$((FAIL + 1))
    echo -e "  ${RED}FAIL${NC}: a broken awk denies masker-failed and names tmpfs_command_targets"
    echo -e "       Got: $_tmpfs_out"
fi

echo ""

print_summary
