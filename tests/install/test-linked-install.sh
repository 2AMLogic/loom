#!/usr/bin/env bash
# Test suite for linked install mode (#16399, parent #16387).
#
# Usage: ./tests/install/test-linked-install.sh
#
# Linked install mode installs Loom once per machine under <link-root>/loom/
# and a consumer commits eight directory symlinks into a channel of it, so a
# release moves one channel pointer and changes nothing in any consumer
# (docs/design/linked-install-mode.md). The installer itself is the daemon's
# (`loom-daemon linked-install`, `loom-daemon init --link`) and is covered by
# loom-daemon/src/init/linked/tests.rs; this suite needs no binary. It builds
# the layout by hand from the real defaults/ tree and pins what the rest of
# Loom owes a consumer that holds it:
#
#   1. the spot-check invariant (L3): exactly eight committed symlinks, no
#      per-file link, and the linked-mode marker with none of the copy-mode
#      stamps;
#   2. a Builder, Judge and Doctor session's Loom surface — the PreToolUse
#      guards, the project-root resolver, worktree.sh creating the Builder's
#      worktree in the consumer, the guards-installed and main-clean checks,
#      verify-install and the resync offer — completes in the consumer and
#      writes nothing under the link root: the root is fingerprinted, and
#      digested by GNU tar where there is one, before and after, and nothing
#      under it is newer than a stamp kept outside it (#16387, criteria 2
#      and 5);
#   3. activating a newer version leaves the consumer with no diff, no commit
#      and nothing to refresh;
#   4. resync-installed.sh on a linked consumer: exit 0 with `linked: nothing
#      to refresh` when the layouts agree, exit 2 naming the difference when
#      they do not, and never a write;
#   5. that verdict depends on neither the marker's shape nor the parser
#      (#17125): a marker written on one line and a link root holding a double
#      quote read the same through the reader's jq, python3 and awk backends,
#      and a missing reader stops only a marker that may be linked;
#   6. verify-install.sh passes an intact linked consumer and fails a drifted
#      one;
#   7. uninstall removes only the symlinks and leaves the host tree
#      byte-identical;
#   8. install.sh --host and install.sh --link hand their arguments to the
#      daemon.
#
# The host tree is read-only for most cases and writable for the role runs:
# a read-only tree also makes a write fail, which cannot tell "never tried"
# from "tried and was refused".
#
# Exit code 0 = all tests pass, 1 = failures detected.

set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
INSTALL_SH="$REPO_ROOT/install.sh"
UNINSTALL_SH="$REPO_ROOT/scripts/uninstall-loom.sh"

source "$SCRIPT_DIR/lib/assert.sh"

# assert_ne <desc> <unwanted> <actual> — passes when the two differ.
assert_ne() {
  TOTAL=$((TOTAL + 1))
  if [[ "$2" != "$3" ]]; then
    echo -e "${GREEN}PASS${NC}: $1"
    PASS=$((PASS + 1))
  else
    echo -e "${RED}FAIL${NC}: $1"
    echo "  unexpected: '$3'"
    FAIL=$((FAIL + 1))
  fi
}

# summary — the one exit path, for a run that reached the end and for
# fixture_fail.
summary() {
  echo ""
  echo "=========================================="
  echo -e "Results: ${PASS} passed, ${FAIL} failed, ${TOTAL} total"
  echo "=========================================="
  if [[ $FAIL -gt 0 ]]; then
    exit 1
  fi
  exit 0
}

# fixture_fail <what could not be built> — end the run as a failure. Every
# assertion after an unbuilt fixture measures nothing, so the error must not
# be left on stderr for a green summary to follow (#16900).
fixture_fail() {
  echo -e "${RED}FAIL${NC}: fixture: $1"
  FAIL=$((FAIL + 1))
  TOTAL=$((TOTAL + 1))
  summary
}

# BSD sed(1) takes `-i` with a MANDATORY suffix argument, so `sed -i "s/a/b/" f`
# reads the script as the suffix and f's NAME as the script: it fails and the
# file is left alone. On the macOS runner that kept a marker whole (#16817).
# Defined for the whole suite so a GNU-only in-place edit fails on every
# runner, with the reason on stderr. An edit goes through a copy instead.
sed() {
  if [[ "${1:-}" == -i ]]; then
    printf 'sed: -i needs its suffix attached (`sed -i.bak`): %s\n' "$*" >&2
    return 1
  fi
  command sed "$@"
}

# file_mtime <path> — epoch mtime. GNU `stat -c` first (it is an illegal
# option on BSD/macOS, so it fails cleanly there), then BSD `stat -f %m`. The
# reverse order MISFIRES on GNU: `stat -f %m <path>` there means
# --file-system (a bare mode flag), which prints a multi-line filesystem
# report to STDOUT while exiting non-zero.
file_mtime() {
  local v
  if ! v="$(stat -c %Y "$1" 2>/dev/null)" || [[ ! "$v" =~ ^[0-9]+$ ]]; then
    v="$(stat -f %m "$1" 2>/dev/null)" && [[ "$v" =~ ^[0-9]+$ ]] || return 1
  fi
  printf '%s\n' "$v"
}

# file_sha256 <path> — the SHA-256 of the file's bytes by sha256sum, or by the
# shasum that macOS ships in its place.
file_sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  else
    shasum -a 256 "$1" | awk '{print $1}'
  fi
}

# stream_sha256 — file_sha256 for what arrives on stdin.
stream_sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum | awk '{print $1}'
  else
    shasum -a 256 | awk '{print $1}'
  fi
}

# phys <dir> — a directory's physical path: `git rev-parse --show-toplevel`
# answers one (`/tmp` is `/private/tmp` on macOS), and so do the comparisons.
phys() { (cd "$1" 2>/dev/null && pwd -P); }

# The digest of #16387's closeout procedure: the whole link root as one archive
# in name order, hashed. It needs GNU tar — `--sort=name` and `--format=gnu`
# are its (gtar where Homebrew installed it beside bsdtar) — so it is a second
# leg beside `fingerprint`, which runs everywhere; a host without GNU tar
# skips this leg and says so.
GNU_TAR=""
for candidate in tar gtar; do
  if command -v "$candidate" >/dev/null 2>&1 && [[ "$("$candidate" --version 2>/dev/null)" == *"GNU tar"* ]]; then
    GNU_TAR="$(command -v "$candidate")"
    break
  fi
done
tar_digest() {
  local digest
  digest="$(set -o pipefail; "$GNU_TAR" --sort=name --format=gnu -cf - -C "$1" . | stream_sha256)" || return 1
  [[ "$digest" =~ ^[0-9a-f]{64}$ ]] || return 1
  printf '%s\n' "$digest"
}

