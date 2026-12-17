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
# shellcheck source=tests/hooks/lib/guard-destructive-harness.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/guard-destructive-harness.sh"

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
TMPFS_FIXTURE_MOUNTS="$(mktemp)"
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

# A real on-disk cwd for these cases, deliberately NOT under /tmp: in the
# fixture table /tmp is a tmpfs, and the guard's "already in RAM" exemption
# is keyed on the cwd's own mount. /var/tmp is ext4 in the fixture, so the
# exemption never applies to this cwd and a deny can always name it as the
# on-disk alternative.
TMPFS_WORK="$(mktemp -d /var/tmp/loom-tmpfs-suite.XXXXXX 2>/dev/null || mktemp -d)"
TMPFS_WORK="$(cd "$TMPFS_WORK" && pwd -P)"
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
run_guard_tmpfs() {
    local cmd="$1" cwd="${2:-$TMPFS_CWD}"
    shift 2
    make_input "$cmd" "$cwd" \
        | env REPO_GUARD_MOUNTS_FILE="$TMPFS_FIXTURE_MOUNTS" \
              CARGO_HOME="$TMPFS_EMPTY_CARGO_HOME" \
              "$@" "$GUARD" 2>&1 || true
}

# assert_tmpfs_deny <description> <cmd> [cwd] [ENV=VALUE...]
assert_tmpfs_deny() {
    local description="$1" cmd="$2" cwd="${3:-$TMPFS_CWD}"
    TOTAL=$((TOTAL + 1))
    local output
    output=$(run_guard_tmpfs "$cmd" "$cwd" "${@:4}")
    if jq -e '.hookSpecificOutput | .permissionDecision == "deny" and
        (.permissionDecisionReason | test("RAM-backed (tmpfs|ramfs) mount"))' <<< "$output" >/dev/null 2>&1; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: $description"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: $description"
        echo -e "       Command: $cmd (cwd: $cwd)"
        echo -e "       Expected: deny"
        echo -e "       Got: $output"
    fi
}

# assert_tmpfs_allow <description> <cmd> [cwd] [ENV=VALUE...]
assert_tmpfs_allow() {
    local description="$1" cmd="$2" cwd="${3:-$TMPFS_CWD}"
    TOTAL=$((TOTAL + 1))
    local output
    output=$(run_guard_tmpfs "$cmd" "$cwd" "${@:4}")
    if ! echo "$output" | jq -e '.hookSpecificOutput.permissionDecision' >/dev/null 2>&1; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: $description"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: $description"
        echo -e "       Command: $cmd (cwd: $cwd)"
        echo -e "       Expected: allow (no decision)"
        echo -e "       Got: $output"
    fi
}

# make_tmpfs_repo <config-json> — a git repo under /var/tmp (disk-backed in
# the fixture table) whose .loom/config.json holds the given JSON. Echoes
# the repo path, which becomes the guard's cwd / resolved REPO_ROOT.
make_tmpfs_repo() {
    local dir
    dir="$(mktemp -d /var/tmp/loom-tmpfs-repo.XXXXXX 2>/dev/null || mktemp -d)"
    dir="$(cd "$dir" && pwd -P)"
    git -C "$dir" init -q >/dev/null 2>&1
    mkdir -p "$dir/.loom"
    printf '%s' "$1" > "$dir/.loom/config.json"
    printf '%s' "$dir"
}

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

assert_tmpfs_deny "the same config write via sed -i denies" \
    "sed -i 's|^target-dir.*|target-dir = \"/dev/shm/t\"|' .cargo/config.toml"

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
TMPFS_OVERMOUNT="$(mktemp)"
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
TOTAL=$((TOTAL + 1))
_tmpfs_out=$(run_guard_tmpfs "CARGO_TARGET_DIR=/dev/shm/x cargo build" "$TMPFS_CWD" \
    REPO_GUARD_MOUNTS_FILE="$TMPFS_WORK/no-such-mount-table")
if ! echo "$_tmpfs_out" | jq -e '.hookSpecificOutput.permissionDecision' >/dev/null 2>&1; then
    PASS=$((PASS + 1))
    echo -e "  ${GREEN}PASS${NC}: an absent mount table is silent (no /proc/mounts => no opinion)"
