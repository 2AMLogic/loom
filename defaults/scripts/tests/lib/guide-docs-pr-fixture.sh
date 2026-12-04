#!/usr/bin/env bash
# guide-docs-pr-fixture.sh — fixture for suites that drive the REAL
# `loom-daemon guide create-docs-pr` (issue #15851).
#
# Step 5 of Guide's document-maintenance phase is that one verb, so the
# behaviour the hermetic suites used to pin by extracting `create_docs_pr()`
# from guide.md — the commit message, the PR body with its WORK_PLAN receipt
# line and footer, the post-stage hook, the lock release on every exit — is
# now pinned by driving the binary. Source this file (do not exec) after
# lib/require-daemon-bin.sh. It defines:
#
#   loom_test_guide_docs_pr_daemon <scripts-dir>
#       Pins this checkout's built loom-daemon, puts its directory first on
#       $PATH and verifies it knows `guide create-docs-pr`. Never returns on
#       failure: a binary predating the verb must fail the suite, not skip it.
#
#   guide_docs_pr_fixture <dir>
#       Builds a throwaway workspace and docs worktree under <dir>:
#         root/    the workspace root the tick runs in, carrying stub
#                  .loom/scripts/{docs-guide-lock,guide-docs-telemetry}.sh
#         origin/  a bare clone source
#         wt/      the docs worktree: one commit on main, checked out on a
#                  docs/guide-update-* branch, with the .loom-managed sentinel
#         bin/     the stub gh
#         calls.log   ONE log every stub appends to, so a suite can assert the
#                     ORDER of side effects, not only that each happened
#         bodies/  one file per body handed to `gh pr create`
#       Sets GDP_ROOT, GDP_WT, GDP_BIN, GDP_CALLS, GDP_BODIES, GDP_SANDBOX and
#       GDP_BRANCH for the helpers below.
#
#   guide_docs_pr_gh [open-json] [merged-json] [closing-json] [create-exit] [list-exit]
#       (Re)writes the stub gh. It answers the paged open-pulls listing
#       (`api repos/{owner}/{repo}/pulls?state=open...`, page 1 from the
#       open-json argument -- `[{"number":N,"headRefName":"..."}]` -- later
#       pages empty), `pr list --state merged` and `pr view --json closingIssuesReferences` from the
#       three JSON arguments, prints a fixed PR URL from `pr create` (after
#       saving the body), and logs every call with `--body` values elided. It
#       stamps the open-list and create calls with what the clone and its
#       remote looked like at that moment (`heads=N commits=N`), which is how
#       a suite observes "after the commit, before the push".
#
#   guide_docs_pr_hook <body>
#       Installs an executable .loom/docs-post-stage.sh with <body> as its code.
#
#   guide_docs_pr_run [docs-worktree]
#       Runs the verb from the workspace root, as the role runner starts a
#       tick. Captures stdout+stderr in GDP_OUT and the exit status in GDP_RC.
#
# Hermetic: no forge, no network, no credential. `gh` is the stub through
# LOOM_GH_BIN, the token pool is an empty fixture directory through
# LOOM_SHARED_TOKENS_DIR (so a fleet host's real ranking never defers a
# test tick), and LOOM_REPO is unset so no reader routing is derived.

# shellcheck source=write-scope-fixture.sh
source "$(dirname "${BASH_SOURCE[0]}")/write-scope-fixture.sh"

# shellcheck disable=SC2155
loom_test_guide_docs_pr_daemon() {
    loom_test_require_daemon_bin --path "$1" "guide create-docs-pr"
}

# shellcheck disable=SC2155
guide_docs_pr_fixture() {
    GDP_SANDBOX="$1"
    GDP_ROOT="$GDP_SANDBOX/root"
    GDP_WT="$GDP_SANDBOX/wt"
    GDP_BIN="$GDP_SANDBOX/bin"
    GDP_CALLS="$GDP_SANDBOX/calls.log"
    GDP_BODIES="$GDP_SANDBOX/bodies"
    GDP_BRANCH="docs/guide-update-20261128-000000"
    mkdir -p "$GDP_ROOT/.loom/scripts" "$GDP_BIN" "$GDP_BODIES" "$GDP_SANDBOX/pool"
    : > "$GDP_CALLS"

    cat > "$GDP_ROOT/.loom/scripts/docs-guide-lock.sh" <<STUB
#!/usr/bin/env bash
echo "lock:\$1" >> '$GDP_CALLS'
[ "\$1" = age ] && echo 42
exit 0
STUB
    cat > "$GDP_ROOT/.loom/scripts/guide-docs-telemetry.sh" <<STUB
#!/usr/bin/env bash
echo "telemetry:\$*" >> '$GDP_CALLS'
STUB
    chmod +x "$GDP_ROOT/.loom/scripts/"*.sh

    git init -q --bare "$GDP_SANDBOX/origin.git"
    git clone -q "$GDP_SANDBOX/origin.git" "$GDP_WT" 2>/dev/null
    git -C "$GDP_WT" config user.email t@t
    git -C "$GDP_WT" config user.name t
    git -C "$GDP_WT" config commit.gpgsign false
    printf '# Work Log\n\n### 2026-10-01\n\n- **PR #9**: recent\n' > "$GDP_WT/WORK_LOG.md"
    echo plan > "$GDP_WT/WORK_PLAN.md"
    echo readme > "$GDP_WT/README.md"
    git -C "$GDP_WT" add -A
    git -C "$GDP_WT" commit -qm base
    git -C "$GDP_WT" push -q origin HEAD:main 2>/dev/null
    git -C "$GDP_WT" checkout -q -b "$GDP_BRANCH"
    mkdir -p "$GDP_WT/.loom"
    printf '# Loom-managed worktree marker\n' > "$GDP_WT/.loom-managed"
    guide_docs_pr_gh "[]" "[]"
    # Exercise the normal permission check while keeping git transport local.
    (WRITE_SCOPE_INNER_GH="$GDP_BIN/gh" write_scope_register "$GDP_WT" example/repo)
    git -C "$GDP_WT" config "url.$GDP_SANDBOX/origin.git.insteadOf" https://github.com/example/repo.git
}