# host_readonly / host_writable — the version trees are immutable once
# written; the `loom/` directory above them stays writable, since a channel
# pointer is created beside them.
host_readonly() { local tree; for tree in "$HOST"/versions/*; do chmod -R a-w "$tree"; done; }
host_writable() { local tree; for tree in "$HOST"/versions/*; do chmod -R u+w "$tree"; done; }

WORK="$(mktemp -d)"
LINK_ROOT="$WORK/opt-2amlogic"
HOST="$LINK_ROOT/loom"
cleanup() {
  # Invoked by the EXIT trap below.
  # shellcheck disable=SC2317
  chmod -R u+w "$WORK" 2>/dev/null
  rm -rf "$WORK"
}
trap cleanup EXIT

# Hermetic: no host state, none of a dispatched session's overrides.
export HOME="$WORK/home"
export LOOM_DAEMON_BIN_DIR="$WORK/no-such-bin"
export GIT_AUTHOR_NAME="test" GIT_AUTHOR_EMAIL="test@example.com"
export GIT_COMMITTER_NAME="test" GIT_COMMITTER_EMAIL="test@example.com"
# LOOM_WORKTREE_ROOT, LOOM_DEFAULT_BRANCH and LOOM_BUILDER_CLAIM are three of
# worktree.sh's inputs: where the worktree goes, which branch it starts from,
# and whether a strict Builder's ownership is asked (it cannot be, here).
unset LOOM_FORCE_SCOPE LOOM_GUARD_DECISION_LOG LOOM_SWEEP_ID LOOM_WORKTREE_PATH \
      LOOM_WORKSPACE LOOM_ROLE LOOM_HOOKS_HOME LOOM_NATIVE_GUARD_DIR \
      LOOM_PROJECT_ROOT CLAUDE_PROJECT_DIR LOOM_RESYNC_FORCE LOOM_RESYNC_OUTPUT \
      LOOM_WORKTREE_ROOT LOOM_DEFAULT_BRANCH LOOM_BUILDER_CLAIM
# These cases test the bash guards; the Rust guard (#17242) would answer first.
export LOOM_GUARD_ENGINE=bash
unset REPO_GUARD_ENGINE

# <consumer path>:<directory in the version tree>, in the layout's order.
LINKS=(
  ".loom/scripts:scripts" ".loom/roles:roles" ".loom/docs:docs"
  ".loom/runtimes:runtimes" ".loom/bin:bin" ".loom/hooks:hooks"
  ".claude/commands/loom:commands/loom" ".agents/skills/loom:skills"
)
link_paths() { local pair; for pair in "${LINKS[@]}"; do printf '%s\n' "${pair%%:*}"; done; }

# make_version <version> — one release's tree, built as the installer builds
# it from defaults/, then made read-only.
make_version() {
  local v="$1" tree="$HOST/versions/$1" f
  mkdir -p "$tree/bin" "$tree/hooks" "$tree/commands/loom"
  cp -RL "$REPO_ROOT/defaults/scripts" "$tree/scripts"
  rm -rf "$tree/scripts/tests"
  cp -RL "$REPO_ROOT/defaults/roles" "$tree/roles"
  cp -RL "$REPO_ROOT/defaults/docs" "$tree/docs"
  cp -RL "$REPO_ROOT/defaults/runtimes" "$tree/runtimes"
  cp "$REPO_ROOT/defaults/.loom/bin/loom" "$tree/bin/loom"
  for f in "$REPO_ROOT"/defaults/hooks/*.sh; do cp "$f" "$tree/hooks/"; done
  cp -RL "$REPO_ROOT/defaults/.claude/commands/loom/." "$tree/commands/loom/"
  cp -RL "$REPO_ROOT/defaults/.agents/skills" "$tree/skills"
  cp -RL "$REPO_ROOT/defaults/.claude/agents" "$tree/agents"
  cp "$REPO_ROOT/defaults/.loom/CLAUDE.md" "$tree/CLAUDE.md"
  cp "$REPO_ROOT/defaults/.loom/AGENTS.md" "$tree/AGENTS.md"
  cp "$REPO_ROOT/defaults/pricing.json" "$tree/pricing.json"
  printf '%s\n' "$v" > "$tree/VERSION"
  printf '1\n' > "$tree/layout_version"
  chmod -R a-w "$tree"
}

# fingerprint <dir> — every entry (files, dirs, links) with file contents and
# mtimes, each read in a form both userlands have. A failed read invalidates
# the whole fingerprint so two incomplete snapshots cannot compare equal.
fingerprint() {
  local dir="$1" f digest mtime
  (cd "$dir" && find . | sort | while IFS= read -r f; do
    mtime="$(file_mtime "$f")" || exit 1
    if [[ -f "$f" && ! -L "$f" ]]; then
      digest="$(file_sha256 "$f")" && [[ -n "$digest" ]] || exit 1
      printf '%s %s %s\n' "$f" "$digest" "$mtime"
    else
      printf '%s %s\n' "$f" "$mtime"
    fi
  done)
}

# make_consumer <dir> <channel> [host] — a linked consumer, as `loom-daemon
# init --link` leaves one: the eight links, the linked-mode marker and the
# files it needs to run. Committed. <dir> must not exist yet: a case that
# rebuilds a consumer another case changed gets that case's fixture, not a
# fresh one, and `ln -s` onto its links aims at the host tree. <host> is the
# host install (`<link root>/loom`, $HOST unless given); the marker records
# that link root. Any step that fails ends the run (#16900).
make_consumer() {
  local c="$1" channel="$2" host="${3:-$HOST}" pair version
  [[ ! -e "$c" ]] || fixture_fail "make_consumer $c: it exists already; a case needs a consumer of its own"
  mkdir -p "$c/.loom" "$c/.claude/commands" "$c/.agents/skills" || fixture_fail "make_consumer $c: mkdir"
  git -C "$c" init -q || fixture_fail "make_consumer $c: git init"
  for pair in "${LINKS[@]}"; do
    ln -s "$host/$channel/${pair#*:}" "$c/${pair%%:*}" || fixture_fail "make_consumer $c: ln -s ${pair%%:*}"
  done
  version=$(cat "$host/$channel/VERSION") || fixture_fail "make_consumer $c: read $channel/VERSION"
  jq -n --arg root "${host%/*}" --arg channel "$channel" --arg version "$version" \
    --arg host_dir "$host/$channel" --args '
    $ARGS.positional | map(split(":") | {path: .[0], target: ($host_dir + "/" + .[1])}) |
    {
      mode: "linked",
      link_root: $root,
      channel: $channel,
      layout_version: 1,
      min_version: $version,
      links: map(.path),
      installed_links: .
    }' "${LINKS[@]}" > "$c/.loom/install-metadata.json" || fixture_fail "make_consumer $c: the linked marker"
  printf '{\n  "terminals": []\n}\n' > "$c/.loom/config.json" || fixture_fail "make_consumer $c: config.json"
  # The Loom-managed .gitignore block (runtime state), so a manifest or a
  # guard log is not mistaken for a diff.
  cat > "$c/.gitignore" <<'EOF' || fixture_fail "make_consumer $c: .gitignore"
# >>> loom-managed (do not edit) >>>
.loom/loom-source-path
.loom/manifest.json
.loom/logs/
.loom/worktrees/
.loom/state/
.loom/sweep-checkpoint/
.loom/sweep-run/
.loom/exit-codes/
.loom/stats/
.loom/gh-config/
.loom/account-health.json
# <<< loom-managed <<<
EOF
  printf '# consumer\n' > "$c/README.md" || fixture_fail "make_consumer $c: README.md"
  # The installer ends by generating the manifest; `verify` needs it.
  (cd "$c" && "$c/.loom/scripts/verify-install.sh" generate --quiet) >/dev/null ||
    fixture_fail "make_consumer $c: generate the checksum manifest"
  (cd "$c" && git add -A && git commit -q -m "Link Loom") || fixture_fail "make_consumer $c: the commit"
}

# guard_input <tool> <json of tool_input> <cwd>
guard_input() {
  jq -n --arg tool "$1" --argjson input "$2" --arg cwd "$3" \
    '{tool_name: $tool, tool_input: $input, cwd: $cwd}'
}

BASH_LS='{"command": "ls -la"}'

# decision <guard output> — allow, ask or deny (no document is an allow).
decision() {
  [[ -n "$1" ]] || { printf 'allow'; return; }
  printf '%s' "$1" | jq -r '.hookSpecificOutput.permissionDecision // "allow"' 2>/dev/null
}

# run_guard <consumer> <guard> [args...] — one PreToolUse guard of the
# consumer's own (linked) hooks tree, run for a tool call in that consumer
# the way the wired launcher runs it: LOOM_PROJECT_ROOT is the consumer and
# the payload is on stdin.
run_guard() {
  local c="$1"
  local script="$c/.loom/hooks/$2"; shift 2
  (cd "$c" && LOOM_PROJECT_ROOT="$c" "$script" "$@")
}

# role_run <role> <consumer> — the Loom surface one Builder, Judge or Doctor
# session exercises, short of the forge: every tool call passes the
# PreToolUse guards, the project root resolves to the consumer, and the
# session's own checks run. Fails (return 1) on the first unexpected result.
role_run() {
  local role="$1" c="$2" guard out rc
  for guard in guard-destructive.sh guard-loom-workflow.sh; do
    out="$(guard_input Bash "$BASH_LS" "$c" | run_guard "$c" "$guard" 2>/dev/null)"; rc=$?
    [[ $rc -eq 0 && "$(decision "$out")" == "allow" ]] || {
      echo "  $role: $guard did not let a plain command through: rc=$rc out=$out" >&2; return 1; }
  done
  # Where the role's edit goes. Until a managed worktree exists that is the
  # consumer itself; once the Builder's is there, the worktree: from then on
  # guard-worktree-paths.sh denies the main checkout and allows a worktree
  # (#4245).
  local edit="$c/README.md"
  [[ ! -d "$c/.loom/worktrees/issue-$BUILDER_ISSUE" ]] || edit="$c/.loom/worktrees/issue-$BUILDER_ISSUE/README.md"
  out="$(guard_input Edit "{\"file_path\": \"$edit\"}" "$c" \
    | run_guard "$c" guard-worktree-paths.sh 2>/dev/null)"; rc=$?
  [[ $rc -eq 0 && "$(decision "$out")" == "allow" ]] || {
    echo "  $role: guard-worktree-paths.sh did not let an edit at $edit through: rc=$rc out=$out" >&2
    return 1; }
  out="$(guard_input Bash "$BASH_LS" "$c" | run_guard "$c" hook-wiring.sh PreToolUse guard-destructive.sh 2>/dev/null)"; rc=$?
  [[ $rc -eq 0 ]] || { echo "  $role: hook-wiring.sh rc=$rc out=$out" >&2; return 1; }
  local root
  root="$(cd "$c" && bash -c 'source .loom/scripts/lib/repo-root.sh && _find_repo_root')" || {
    echo "  $role: the project root did not resolve" >&2; return 1; }
  [[ "$root" == "$(cd "$c" && pwd -P)" ]] || {
    echo "  $role: the project root resolved to $root, not the consumer" >&2; return 1; }
  case "$role" in
    builder)
      (cd "$c" && "$c/.loom/scripts/check-main-clean.sh") >/dev/null 2>&1 || {
        echo "  builder: check-main-clean.sh failed" >&2; return 1; }
      # The Builder's first step (builder.md, Pre-Work Validation): a worktree
      # of this consumer, made through its linked scripts, so their own
      # location is inside the link root. A standalone call, as worktree.sh
      # names the fixture case: no claim env, so the lease stays fail-open and
      # ownership is not asked of a daemon that could not answer.
      out="$(cd "$c" && LOOM_DAEMON_SELF_BIN="$FAKE_DAEMON" LOOM_DAEMON_BIN="$FAKE_DAEMON" \
        "$c/.loom/scripts/worktree.sh" "$BUILDER_ISSUE" 2>&1)"; rc=$?
      [[ $rc -eq 0 && -f "$c/.loom/worktrees/issue-$BUILDER_ISSUE/.loom-managed" ]] || {
        echo "  builder: worktree.sh $BUILDER_ISSUE created no worktree in the consumer: rc=$rc out=$out" >&2
        return 1; }
      ;;
    judge)
      out="$(guard_input Bash '{"command": "gh pr merge 123"}' "$c" \
        | run_guard "$c" guard-loom-workflow.sh 2>/dev/null)"
      [[ "$(decision "$out")" == "deny" ]] || { echo "  judge: gh pr merge was not denied" >&2; return 1; }
      ;;
    doctor)
      (cd "$c" && "$c/.loom/scripts/verify-install.sh" verify) >/dev/null 2>&1 || {
        echo "  doctor: verify-install.sh failed" >&2; return 1; }
      (cd "$c" && "$c/.loom/scripts/resync-installed.sh" --quiet) >/dev/null 2>&1 || {
        echo "  doctor: resync-installed.sh failed" >&2; return 1; }
      ;;
  esac
  (cd "$c" && "$c/.loom/scripts/check-guards-installed.sh") >/dev/null 2>&1 || {
    echo "  $role: check-guards-installed.sh failed" >&2; return 1; }
  return 0
}


# newer_than <marker> <dir> — everything under <dir> written after <marker>.
newer_than() { find "$2" -newer "$1" 2>/dev/null | sort; }

# daemon_roots — every root the recorded daemon was handed (`--repo`,
# `--repo-root`), physically spelled, once each.
daemon_roots() {
  grep -oE -- '--repo(-root)? [^ ]+' "$DAEMON_CALLS" | cut -d' ' -f2 |
    while IFS= read -r p; do phys "$p"; done | sort -u
}

# consumer_worktrees — the worktrees the consumer's repository registers
# (`git worktree list`), physically spelled, one per line.
consumer_worktrees() {
  git -C "$C1" worktree list --porcelain | awk '$1 == "worktree" {print $2}' |
    while IFS= read -r p; do phys "$p"; done
}

echo ""
echo "=== 1. a linked consumer commits exactly the layout's symlinks ==="
make_version 1.0.0
make_version 1.0.1
chmod -R u+w "$HOST/versions/1.0.1"
printf 'new in 1.0.1\n' > "$HOST/versions/1.0.1/docs/new-in-1.0.1.md"
chmod -R a-w "$HOST/versions/1.0.1"
ln -s versions/1.0.0 "$HOST/stable"
C1="$WORK/c1"
make_consumer "$C1" stable
MODES="$(git -C "$C1" ls-files -s | awk '{print $1, $4}' | sort)"
assert_eq "exactly 8 entries in git, all symlinks (mode 120000)" "8" \
  "$(printf '%s\n' "$MODES" | grep -c '^120000 ')"
assert_eq "beside the eight links only consumer-owned files are committed" ".gitignore
.loom/config.json
.loom/install-metadata.json
README.md" \
  "$(printf '%s\n' "$MODES" | grep -v '^120000 ' | awk '{print $2}' | sort)"
assert_eq "the eight links are the layout's" "$(link_paths | sort)" \
  "$(printf '%s\n' "$MODES" | awk '$1 == "120000" {print $2}' | sort)"
# BSD wc(1) pads its count with leading spaces, so a count is trimmed before
# it is compared (`       0` is macOS's zero, #16817).
assert_eq "no payload directory is a real directory" "0" \
  "$(find "$C1" -maxdepth 4 -type d \
      \( -name scripts -o -name roles -o -name docs -o -name runtimes -o -name bin -o -name hooks -o -name loom \) \
      -not -path '*/.git/*' | wc -l | tr -d ' ')"
for field in loom_version loom_commit install_date last_resync requires_daemon installed_files; do
  assert_eq "linked marker carries no copy-mode stamp: $field" "false" \
    "$(jq "has(\"$field\")" "$C1/.loom/install-metadata.json")"
done
assert_eq "linked marker: mode" "linked" "$(jq -r .mode "$C1/.loom/install-metadata.json")"
assert_eq "linked marker: layout_version" "1" "$(jq -r .layout_version "$C1/.loom/install-metadata.json")"
assert_eq "linked marker: links" "8" "$(jq '.links | length' "$C1/.loom/install-metadata.json")"
assert_eq "the consumer resolves its payload through the channel" "0" \
  "$([[ -f "$C1/.loom/scripts/worktree.sh" && -f "$C1/.claude/commands/loom/builder.md" \
        && -f "$C1/.agents/skills/loom/loom-builder/SKILL.md" && ! -f "$C1/.loom/docs/new-in-1.0.1.md" ]] \
      && echo 0 || echo 1)"
assert_eq "no copy-mode payload file sits beside the links" "0" \
  "$([[ -e "$C1/.loom/CLAUDE.md" || -e "$C1/.loom/pricing.json" || -e "$C1/.claude/README.md" \
        || -e "$C1/.agents/skills/loom-builder" ]] && echo 1 || echo 0)"

echo ""
echo "=== 2. a Builder, Judge and Doctor session completes and writes nothing under the link root ==="
# Writable host tree: a write would succeed, so an unchanged tree means none
# was attempted.
chmod -R u+w "$HOST"
# The Builder's worktree starts from origin/<default branch>, so the consumer
# has an origin: a local bare repository, which is no forge
# (lib/worktree-forge-pr-check.sh, #7863), so nothing is asked of one. A
# remote is no change to the tree: the consumer stays as committed.
ORIGIN="$WORK/origin.git"
git init -q --bare "$ORIGIN" || fixture_fail "the consumer's origin"
git -C "$C1" remote add origin "$ORIGIN" || fixture_fail "give the consumer its origin"
git -C "$C1" push -q origin HEAD:refs/heads/main || fixture_fail "the consumer's commit, on its origin"
git -C "$ORIGIN" symbolic-ref HEAD refs/heads/main || fixture_fail "the origin's default branch"
git -C "$C1" fetch -q origin || fixture_fail "origin/main, in the consumer"
# The daemon those sessions would have. This suite builds none, and the
# host's own must not be reached: `lease ensure` and `forge check-claim` name
# an issue. So the one worktree.sh delegates to is recorded here — it logs
# its arguments and refuses each with exit 2, the answer of a daemon too old
# for the subcommand, which every call site documents as its fail-open path:
# the worktree is still created, and no lease or claim is published. Named
# through the resolver's first tier (lib/locate-daemon-bin.sh), so no PATH
# entry or repo build of the host's is picked up instead.
FAKE_DAEMON="$WORK/fake-bin/loom-daemon"
DAEMON_CALLS="$WORK/daemon-calls"
mkdir -p "${FAKE_DAEMON%/*}" || fixture_fail "the recorded daemon's directory"
cat > "$FAKE_DAEMON" <<EOF
#!/usr/bin/env bash
printf '%s\n' "\$*" >> "$DAEMON_CALLS"
exit 2
EOF
chmod +x "$FAKE_DAEMON" || fixture_fail "the recorded daemon"
BUILDER_ISSUE=4242
HOST_SNAPSHOT="$(fingerprint "$LINK_ROOT")" || fixture_fail "fingerprint the link root before the role runs"
if [[ -n "$GNU_TAR" ]]; then
  HOST_TAR="$(tar_digest "$LINK_ROOT")" || fixture_fail "digest the link root before the role runs"
fi
# The stamp is kept outside the root: inside it, it would be a write of its own.
MARKER="$WORK/marker"; sleep 1; touch "$MARKER"
for role in builder judge doctor; do
  if role_run "$role" "$C1"; then
    assert_eq "$role run: the session's Loom surface completed in the linked consumer" 0 0
  else
    assert_eq "$role run: the session's Loom surface completed in the linked consumer" 0 1
  fi
done
# What the Builder's run left: a worktree of the consumer, whose every root
# is the consumer's — none under the link root the scripts came from.
WT="$C1/.loom/worktrees/issue-$BUILDER_ISSUE"
assert_eq "builder: the consumer's repository registers its checkout and the worktree, nothing else" \
  "$(phys "$C1")"$'\n'"$(phys "$WT")" "$(consumer_worktrees)"
assert_eq "builder: the worktree is on its issue branch at the consumer's commit" \
  "feature/issue-$BUILDER_ISSUE $(git -C "$C1" rev-parse HEAD)" \
  "$(git -C "$WT" branch --show-current) $(git -C "$WT" rev-parse HEAD)"
assert_eq "builder: the worktree's repo root is under the consumer" "$(phys "$WT")" \
  "$(phys "$(git -C "$WT" rev-parse --show-toplevel)")"
assert_eq "builder: the worktree belongs to the consumer's git directory" "$(phys "$C1/.git")" \
  "$(phys "$(git -C "$WT" rev-parse --path-format=absolute --git-common-dir)")"
assert_eq "builder: the worktree gets Loom's payload through the consumer's links, not a copy" "$HOST/stable/scripts" \
  "$(readlink "$WT/.loom/scripts")"
assert_eq "builder: every root worktree.sh handed its daemon is the consumer's" "$(phys "$C1")" "$(daemon_roots)"
# With a managed worktree in the consumer, the guard confines edits to it:
# its main checkout is denied from now on (#4245). That verdict needs the
# guard to have looked in the CONSUMER's .loom/worktrees — a guard answered
# from the payload's own tree would still allow this edit.
out="$(guard_input Edit "{\"file_path\": \"$C1/README.md\"}" "$C1" \
  | run_guard "$C1" guard-worktree-paths.sh 2>/dev/null)"
assert_eq "builder: with the worktree there, the guard denies an edit to the consumer's main checkout" \
  "deny" "$(decision "$out")"
sleep 1
assert_eq "nothing under the link root was written during the runs" "" "$(newer_than "$MARKER" "$LINK_ROOT")"
AFTER_SNAPSHOT="$(fingerprint "$LINK_ROOT")" || fixture_fail "fingerprint the link root after the role runs"
assert_eq "the link root is byte-identical after the runs" "$HOST_SNAPSHOT" "$AFTER_SNAPSHOT"
if [[ -n "$GNU_TAR" ]]; then
  AFTER_TAR="$(tar_digest "$LINK_ROOT")" || fixture_fail "digest the link root after the role runs"
  assert_eq "the link root's tar digest is identical after the runs" "$HOST_TAR" "$AFTER_TAR"
else
  echo "SKIP: the link root's tar digest (no GNU tar on this host; the fingerprint above is the comparison)"
fi
# A guard that records its decisions writes them to the consumer (#16394).
out="$(cd "$C1" && guard_input Bash '{"command": "gh pr merge 123"}' "$C1" \
  | LOOM_GUARD_DECISION_LOG=1 LOOM_PROJECT_ROOT="$C1" "$C1/.loom/hooks/guard-loom-workflow.sh" 2>/dev/null)"
assert_eq "a recorded guard decision goes to the consumer's .loom/logs" "yes" \
  "$([[ -f "$C1/.loom/logs/guard-decisions.log" ]] && grep -q deny "$C1/.loom/logs/guard-decisions.log" && echo yes || echo no)"
assert_eq "the consumer's tree is exactly as committed (the logs and the Builder's worktree are runtime state)" "" \
  "$(git -C "$C1" status --porcelain)"
assert_eq "no logs directory appeared under the link root" "0" "$(find "$LINK_ROOT" -name logs | wc -l | tr -d ' ')"
assert_eq "the decision record wrote nothing under the link root" "" "$(newer_than "$MARKER" "$LINK_ROOT")"

echo ""
echo "=== 3. activating a newer version: no diff, no commit, nothing to refresh ==="
host_readonly
HEAD_BEFORE="$(git -C "$C1" rev-parse HEAD)"
TREE_BEFORE="$(git -C "$C1" rev-parse 'HEAD^{tree}')"
# The pointer moves to the newer version, as `loom-daemon linked-install
# activate` does it with one rename(2). In two steps here: no mv(1) flag that
# keeps mv(1) from descending into a symlinked directory is portable (`-T` is
# GNU, `-h` BSD), and without one `mv` files the link away inside the version.
rm -f "$HOST/stable" && ln -s versions/1.0.1 "$HOST/stable" ||
  fixture_fail "move the stable channel to 1.0.1"
assert_eq "the channel points at the newer version" "versions/1.0.1" "$(readlink "$HOST/stable")"
assert_eq "the consumer now serves the newer release through its links" "0" \
  "$([[ -f "$C1/.loom/docs/new-in-1.0.1.md" ]] && echo 0 || echo 1)"
assert_eq "no diff in the consumer after the activation" "" "$(git -C "$C1" diff --stat HEAD)"
assert_eq "no uncommitted change of any kind" "" "$(git -C "$C1" status --porcelain)"
assert_eq "no resync commit in the consumer" "$HEAD_BEFORE" "$(git -C "$C1" rev-parse HEAD)"
assert_eq "the committed tree is unchanged" "$TREE_BEFORE" "$(git -C "$C1" rev-parse 'HEAD^{tree}')"
# The activation itself moved the pointer; what follows must not write.
sleep 1; touch "$MARKER"
RESYNC_OUT="$(cd "$C1" && "$C1/.loom/scripts/resync-installed.sh" 2>&1)"; RESYNC_RC=$?
assert_eq "resync-installed.sh exits 0 on a current linked consumer" "0" "$RESYNC_RC"
assert_eq "resync-installed.sh says there is nothing to refresh" "yes" \
  "$(printf '%s' "$RESYNC_OUT" | grep -qF 'linked: nothing to refresh' && echo yes || echo no)"
assert_eq "resync-installed.sh wrote nothing under the link root" "" "$(newer_than "$MARKER" "$LINK_ROOT")"
assert_eq "resync-installed.sh left the consumer clean" "" "$(git -C "$C1" status --porcelain)"

echo ""
echo "=== 4. resync-installed.sh on a drifted or mismatched linked consumer ==="
C2="$WORK/c2"
make_consumer "$C2" stable
# `stable` points at 1.0.1 since section 3.
host_writable; printf '2\n' > "$HOST/versions/1.0.1/layout_version"; host_readonly
OUT="$(cd "$C2" && "$C2/.loom/scripts/resync-installed.sh" 2>&1)"; RC=$?
assert_eq "layout mismatch: exit 2" "2" "$RC"
assert_eq "layout mismatch: both versions are named" "yes" \
  "$(printf '%s' "$OUT" | grep -qF 'this consumer is layout_version 1; host channel stable serves layout_version 2' && echo yes || echo no)"
assert_eq "layout mismatch: names the way back" "yes" \
  "$(printf '%s' "$OUT" | grep -qF 'install.sh --link' && echo yes || echo no)"
assert_eq "layout mismatch: the marker is not re-stamped" "yes" \
  "$([[ -f "$C2/.loom/install-metadata.json" ]] && ! grep -q loom_version "$C2/.loom/install-metadata.json" && echo yes || echo no)"
host_writable; printf '1\n' > "$HOST/versions/1.0.1/layout_version"; host_readonly
assert_eq "a refused resync writes nothing in the consumer" "0" \
  "$(cd "$C2" && git status --porcelain | wc -l | tr -d ' ')"
# A link replaced by a real directory is the partially linked consumer.
rm "$C2/.loom/docs" && mkdir -p "$C2/.loom/docs" && printf 'copy\n' > "$C2/.loom/docs/copy.md"
OUT="$(cd "$C2" && "$C2/.loom/scripts/resync-installed.sh" --dry-run 2>&1)"; RC=$?
assert_eq "drifted link: exit 2 (dry run too)" "2" "$RC"
assert_eq "drifted link: the path is named" "yes" \
  "$(printf '%s' "$OUT" | grep -qF '.loom/docs is not a symlink' && echo yes || echo no)"
assert_eq "drifted link: the copied directory is neither overwritten nor removed" "copy" "$(cat "$C2/.loom/docs/copy.md")"
# Remove the channel after installing a valid consumer. Its links can no
# longer reach Loom, so run resync from the checkout, as an operator would.
C3="$WORK/c3"
ln -s stable "$HOST/canary" || fixture_fail "create the canary channel"
make_consumer "$C3" canary
rm "$HOST/canary" || fixture_fail "remove the canary channel"
OUT="$(cd "$C3" && "$REPO_ROOT/defaults/scripts/resync-installed.sh" 2>&1)"; RC=$?
assert_eq "missing channel: exit 2" "2" "$RC"
assert_eq "missing channel: says so" "yes" \
  "$(printf '%s' "$OUT" | grep -qF "host channel $HOST/canary is not on this host" && echo yes || echo no)"
# A marker that records no links proves nothing: it is a refusal, not a pass.
C5="$WORK/c5"
make_consumer "$C5" stable
# Through a copy: the `sed` above refuses the GNU-only in-place form.
marker="$C5/.loom/install-metadata.json"
sed '/^  "links": \[/,/^  \],/d' "$marker" >"$marker.tmp" ||
  fixture_fail "c5: remove the links block from the marker"
mv "$marker.tmp" "$marker" || fixture_fail "c5: put the marker back"
OUT="$(cd "$C5" && "$REPO_ROOT/defaults/scripts/resync-installed.sh" 2>&1)"; RC=$?
assert_eq "marker without links: exit 2" "2" "$RC"
assert_eq "marker without links: says so" "yes" \
  "$(printf '%s' "$OUT" | grep -qF 'records no links' && echo yes || echo no)"
# A link into the channel whose target is gone is drift too.
C6="$WORK/c6"
make_consumer "$C6" stable
rm "$C6/.loom/scripts" && ln -s "$HOST/stable/nonexistent-subdir" "$C6/.loom/scripts"
OUT="$(cd "$C6" && "$REPO_ROOT/defaults/scripts/resync-installed.sh" 2>&1)"; RC=$?
assert_eq "dangling link: exit 2" "2" "$RC"
assert_eq "dangling link: the path is named" "yes" \
  "$(printf '%s' "$OUT" | grep -qF '.loom/scripts is a dangling link' && echo yes || echo no)"
# Without jq the gate still reads the marker. Resolve executables on PATH
# because command -v sed would find the suite's function and link sed to itself.
mkdir -p "$WORK/nojq-bin" || fixture_fail "create the no-jq PATH"
for b in git sed grep tr find sort head tail readlink cat sha256sum awk stat mv ln rm chmod cp mkdir bash env uname date dirname basename wc; do
  binary="$(type -P "$b")" || continue
  ln -s "$binary" "$WORK/nojq-bin/$b" || fixture_fail "link $b into the no-jq PATH"
done
[[ -x "$WORK/nojq-bin/sed" ]] || fixture_fail "the no-jq PATH needs an executable sed"
OUT="$(cd "$C1" && PATH="$WORK/nojq-bin" "$C1/.loom/scripts/resync-installed.sh" 2>&1)"; RC=$?
assert_eq "no jq on PATH: the linked gate accepts an intact consumer" "0" "$RC"
OUT="$(cd "$C2" && PATH="$WORK/nojq-bin" "$C2/.loom/scripts/resync-installed.sh" 2>&1)"; RC=$?
assert_eq "no jq on PATH: the linked gate still answers (drifted link)" "2" "$RC"
assert_eq "no jq on PATH: the linked gate names the drifted link" "yes" \
  "$(printf '%s' "$OUT" | grep -qF '.loom/docs is not a symlink' && echo yes || echo no)"
assert_eq "the restricted PATH has neither jq nor python3" "" \
  "$(PATH="$WORK/nojq-bin" command -v jq python3)"
# A link to the wrong directory of the same channel (#17126) is a symlink into
# the channel and its target exists, so the checks above let it through. Only
# the target the marker recorded for the link tells it apart: healthy first,
# then the same consumer with one link redirected, each under both PATHs.
C12="$WORK/c12"
make_consumer "$C12" stable
resync_c12() { (cd "$C12" && PATH="$1" "$C12/.loom/scripts/resync-installed.sh" --dry-run 2>&1); }
OUT="$(resync_c12 "$PATH")"; RC=$?
assert_eq "healthy linked consumer (dry run): exit 0" "0" "$RC"
assert_eq "healthy linked consumer (dry run): nothing to refresh" "yes" \
  "$(printf '%s' "$OUT" | grep -qF 'linked: nothing to refresh' && echo yes || echo no)"
OUT="$(resync_c12 "$WORK/nojq-bin")"; RC=$?
assert_eq "healthy linked consumer, no jq or Python on PATH: exit 0" "0" "$RC"
assert_eq "healthy linked consumer, no jq or Python on PATH: nothing to refresh" "yes" \
  "$(printf '%s' "$OUT" | grep -qF 'linked: nothing to refresh' && echo yes || echo no)"
rm "$C12/.loom/docs" && ln -s "$HOST/stable/roles" "$C12/.loom/docs"
DIRTY="$(git -C "$C12" status --porcelain)"
OUT="$(resync_c12 "$PATH")"; RC=$?
assert_eq "misdirected link: exit 2 (dry run)" "2" "$RC"
assert_eq "misdirected link: the link, its target and its recorded target are named" "yes" \
  "$(printf '%s' "$OUT" | grep -qF ".loom/docs points at $HOST/stable/roles, not its recorded target $HOST/stable/docs" && echo yes || echo no)"
OUT="$(resync_c12 "$WORK/nojq-bin")"; RC=$?
assert_eq "misdirected link, no jq or Python on PATH: exit 2" "2" "$RC"
assert_eq "misdirected link, no jq or Python on PATH: the link, its target and its recorded target are named" "yes" \
  "$(printf '%s' "$OUT" | grep -qF ".loom/docs points at $HOST/stable/roles, not its recorded target $HOST/stable/docs" && echo yes || echo no)"
assert_eq "misdirected link: the recorded target is still in the marker" "$HOST/stable/docs" \
  "$(jq -r '.installed_links[] | select(.path == ".loom/docs") | .target' "$C12/.loom/install-metadata.json")"
assert_eq "misdirected link: both directories are still in the channel" "yes" \
  "$([[ -d "$HOST/stable/docs" && -d "$HOST/stable/roles" ]] && echo yes || echo no)"
assert_eq "misdirected link: the link itself is left as it is" "$HOST/stable/roles" "$(readlink "$C12/.loom/docs")"
assert_eq "misdirected link: a refused resync writes nothing in the consumer" "$DIRTY" "$(git -C "$C12" status --porcelain)"
# A healthy verdict needs every link's recorded target read AND compared
# (#17126): an unavailable reader and a path with no recorded target are
# refusals, never a pass. Each case redirects one link, so a gate that skipped
# the comparison would answer 0.
C13="$WORK/c13"
make_consumer "$C13" stable
rm "$C13/.loom/docs" && ln -s "$HOST/stable/roles" "$C13/.loom/docs"
mkdir -p "$WORK/nolib/lib"
cp "$REPO_ROOT/defaults/scripts/resync-installed.sh" "$WORK/nolib/"
for f in "$REPO_ROOT"/defaults/scripts/lib/*.sh; do
  [[ "$(basename "$f")" = install-metadata-json.sh ]] || cp "$f" "$WORK/nolib/lib/"
done
OUT="$(cd "$C13" && "$WORK/nolib/resync-installed.sh" --dry-run 2>&1)"; RC=$?
assert_eq "shared reader library missing: refused, exit 1" "1" "$RC"
assert_eq "shared reader library missing: says the marker cannot be checked" "yes" \
  "$(printf '%s' "$OUT" | grep -qF 'metadata reader' && echo yes || echo no)"
OUT="$(cd "$C13" && PATH="$WORK/nojq-bin" "$WORK/nolib/resync-installed.sh" --dry-run 2>&1)"; RC=$?
assert_eq "shared reader library missing, no jq or Python: refused, exit 1" "1" "$RC"
# A healthy consumer whose marker lost one link's row from installed_links.
C14="$WORK/c14"
make_consumer "$C14" stable
jq 'del(.installed_links[] | select(.path == ".loom/docs"))' "$C14/.loom/install-metadata.json" \
  > "$C14/.loom/m.tmp" && mv "$C14/.loom/m.tmp" "$C14/.loom/install-metadata.json"
OUT="$(cd "$C14" && "$REPO_ROOT/defaults/scripts/resync-installed.sh" --dry-run 2>&1)"; RC=$?
assert_eq "healthy link with no recorded target: exit 2" "2" "$RC"
assert_eq "healthy link with no recorded target: the path is named" "yes" \
  "$(printf '%s' "$OUT" | grep -qF '.loom/docs has no recorded target' && echo yes || echo no)"
# The same marker with the link redirected (the Judge's partial-read case).
rm "$C14/.loom/docs" && ln -s "$HOST/stable/roles" "$C14/.loom/docs"
OUT="$(cd "$C14" && "$REPO_ROOT/defaults/scripts/resync-installed.sh" --dry-run 2>&1)"; RC=$?
assert_eq "redirected link with no recorded target: exit 2" "2" "$RC"
# An empty read: no installed_links at all.
C15="$WORK/c15"
make_consumer "$C15" stable
jq 'del(.installed_links)' "$C15/.loom/install-metadata.json" > "$C15/.loom/m.tmp" \
  && mv "$C15/.loom/m.tmp" "$C15/.loom/install-metadata.json"
OUT="$(cd "$C15" && "$REPO_ROOT/defaults/scripts/resync-installed.sh" --dry-run 2>&1)"; RC=$?
assert_eq "no recorded targets at all: exit 2" "2" "$RC"

echo ""
echo "=== 5. the verdict depends on neither the marker's shape nor the parser (#17125) ==="
# The gate used to read the marker line by line. A marker written on one line
# did not match, so the consumer passed for a copy-mode one and the dry run
# planned a copy-mode refresh beside the links; and a link root holding a
# double quote, which JSON escapes, lost its fields. The shared reader
# (lib/install-metadata-json.sh) parses it instead, by whichever of its three
# parsers the host has: jq (the suite's PATH), python3 where jq is absent, and
# the awk fallback where neither is.
mkdir -p "$WORK/python3-bin"
cp -P "$WORK"/nojq-bin/* "$WORK/python3-bin/" || fixture_fail "the PATH for the python3 parser"
command -v python3 >/dev/null 2>&1 || fixture_fail "python3: the suite needs it for the reader's python3 parser"
ln -s "$(command -v python3)" "$WORK/python3-bin/python3" || fixture_fail "the PATH for the python3 parser: python3"
BACKENDS=("jq=" "python3=$WORK/python3-bin" "awk=$WORK/nojq-bin")
assert_eq "the awk parser's PATH carries neither jq nor python3" "" \
  "$(PATH="$WORK/nojq-bin" bash -c 'command -v jq; command -v python3')"
assert_eq "the python3 parser's PATH carries python3 and no jq" "$WORK/python3-bin/python3" \
  "$(PATH="$WORK/python3-bin" bash -c 'command -v jq; command -v python3')"

# resync_on <backend> <consumer> [args...] — OUT and RC from the consumer's
# resync-installed.sh with only that parser's tools on PATH.
resync_on() {
  local path="${1#*=}"
  shift
  OUT="$(cd "$1" && PATH="${path:-$PATH}" "$1/.loom/scripts/resync-installed.sh" "${@:2}" 2>&1)"; RC=$?
}

# read_on <backend> <consumer> <mode> <key> — the shared reader's answer for
# the consumer's marker, one string per line.
read_on() {
  local path="${1#*=}"
  PATH="${path:-$PATH}" bash -c 'source "$1/.loom/scripts/lib/install-metadata-json.sh"; _parse_metadata_json "$2" "$1/.loom/install-metadata.json" "$3"' \
    _ "$2" "$3" "$4" | tr '\0' '\n'
}

# compact_marker <consumer> — the same metadata on one line, as `jq -c .`
# writes it.
compact_marker() {
  jq -c . "$1/.loom/install-metadata.json" > "$1/.loom/install-metadata.json.tmp" &&
    mv "$1/.loom/install-metadata.json.tmp" "$1/.loom/install-metadata.json" ||
    fixture_fail "compact_marker $1: the one-line marker"
}

# assert_linked_quiet <label> <consumer> — on every parser, the dry run ends
# at the linked gate: exit 0, nothing to refresh, no copy-mode update planned.
# --source is named, as the issue's reproduction names it: with a source to
# sync from, a run that took the consumer for a copy-mode one gets as far as
# planning its updates, which is what makes "no update is planned" a result
# rather than a run that stopped earlier for want of a source.
assert_linked_quiet() {
  local label="$1" backend name
  for backend in "${BACKENDS[@]}"; do
    name="${backend%%=*}"
    resync_on "$backend" "$2" --dry-run --source "$REPO_ROOT"
    assert_eq "$label, $name: the dry run exits 0" "0" "$RC"
    assert_eq "$label, $name: nothing to refresh" "yes" \
      "$(printf '%s' "$OUT" | grep -qF 'linked: nothing to refresh' && echo yes || echo no)"
    assert_eq "$label, $name: no copy-mode update is planned" "no" \
      "$(printf '%s' "$OUT" | grep -qE 'would be (updated|created|removed)' && echo yes || echo no)"
  done
}

# (a) the control: the marker as the installer writes it, pretty-printed.
assert_linked_quiet "pretty-printed marker" "$C1"
# (b) the same metadata on one line.
C8="$WORK/c8"
make_consumer "$C8" stable
compact_marker "$C8"
assert_linked_quiet "one-line marker" "$C8"
# (c) a link root whose directory name holds a double quote: JSON escapes it
# in the marker, and the eight links resolve into it.
QROOT="$WORK/opt-\"2amlogic"
mkdir -p "$QROOT" || fixture_fail "the quoted link root"
cp -RP "$HOST" "$QROOT/loom" || fixture_fail "the host tree under the quoted link root"
C9="$WORK/c9"
make_consumer "$C9" stable "$QROOT/loom"
resolved=0
for pair in "${LINKS[@]}"; do
  [[ "$(readlink "$C9/${pair%%:*}")" == "$QROOT/loom/stable/${pair#*:}" && -d "$C9/${pair%%:*}" ]] && resolved=$((resolved + 1))
done
assert_eq "quoted link root: all eight links resolve to the intended directories" "8" "$resolved"
assert_eq "quoted link root: the marker records the root, escaped" "1 $QROOT" \
  "$(grep -c '"link_root": ".*\\"' "$C9/.loom/install-metadata.json") $(jq -r .link_root "$C9/.loom/install-metadata.json")"
assert_linked_quiet "quoted link root" "$C9"
compact_marker "$C9"
assert_linked_quiet "one-line marker with the quoted link root" "$C9"
# The reader's answers on that marker, one line and escaped, agree across its
# parsers.
for backend in "${BACKENDS[@]}"; do
  name="${backend%%=*}"
  assert_eq "reader, $name: the mode" "linked" "$(read_on "$backend" "$C9" field mode)"
  assert_eq "reader, $name: the escaped link root is decoded" "$QROOT" "$(read_on "$backend" "$C9" field link_root)"
  assert_eq "reader, $name: the layout version stays a number" "1" "$(read_on "$backend" "$C9" number layout_version)"
  assert_eq "reader, $name: the eight link paths" "$(link_paths)" "$(read_on "$backend" "$C9" strings links)"
done
# What differs still does, read from the one-line marker on every parser: a
# layout the channel no longer serves, then a link into the channel whose
# target is gone.
host_writable; printf '2\n' > "$HOST/versions/1.0.1/layout_version"; host_readonly
for backend in "${BACKENDS[@]}"; do
  name="${backend%%=*}"
  resync_on "$backend" "$C8" --dry-run
  assert_eq "one-line marker, $name: layout mismatch exits 2" "2" "$RC"
  assert_eq "one-line marker, $name: both versions are named" "yes" \
    "$(printf '%s' "$OUT" | grep -qF 'this consumer is layout_version 1; host channel stable serves layout_version 2' && echo yes || echo no)"
done
host_writable; printf '1\n' > "$HOST/versions/1.0.1/layout_version"; host_readonly
rm "$C8/.loom/roles" && ln -s "$HOST/stable/nonexistent-subdir" "$C8/.loom/roles" || fixture_fail "c8: the dangling link"
for backend in "${BACKENDS[@]}"; do
  name="${backend%%=*}"
  resync_on "$backend" "$C8" --dry-run
  assert_eq "one-line marker, $name: dangling link exits 2" "2" "$RC"
  assert_eq "one-line marker, $name: the dangling path is named" "yes" \
    "$(printf '%s' "$OUT" | grep -qF '.loom/roles is a dangling link' && echo yes || echo no)"
done
# A reader that is not there is not read past. A marker that may be linked is
# a refusal (exit 1): without the reader nothing could prove this consumer is
# linked, and it is never resynced unchecked (#16399). Nothing is written, and
# the reader is named.
NR="$WORK/noreader"
mkdir -p "$NR" || fixture_fail "the scripts tree without the reader"
cp -RL "$HOST/stable/scripts" "$NR/scripts" || fixture_fail "the scripts tree without the reader"
chmod -R u+w "$NR/scripts" || fixture_fail "the scripts tree without the reader"
rm -f "$NR/scripts/lib/install-metadata-json.sh" || fixture_fail "the scripts tree without the reader"
C10="$WORK/c10"
make_consumer "$C10" stable
rm "$C10/.loom/scripts" && ln -s "$NR/scripts" "$C10/.loom/scripts" || fixture_fail "c10: the link to the scripts tree without the reader"
BEFORE="$(git -C "$C10" status --porcelain)"
resync_on "jq=" "$C10" --dry-run --source "$REPO_ROOT"
assert_eq "missing reader: exit 1" "1" "$RC"
assert_eq "missing reader: the reader is named" "yes" \
  "$(printf '%s' "$OUT" | grep -qF 'lib/install-metadata-json.sh is missing beside this script' && echo yes || echo no)"
assert_eq "missing reader: no copy-mode update is planned" "no" \
  "$(printf '%s' "$OUT" | grep -qE 'would be (updated|created|removed)' && echo yes || echo no)"
assert_eq "missing reader: the consumer is as it was" "$BEFORE" "$(git -C "$C10" status --porcelain)"
# A marker that is not a linked one does not wait on the reader. A copy-mode
# consumer with the same gap (a partial install) is resynced as usual, which
# is what restores the reader (#4669): the same consumer, its marker swapped
# for a copy-mode one, is not held at the gate and plans a copy-mode run.
printf '{\n  "loom_version": "0.0.0",\n  "loom_commit": "old",\n  "install_date": "2020-01-01",\n  "installed_files": []\n}\n' \
  > "$C10/.loom/install-metadata.json" || fixture_fail "c10: the copy-mode marker"
resync_on "jq=" "$C10" --dry-run --source "$REPO_ROOT"
assert_eq "missing reader, copy-mode marker: the run is not held at the gate" "no" \
  "$(printf '%s' "$OUT" | grep -qF 'lib/install-metadata-json.sh is missing beside this script' && echo yes || echo no)"
assert_eq "missing reader, copy-mode marker: the dry run plans a copy-mode run" "yes" \
  "$(printf '%s' "$OUT" | grep -qE 'would be (updated|created|removed)' && echo yes || echo no)"

echo ""
echo "=== 6. verify-install.sh on an intact and a drifted linked consumer ==="
C4="$WORK/c4"
make_consumer "$C4" stable
(cd "$C4" && "$C4/.loom/scripts/verify-install.sh" generate --quiet) >/dev/null 2>&1; RC=$?
assert_eq "generate: exit 0 with no installed_files at all" "0" "$RC"
assert_eq "generate: the manifest records the eight links" "8" \
  "$(jq '.links | length' "$C4/.loom/manifest.json" 2>/dev/null)"
(cd "$C4" && "$C4/.loom/scripts/verify-install.sh" verify) >/dev/null 2>&1; RC=$?
assert_eq "verify: exit 0 on an intact linked consumer" "0" "$RC"
rm "$C4/.loom/hooks" && mkdir -p "$C4/.loom/hooks"
(cd "$C4" && "$C4/.loom/scripts/verify-install.sh" verify) >/dev/null 2>&1; RC=$?
assert_ne "verify: a link that is a real directory fails" "0" "$RC"
rm -rf "$C4/.loom/hooks" && ln -s "$HOST/stable/hooks" "$C4/.loom/hooks"
rm "$C4/.loom/bin" && ln -s "$HOST/versions/9.9.9/bin" "$C4/.loom/bin"
(cd "$C4" && "$C4/.loom/scripts/verify-install.sh" verify) >/dev/null 2>&1; RC=$?
assert_ne "verify: a dangling link fails" "0" "$RC"

echo ""
echo "=== 7. uninstall removes only the symlinks; the host tree is untouched ==="
host_readonly
HOST_SNAPSHOT="$(fingerprint "$LINK_ROOT")" || fixture_fail "fingerprint the link root before uninstall"
# A consumer of its own: c5 is section 4's, drifted on purpose.
C7="$WORK/c7"
make_consumer "$C7" stable
present=yes
for pair in "${LINKS[@]}"; do
  [[ -L "$C7/${pair%%:*}" && "$(readlink "$C7/${pair%%:*}")" == "$HOST/stable/${pair#*:}" ]] || present=no
done
assert_eq "uninstall: all eight links are in place beforehand" "yes" "$present"
OUT="$("$UNINSTALL_SH" --yes --local "$C7" 2>&1)"; RC=$?
assert_eq "uninstall: exit 0" "0" "$RC"
gone=yes
for pair in "${LINKS[@]}"; do
  [[ -L "$C7/${pair%%:*}" || -e "$C7/${pair%%:*}" ]] && gone=no
done
assert_eq "uninstall: all eight managed symlinks are unlinked" "yes" "$gone"
AFTER_SNAPSHOT="$(fingerprint "$LINK_ROOT")" || fixture_fail "fingerprint the link root after uninstall"
assert_eq "uninstall: the host tree is byte-identical" "$HOST_SNAPSHOT" "$AFTER_SNAPSHOT"
assert_eq "uninstall: the marker is removed" "no" "$([[ -f "$C7/.loom/install-metadata.json" ]] && echo yes || echo no)"
assert_eq "uninstall: the consumer's own file is kept" "yes" "$([[ -f "$C7/README.md" ]] && echo yes || echo no)"
assert_eq "uninstall: the consumer stays on the commit it had, minus the staged removals" "0" \
  "$(git -C "$C7" status --porcelain | grep -vc '^D  ' || true)"

echo ""
echo "=== 8. install.sh --host and --link hand over to loom-daemon ==="
FAKE_TARGET="$WORK/fake-target"
mkdir -p "$FAKE_TARGET/release"
cat > "$FAKE_TARGET/release/loom-daemon" <<'EOF'
#!/usr/bin/env bash
printf 'fake-loom-daemon'; printf ' [%s]' "$@"; printf '\n'
EOF
chmod +x "$FAKE_TARGET/release/loom-daemon"
fake() {(cd "$WORK" && LOOM_CARGO_TARGET_DIR="$FAKE_TARGET" "$INSTALL_SH" "$@" 2>/dev/null | grep '^fake-loom-daemon');}
assert_eq "--host --list --root DIR -> linked-install list" \
  "fake-loom-daemon [linked-install] [list] [--root] [/opt/x]" "$(fake --host --list --root /opt/x)"
assert_eq "--host --root DIR --channel NAME --dry-run -> linked-install install" \
  "fake-loom-daemon [linked-install] [install] [--root] [/opt/x] [--channel] [stable] [--dry-run]" \
  "$(fake --host --root /opt/x --channel stable --dry-run)"
assert_eq "--host --activate VERSION --channel NAME -> linked-install activate" \
  "fake-loom-daemon [linked-install] [activate] [--version] [1.2.3] [--channel] [canary] [--root] [/opt/x]" \
  "$(fake --host --activate 1.2.3 --channel canary --root /opt/x)"
assert_eq "--host --prune -> linked-install prune" \
  "fake-loom-daemon [linked-install] [prune] [--dry-run]" "$(fake --host --prune --dry-run)"
assert_eq "--link --root DIR --dry-run REPO -> init --link=stable --link-root DIR" \
  "fake-loom-daemon [init] [--link=stable] [--link-root] [/lr] [--dry-run] [consumer]" \
  "$(fake --link --root /lr --dry-run consumer)"
assert_eq "--link=CHANNEL --force REPO -> init --link=CHANNEL --force" \
  "fake-loom-daemon [init] [--link=canary] [--link-root] [/opt/2amlogic] [--force] [consumer]" \
  "$(fake --link=canary --link-root=/opt/2amlogic --force consumer)"
assert_eq "--link without a repository is a usage error" "" "$(fake --link)"
assert_eq "--help documents both halves" "2" \
  "$("$INSTALL_SH" --help 2>/dev/null | grep -c -- '--host \[\|--link\[=CHANNEL\]')"

summary