else
    FAIL=$((FAIL + 1))
    echo -e "  ${RED}FAIL${NC}: an absent mount table is silent (no /proc/mounts => no opinion)"
    echo -e "       Got: $_tmpfs_out"
fi

TOTAL=$((TOTAL + 1))
_tmpfs_unreadable="$TMPFS_WORK/unreadable-mounts"
printf 'tmpfs /dev/shm tmpfs rw 0 0\n' > "$_tmpfs_unreadable"
chmod 000 "$_tmpfs_unreadable" 2>/dev/null || true
if [[ -r "$_tmpfs_unreadable" ]]; then
    # Running as root (or on a filesystem that ignores mode bits): the chmod
    # cannot make the file unreadable, so this case cannot be staged.
    PASS=$((PASS + 1))
    echo -e "  ${GREEN}PASS${NC}: an unreadable mount table is silent (SKIPPED: cannot revoke read access here)"
else
    _tmpfs_out=$(run_guard_tmpfs "CARGO_TARGET_DIR=/dev/shm/x cargo build" "$TMPFS_CWD" \
        REPO_GUARD_MOUNTS_FILE="$_tmpfs_unreadable")
    if ! echo "$_tmpfs_out" | jq -e '.hookSpecificOutput.permissionDecision' >/dev/null 2>&1; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: an unreadable mount table is silent"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: an unreadable mount table is silent"
        echo -e "       Got: $_tmpfs_out"
    fi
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
printf '[build]\ntarget-dir = "/dev/shm/from-relative"\n'    > "$TMPFS_CFG/rel/.cargo/config.toml"

assert_tmpfs_deny "a pre-existing repo-local .cargo/config.toml target-dir denies" \
    "cargo build" "$TMPFS_CFG/repo"

assert_tmpfs_deny "the config is found by walking UP to an ancestor, as cargo does" \
    "cargo build" "$TMPFS_CFG/anc/a/b"

assert_tmpfs_deny "the \$CARGO_HOME config is the lowest-precedence fallback" \
    "cargo build" "$TMPFS_CFG/plain" CARGO_HOME="$TMPFS_CFG/home"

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
TOTAL=$((TOTAL + 1))
_tmpfs_out=$(run_guard_tmpfs "cargo build" "$TMPFS_CWD" \
    REPO_GUARD_MOUNTS_FILE="$TMPFS_WORK/no-such-mount-table" CARGO_TARGET_DIR=/dev/shm/x)
if ! echo "$_tmpfs_out" | jq -e '.hookSpecificOutput.permissionDecision' >/dev/null 2>&1; then
    PASS=$((PASS + 1))
    echo -e "  ${GREEN}PASS${NC}: an absent mount table is silent for the ambient shape too"
else
    FAIL=$((FAIL + 1))
    echo -e "  ${RED}FAIL${NC}: an absent mount table is silent for the ambient shape too"
    echo -e "       Got: $_tmpfs_out"
fi

# The already-in-RAM exemption applies to the ambient shape as well.
assert_tmpfs_allow "an ambient export under the cwd's own RAM mount is exempt" \
    "cargo build" "/dev/shm/scratch-repo" CARGO_TARGET_DIR=/dev/shm/scratch-repo/target

# ---------------------------------------------------------------------------
echo ""
echo -e "${YELLOW}--- tmpfs-scratch-dir: the toggles disable only this category ---${NC}"
# ---------------------------------------------------------------------------

TMPFS_OFF_REPO=$(make_tmpfs_repo '{"guards":{"tmpfsScratch":false}}')
TMPFS_ON_REPO=$(make_tmpfs_repo '{"guards":{"tmpfsScratch":true}}')
TMPFS_ABSENT_REPO=$(make_tmpfs_repo '{"champion":{"auto_merge_max_lines":200}}')
TMPFS_BAD_REPO=$(make_tmpfs_repo '{ this is not valid json ')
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

for _tmpfs_dir in "$TMPFS_OFF_REPO" "$TMPFS_ON_REPO" "$TMPFS_ABSENT_REPO" "$TMPFS_BAD_REPO"; do
    [[ -n "$_tmpfs_dir" && "$_tmpfs_dir" != "/" && -d "$_tmpfs_dir/.loom" ]] && rm -rf "$_tmpfs_dir"