# shellcheck disable=SC2155
guide_docs_pr_gh() {
    local open="${1:-[]}" merged="${2:-[]}"
    local closing="${3:-{\"closingIssuesReferences\":[]}}"
    local create_exit="${4:-0}" list_exit="${5:-0}"
    local template
    template="$(cat <<'STUB'
#!/usr/bin/env bash
log_call() {
  local suffix="$1" line="gh:" prev="" a flat
  shift
  for a in "$@"; do
    if [ "$prev" = "--body" ]; then
      flat="${a//$'\n'/ }"
      line="$line<body:${flat:0:220}>"
    else
      line="$line$a"
    fi
    line="$line "
    prev="$a"
  done
  printf '%s %s\n' "${line% }" "$suffix" >> @CALLS@
}
state() {
  printf 'heads=%s commits=%s' \
    "$(git -C @WT@ ls-remote --heads origin 2>/dev/null | wc -l | tr -d ' ')" \
    "$(git -C @WT@ rev-list --count HEAD)"
}
suffix=""
case "$1 $2" in
  "pr list") case "$*" in *"--state merged"*) ;; *) suffix="$(state)" ;; esac ;;
  "pr create") suffix="$(state)" ;;
  "api repos/{owner}/{repo}/pulls?state=open"*) suffix="$(state)" ;;
esac
log_call "$suffix" "$@"
case "$1 $2" in
  "api repos/{owner}/{repo}/pulls?state=open"*)
    [ @LIST_EXIT@ -eq 0 ] || { echo "stub gh: list failed" >&2; exit @LIST_EXIT@; }
    case "${2##*page=}" in
      1) printf '%s\n' '@OPEN@' | jq -c '[.[] | {number, head: {ref: .headRefName}}]' ;;
      *) printf '[]\n' ;;
    esac
    ;;
  "pr list")
    [ @LIST_EXIT@ -eq 0 ] || { echo "stub gh: list failed" >&2; exit @LIST_EXIT@; }
    case "$*" in
      *"--state merged"*) printf '%s\n' '@MERGED@' ;;
      *) printf '%s\n' '@OPEN@' ;;
    esac
    ;;
  "pr create")
    [ @CREATE_EXIT@ -eq 0 ] || { echo "stub gh: create failed" >&2; exit @CREATE_EXIT@; }
    prev=""
    for a in "$@"; do
      if [ "$prev" = "--body" ]; then
        printf '%s' "$a" > "@BODIES@/$(ls @BODIES@ | wc -l | tr -d ' ')"
      fi
      prev="$a"
    done
    echo '@URL@'
    ;;
  "pr view")
    printf '%s\n' '@CLOSING@'
    ;;
  "pr comment" | "pr close") ;;
  *) echo "stub gh: unhandled: $*" >&2; exit 3 ;;
esac
exit 0
STUB
)"
    template="${template//@CALLS@/$GDP_CALLS}"
    template="${template//@WT@/$GDP_WT}"
    template="${template//@BODIES@/$GDP_BODIES}"
    template="${template//@LIST_EXIT@/$list_exit}"
    template="${template//@CREATE_EXIT@/$create_exit}"
    template="${template//@OPEN@/$open}"
    template="${template//@MERGED@/$merged}"
    template="${template//@CLOSING@/$closing}"
    template="${template//@URL@/https://github.com/example/repo/pull/123}"
    printf '%s\n' "$template" > "$GDP_BIN/gh"
    chmod +x "$GDP_BIN/gh"
}

guide_docs_pr_hook() {
    mkdir -p "$GDP_WT/.loom"
    {
        echo '#!/usr/bin/env bash'
        printf '%s\n' "$1"
    } > "$GDP_WT/.loom/docs-post-stage.sh"
    chmod +x "$GDP_WT/.loom/docs-post-stage.sh"
}

guide_docs_pr_run() {
    # GDP_OUT and GDP_RC are read by the suite that sources this file.
    # shellcheck disable=SC2034
    GDP_RC=0
    # shellcheck disable=SC2034
    GDP_OUT="$(
        cd "$GDP_ROOT" &&
            env -u LOOM_REPO -u GH_REPO LOOM_GH_BIN="$GDP_WT/.git/loom-write-scope/gh" \
                LOOM_INSTALLATION_SNAPSHOT=0 LOOM_WRITE_SCOPE_CACHE_DIR="$GDP_WT/.git/loom-write-scope/cache" \
                LOOM_SHARED_TOKENS_DIR="$GDP_SANDBOX/pool" \
                "$LOOM_DAEMON_SELF_BIN" guide create-docs-pr --docs-worktree "${1:-$GDP_WT}" 2>&1
    )" || GDP_RC=$?
}

# The last body `gh pr create` received.
guide_docs_pr_body() {
    local files=("$GDP_BODIES"/*)
    cat -- "${files[${#files[@]} - 1]}"
}