done

# ---------------------------------------------------------------------------
echo ""
echo -e "${YELLOW}--- tmpfs-scratch-dir through the dispatcher (the #17469 fallback gap) ---${NC}"
# ---------------------------------------------------------------------------

# Repo Skills' installer unwires its own guard wherever Loom's dispatcher is
# wired, and every real canonical guard today fails dispatcher probe (c), so
# the vendored path is the ONLY generic guard that runs in a dual-install
# repo. The category has to survive that handoff: this is the exact path
# #17469 was reported from.

# make_dispatch_repo — an isolated fake repo with the real dispatcher and
# the real vendored guard in <repo>/.loom/hooks/. Echoes its path.
make_dispatch_repo() {
    local repo
    repo="$(make_tmpfs_repo '{}')"
    mkdir -p "$repo/.loom/hooks" "$repo/.claude/skills/repo/hooks"
    cp "$DISPATCHER_SRC" "$repo/.loom/hooks/guard-destructive.sh"
    cp "$GUARD" "$repo/.loom/hooks/guard-destructive-generic.sh"
    chmod +x "$repo/.loom/hooks/"*.sh
    printf '%s' "$repo"
}

# run_dispatch <repo> <cmd> [ENV=VALUE...] — the dispatcher, as wired.
run_dispatch() {
    local repo="$1" cmd="$2"
    shift 2
    make_input "$cmd" "$repo" \
        | env LOOM_PROJECT_ROOT="$repo" REPO_GUARD_MOUNTS_FILE="$TMPFS_FIXTURE_MOUNTS" \
              CARGO_HOME="$TMPFS_EMPTY_CARGO_HOME" "$@" \
              bash "$repo/.loom/hooks/guard-destructive.sh" 2>/dev/null || true
}

# assert_dispatch <verdict: deny|allow> <description> <output>
# The dispatcher is wired exactly as in a consumer repo, so its verdict is
# read the way Claude Code reads it: no output at all means allow.
assert_dispatch() {
    local want="$1" description="$2" out="$3" got="allow"
    TOTAL=$((TOTAL + 1))
    if [[ -n "$out" ]]; then
        got="$(printf '%s' "$out" | jq -r '.hookSpecificOutput.permissionDecision // "allow"' 2>/dev/null)"
        [[ -n "$got" ]] || got="unparseable"
    fi
    if [[ "$got" == "$want" ]]; then
        PASS=$((PASS + 1))
        echo -e "  ${GREEN}PASS${NC}: $description"
    else
        FAIL=$((FAIL + 1))
        echo -e "  ${RED}FAIL${NC}: $description"
        echo -e "       Expected: $want"
        echo -e "       Got: $out"
    fi
}

# Standalone-Loom repo: no Repo Skills at all -> the vendored path runs.
DSP_REPO="$(make_dispatch_repo)"
assert_dispatch deny "standalone-Loom repo: the tmpfs assignment denies through the dispatcher" \
    "$(run_dispatch "$DSP_REPO" "$TMPFS_INCIDENT")"

assert_dispatch allow "standalone-Loom repo: a disk-backed assignment stays silent through the dispatcher" \
    "$(run_dispatch "$DSP_REPO" "CARGO_TARGET_DIR=$DSP_REPO/target cargo build")"

assert_dispatch allow "standalone-Loom repo: the toggle disables the category through the dispatcher" \
    "$(run_dispatch "$DSP_REPO" "$TMPFS_INCIDENT" REPO_GUARD_TMPFS_SCRATCH=0)"

# A canonical Repo Skills guard that carries the version and
# write-confinement markers but not the search/jq-mask ones (probe (c),
# #5916 — today's real-world Repo Skills shape, and the reason the vendored
# path is the one that runs in every dual-install repo). The dispatcher must
# not exec it: the vendored path keeps the category.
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
rm -rf "$DSP_REPO"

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

# ---------------------------------------------------------------------------
# Cleanup
# ---------------------------------------------------------------------------
rm -f "$TMPFS_FIXTURE_MOUNTS"
rm -rf "$TMPFS_WORK"

echo ""

print_summary
