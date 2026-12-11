#!/usr/bin/env bash
# check-dangling-links.sh — fail if a tracked markdown file contains a
# relative internal link (or image reference) to a path that does not exist
# in the repo.
#
# Why (#5488, Epic #5038 Phase 2): six dangling links shipped in Loom's own
# docs before anything caught them (#4988), discovered only by a periodic
# filer well after the introducing PR merged. This generalizes that failure
# class into a pre-merge CI gate — per #5038's reasoning, failing the PR that
# introduces the drift is strictly better than filing a follow-up issue after
# the fact, and the check is deterministic (zero marginal LLM/agent cost).
#
# scripts/check-docs-defaults-parity.sh already guards a narrow slice of this
# (same-directory sibling links and `../`-escaping links, but ONLY within
# defaults/docs/*.md). This script generalizes the "does the link target
# exist" half of that check to every tracked markdown file OUTSIDE
# `defaults/` (README.md, docs/**, .loom/docs/**, .loom/roles/**, etc.), PLUS
# a destination-aware mode for two `defaults/**` subtrees (see below) — it
# does not replace check-docs-defaults-parity.sh's shipped-tree-specific
# parity and vendored-root checks.
#
# `defaults/**` is mostly still excluded (see SKIP_PREFIXES below): every
# file under `defaults/` is an install-time template that `install.sh` /
# `resync-installed.sh` copies into a CONSUMER repo's tree, and most
# subtrees rename their install destination (e.g. `defaults/roles/*.md` ->
# `.loom/roles/*.md`, `defaults/docs/*.md` -> `.loom/docs/*.md`) in a way
# this script does not attempt to model — resolving THOSE literally at their
# source-repo path would produce guaranteed false positives. `defaults/docs/*.md`
# is the one such subtree whose own link semantics ARE already checked, by
# check-docs-defaults-parity.sh, which is deliberately relative-root-aware.
#
# Two subtrees map to their installed destination via a plain "defaults/"
# prefix strip with NO rename (`defaults/.loom/X` -> `.loom/X`,
# `defaults/.claude/X` -> `.claude/X`, `defaults/.github/X` -> `.github/X`)
# — for these, DIRECT_MAP_PREFIXES below opts them INTO an installed-
# destination-aware check instead of skipping them (issue #6321: this is the
# class of bug that shipped a dangling link in
# `defaults/.claude/commands/loom/builder.md`, installed 3 directories
# deeper than the template's own location, with no CI check to catch it).
# `defaults/.loom/CLAUDE.md` and `defaults/.loom/AGENTS.md` are checked the
# same way, against the `.loom/` they are installed into, with NO rewrite of
# their link targets: since #16398 the templates are authored with targets
# relative to `.loom/` (`docs/x.md`, `../.github/x.md`) and installed byte
# for byte, so a repo-root-relative target in either is a bug this flags
# (it used to be papered over by mirroring the install-time rewrite that
# #5975 added and #16398 removed).
#
# What it checks:
#   For every git-tracked *.md file outside `defaults/` (plus the two
#   destination-aware `defaults/` subtrees above), every markdown-style
#   link/image target `[text](target)` / `![alt](target)` whose target is NOT
#   an absolute URL (http(s)://, mailto:), NOT a bare "#anchor" fragment, and
#   NOT an unresolvable templated placeholder (contains a literal "<" — e.g.
#   "<workspace>" in prose-as-example text) is resolved relative to the
#   linking file's own directory (its INSTALLED directory, for the
#   destination-aware subtrees — after stripping any "#anchor" suffix and a
#   leading "./"). If the resolved path does not exist on disk (file OR
#   directory), that's a dangling link. Text inside fenced code blocks
#   (``` ... ```) is skipped, since those commonly show illustrative link
#   syntax or example paths that are not meant to resolve.
#
#   A target may spell a filename space as "%20" (GitHub and browsers decode
#   it), so that one escape is decoded to a space before the on-disk
#   comparison (#16950). No other percent-escape is decoded.
#
#   Path resolution normalizes "." / ".." segments algebraically rather than
#   relying on the OS to walk a literal path — a destination-aware target
#   like `../../../.loom/docs/foo.md` resolved from an installed directory
#   such as `.claude/commands/loom/` needs `.claude/commands/loom/` to
#   algebraically cancel out even when that directory does not physically
#   exist in THIS checkout (e.g. a fresh git worktree, which — unlike this
#   repo's own dogfooded primary checkout — has no `.claude/commands/loom`
#   symlink at all; #6321). A plain `[[ -e path/with/../../nonexistent/.. ]]`
#   test would false-positive there.
#
#   Only git-tracked files are scanned (`git ls-files`), so this
#   automatically respects .gitignore — build outputs, node_modules/,
#   target/, .loom/worktrees/, etc. are never walked. Directory-symlinked
#   trees (e.g. `.loom/roles -> ../defaults/roles`, `.loom/scripts ->
#   ../defaults/scripts`) are never traversed by `git ls-files` either — git
#   tracks the symlink itself as one entry, not its target's contents — so
#   they are naturally out of scope here too (their real files live under
#   `defaults/`, covered structurally above where applicable).
#
# Second check (#17340): split-prompt function cross-check. A role core
# `defaults/.claude/commands/loom/<role>.md` whose code blocks call a shell
# function that is defined ONLY in a sibling `<role>-*.md` fails at run time
# with `<fn>: not found` (judge.md step 4 called `spec_reconcile`, defined only
# in judge-reference.md). A sibling-defined function the core calls is flagged
# unless the core defines it too, or carries a `# external-fn: <fn> - <trigger>`
# comment naming the exceptional-state trigger and the explicit load
# instruction at the call site.
#
# Usage:
#   check-dangling-links.sh [ROOT]
#     ROOT  Repository root to scan. Defaults to `git rev-parse
#           --show-toplevel`, then the script's own repo root.
#
#   check-dangling-links.sh --self-test
#     Runs isolated, synthetic-fixture regression tests — the plain-mode
#     checks (a dangling relative link, a fenced-code-block example that must
#     NOT be flagged, and a valid link) plus the destination-aware
#     `defaults/**` mode (a link that only resolves once rebased to its
#     installed directory, and a `defaults/.loom/CLAUDE.md`-style fixture
#     whose root-relative link must be flagged and whose `.loom/`-relative
#     links must resolve) plus a `%20`-spelled filename space (not flagged
#     when the decoded file exists, still flagged when it does not) — and
#     asserts the checker discriminates correctly in each. Does not touch
#     the real repo tree.
#
# Exit codes: 0 = clean (or self-test passed); 1 = dangling link(s) found (or
# self-test failed) — details printed to stderr as `file:line`.

set -euo pipefail

# --- Path normalization ----------------------------------------------------
# Algebraically collapses "." and ".." segments in a slash-separated relative
# path WITHOUT touching the filesystem. A plain `[[ -e ]]` test on a literal
# path containing "../" through a directory that doesn't physically exist in
# THIS checkout (e.g. `.claude/commands/loom/../../../.loom/docs/foo.md`,
# where `.claude/commands/loom/` is only a symlink in this repo's own
# dogfooded primary checkout, absent from a fresh git worktree) fails even
# though the path is mathematically valid — see #6321. Portable to bash 3.2+
# (no negative array indices).
normalize_path() {
  local path="$1" seg
  local -a segs out
  IFS='/' read -r -a segs <<<"$path"
  out=()
  for seg in "${segs[@]}"; do
    case "$seg" in
      "" | ".") continue ;;
      "..")
        if [[ ${#out[@]} -gt 0 && "${out[$((${#out[@]} - 1))]}" != ".." ]]; then
          out=("${out[@]:0:$((${#out[@]} - 1))}")
        else
          out+=("..")
        fi
        ;;
      *) out+=("$seg") ;;
    esac
  done
  local IFS='/'
  echo "${out[*]}"
}

# --- Core check ----------------------------------------------------------
# Scans one markdown file for dangling relative links. Prints violations to
# stderr as "DANGLING-LINK: <file>:<line> ...". Returns 0 if clean, 1 if any
# dangling link was found.
#
# Optional args (both empty/"0" by default — the plain, non-`defaults/` mode):
#   dir_override  Resolve link targets against THIS directory instead of
#                 `dirname "$relfile"` — used for the `defaults/**`
#                 destination-aware mode, where the file's installed
#                 directory differs from its location in this source repo.
check_file() {
  local root="$1" relfile="$2" dir_override="${3:-}"
  local f="$root/$relfile"
  local dir fail=0
  if [[ -n "$dir_override" ]]; then
    dir="$dir_override"
  else
    dir="$(dirname "$relfile")"
  fi

  # Single awk pass per file (not a per-line subprocess spawn — with ~225
  # tracked markdown files and some multi-thousand-line docs, a per-line
  # `read` + `grep` pipeline measured minutes; this is sub-second). Emits
  # "lineno<TAB>target" for every "](target)" match on a line that is not
  # inside a fenced code block (``` or ~~~ toggles fence state, mirroring
  # GitHub's own fencing rule of "any line starting with the fence marker,
  # ignoring leading whitespace").
  while IFS=$'\t' read -r lineno target; do
    [[ -z "$lineno" ]] && continue

    local path_part decoded resolved
    case "$target" in
      http://* | https://* | mailto:* | "#"*) continue ;;
    esac

    # Skip templated/placeholder targets (e.g. "<workspace>", "<PR_NUMBER>")
    # — these are prose examples, not real link targets.
    [[ "$target" == *"<"* ]] && continue

    # Strip a leading "./" (same-directory, spelled explicitly).
    target="${target#./}"

    # Split off any #anchor fragment before path checks.
    path_part="${target%%#*}"
    [[ -z "$path_part" ]] && continue

    # Skip anything that still looks like a URL scheme (e.g. "ssh://",
    # "ftp://") not covered by the case above.
    [[ "$path_part" == *"://"* ]] && continue

    # A Markdown destination may spell a filename space as "%20" (#16950):
    # GitHub and browsers decode it before touching the filesystem, so the
    # comparison uses the decoded path — the same one-escape decode #16924
    # specified for the resync migration's link scan. Nothing else is decoded.
    decoded="${path_part//%20/ }"

    resolved="$(normalize_path "${dir}/${decoded}")"

    # `.claude/commands/loom/` only exists on disk as a gitignored, dogfood-
    # only symlink in this repo's own PRIMARY checkout (`scripts/install/
    # dogfood-commands.sh`) — a fresh worktree or CI checkout has no such
    # path at all, even though the corresponding template content is real
    # and git-tracked under `defaults/.claude/...`. So in destination-aware
    # mode, a resolved target under `.claude/` is checked against its
    # `defaults/.claude/...` SOURCE instead of the (unreliable) installed
    # path — the two are byte-identical post-install (DIRECT_MAP_PREFIXES,
    # no rename). `.loom/` and `.github/` don't need this: `.loom/docs/**`
    # and `.loom/roles` are real git-tracked content in this repo (the
    # former dogfood-installed permanently, the latter a tracked symlink),
    # and `.github/**` is this repo's own independently-tracked directory.
    exists_check="$root/$resolved"
    if [[ -n "$dir_override" && "$resolved" == .claude/* ]]; then
      exists_check="$root/defaults/$resolved"
    fi

    if [[ ! -e "$exists_check" ]]; then
      echo "DANGLING-LINK: ${relfile}:${lineno} links '${path_part}' which does not resolve to an existing file/dir (resolved: ${resolved}${dir_override:+, installed dir: $dir_override})" >&2
      echo "  line: $(sed -n "${lineno}p" "$f" | sed 's/^[[:space:]]*//')" >&2
      fail=1
    fi
  done < <(
    awk '
    BEGIN { infence = 0 }
    {
      line = $0
      if (line ~ /^[[:space:]]*(```|~~~)/) { infence = 1 - infence; next }
      if (infence) next
      s = line
      while (match(s, /\]\([^)]+\)/)) {
        target = substr(s, RSTART + 2, RLENGTH - 3)
        print NR "\t" target
        s = substr(s, RSTART + RLENGTH)
      }
    }
  ' "$f"
  )

  return $fail
}

# --- Self-test -------------------------------------------------------------
run_self_test() {
  local tmp
  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' RETURN

  mkdir -p "$tmp/docs"
  echo "# Real target" >"$tmp/docs/real.md"

  cat >"$tmp/docs/fixture.md" <<'EOF'
# Fixture

A valid link: [real](real.md).

A dangling link: [missing](missing.md).

An example inside a fenced code block, which must NOT be flagged:

```
See [example](does-not-exist.md) for the syntax.
```

A templated placeholder, which must NOT be flagged: [ws](<workspace>/foo.md).
EOF

  local self_test_fail=0

  echo "check-dangling-links --self-test: asserting the checker flags the dangling link but not the valid link, fenced example, or placeholder..."
  local out
  if out="$(check_file "$tmp" "docs/fixture.md" 2>&1)"; then
    echo "SELF-TEST FAIL: check_file did not detect the dangling link" >&2
    self_test_fail=1
  else
    if [[ "$out" == *"missing.md"* ]]; then
      echo "  ok: dangling link to missing.md correctly flagged"
    else
      echo "SELF-TEST FAIL: expected a report mentioning missing.md, got: $out" >&2
      self_test_fail=1
    fi
    if [[ "$out" == *"does-not-exist.md"* ]]; then
      echo "SELF-TEST FAIL: fenced-code-block example was incorrectly flagged" >&2
      self_test_fail=1
    else
      echo "  ok: fenced-code-block example correctly NOT flagged"
    fi
    if [[ "$out" == *"real.md"* ]]; then
      echo "SELF-TEST FAIL: valid link to real.md was incorrectly flagged" >&2
      self_test_fail=1
    else
      echo "  ok: valid link to real.md correctly NOT flagged"
    fi
    if [[ "$out" == *"workspace"* ]]; then
      echo "SELF-TEST FAIL: templated placeholder was incorrectly flagged" >&2
      self_test_fail=1
    else
      echo "  ok: templated placeholder correctly NOT flagged"
    fi
  fi

  # Now correct the fixture and assert a clean pass.
  cat >"$tmp/docs/fixture.md" <<'EOF'
# Fixture

A valid link: [real](real.md).
EOF

  echo "check-dangling-links --self-test: asserting the checker passes once corrected..."
  if ! check_file "$tmp" "docs/fixture.md"; then
    echo "SELF-TEST FAIL: check_file still fails after the fixture was corrected" >&2
    self_test_fail=1
  else
    echo "  ok: clean fixture passes"
  fi

  if [[ "$self_test_fail" -ne 0 ]]; then
    echo "" >&2
    echo "check-dangling-links --self-test: FAIL — the checker's discriminating power has regressed." >&2
    return 1
  fi

  echo "check-dangling-links --self-test: OK."
  return 0
}

# --- Self-test: destination-aware `defaults/**` mode -----------------------
# Regression-tests the exact bug class from issue #6321: a template file
# whose links are correct once installed but dangling if resolved literally
# at the template's own source-repo path (and vice versa).
run_self_test_installed_destination_mode() {
  local tmp
  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' RETURN

  local self_test_fail=0

  # --- Case 1: a `defaults/.claude/commands/loom/*.md`-shaped file, checked
  # with dir_override set to its INSTALLED directory ("a/b/c" — 3 levels
  # deep, matching the real `.claude/commands/loom/` case). A naive,
  # not-rebased link is dangling once resolved against that deeper installed
  # directory; the properly-rebased `../../../` form (the actual fix applied
  # to defaults/.claude/commands/loom/builder.md in #6321) resolves
  # correctly — including through the "a/b/c" path segments, which do not
  # physically exist in this synthetic fixture at all (mirrors a fresh
  # worktree with no dogfood `.claude/commands/loom` symlink).
  mkdir -p "$tmp/shared"
  echo "# Real doc" >"$tmp/shared/real.md"

  cat >"$tmp/role-fixture.md" <<'EOF'
# Role fixture

A naive (wrong once installed 3 dirs deep) link: [bad](shared/real.md).

A correctly rebased link: [good](../../../shared/real.md).
EOF

  echo "check-dangling-links --self-test (installed-destination mode): asserting a naive not-rebased link is flagged once resolved against a deeper installed directory, but a correctly rebased link is not..."
  local out
  if out="$(check_file "$tmp" "role-fixture.md" "a/b/c" 0 2>&1)"; then
    echo "SELF-TEST FAIL: expected the naive link to be flagged as dangling" >&2
    self_test_fail=1
  elif [[ "$out" == *"'shared/real.md'"* && "$out" != *"'../../../shared/real.md'"* ]]; then
    echo "  ok: naive link flagged, correctly-rebased link not flagged"
  else
    echo "SELF-TEST FAIL: unexpected report: $out" >&2
    self_test_fail=1
  fi

  # --- Case 2: a `defaults/.loom/CLAUDE.md`-shaped fixture — a
  # repo-root-relative `](.loom/docs/...)` link is WRONG resolved against
  # the installed `.loom/` directory, and nothing rewrites it at install time
  # any more (#16398: the templates are authored with link targets relative
  # to `.loom/`), so the checker must flag it rather than paper over it. The
  # authored form, `](docs/...)`, resolves.
  mkdir -p "$tmp/installed/.loom/docs"
  echo "# Daemon reference" >"$tmp/installed/.loom/docs/daemon-reference.md"

  cat >"$tmp/claude-md-fixture.md" <<'EOF'
# CLAUDE.md fixture, root-relative (wrong)

See [daemon-reference](.loom/docs/daemon-reference.md).
EOF

  echo "check-dangling-links --self-test (installed-destination mode): asserting a root-relative .loom/docs link in a .loom/CLAUDE.md-shaped file is flagged..."
  if check_file "$tmp/installed" "../claude-md-fixture.md" ".loom" >/dev/null 2>&1; then
    echo "SELF-TEST FAIL: expected the root-relative link to be flagged as dangling" >&2
    self_test_fail=1
  else
    echo "  ok: root-relative link correctly flagged as dangling"
  fi

  cat >"$tmp/claude-md-fixture.md" <<'EOF'
# CLAUDE.md fixture, authored for .loom/ (right)

See [daemon-reference](docs/daemon-reference.md) and [config](../.github/CONFIGURATION.md).
EOF
  mkdir -p "$tmp/installed/.github"
  echo "# Configuration" >"$tmp/installed/.github/CONFIGURATION.md"

  echo "check-dangling-links --self-test (installed-destination mode): asserting the authored .loom/-relative links resolve cleanly..."
  if ! check_file "$tmp/installed" "../claude-md-fixture.md" ".loom" >/dev/null 2>&1; then
    echo "SELF-TEST FAIL: expected the .loom/-relative links to resolve cleanly" >&2
    self_test_fail=1
  else
    echo "  ok: .loom/-relative links correctly resolve"
  fi

  if [[ "$self_test_fail" -ne 0 ]]; then
    echo "" >&2
    echo "check-dangling-links --self-test (installed-destination mode): FAIL." >&2
    return 1
  fi

  echo "check-dangling-links --self-test (installed-destination mode): OK."
  return 0
}

# --- Self-test: percent-encoded space in the link target --------------------
# Regression-tests issue #16950: a "%20"-spelled filename space must resolve
# when the decoded file exists, and must still be flagged when it does not.
run_self_test_percent_encoded_space() {
  local tmp
  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' RETURN

  local self_test_fail=0

  mkdir -p "$tmp/.loom/roles"
  echo "# Team" >"$tmp/.loom/roles/Team Reviewer.md"

  cat >"$tmp/README.md" <<'EOF'
# Fixture

A link that spells the filename space as %20: [Reviewer](.loom/roles/Team%20Reviewer.md#team).
EOF

  echo "check-dangling-links --self-test (percent-encoded space): asserting a %20 link to an existing file is NOT flagged..."
  local out
  if out="$(check_file "$tmp" "README.md" 2>&1)"; then
    echo "  ok: %20 link to an existing file correctly NOT flagged"
  else
    echo "SELF-TEST FAIL: a %20 link to an existing file was flagged as dangling: $out" >&2
    self_test_fail=1
  fi

  cat >"$tmp/README.md" <<'EOF'
# Fixture

A %20 link to a file that does not exist: [Gone](.loom/roles/Missing%20Role.md).
EOF

  echo "check-dangling-links --self-test (percent-encoded space): asserting a %20 link to a missing file is still flagged..."
  if out="$(check_file "$tmp" "README.md" 2>&1)"; then
    echo "SELF-TEST FAIL: expected the %20 link to a missing file to be flagged as dangling" >&2
    self_test_fail=1
  elif [[ "$out" == *"links '.loom/roles/Missing%20Role.md'"* ]]; then
    echo "  ok: %20 link to a missing file correctly flagged"
  else
    echo "SELF-TEST FAIL: unexpected report: $out" >&2
    self_test_fail=1
  fi

  if [[ "$self_test_fail" -ne 0 ]]; then
    echo "" >&2
    echo "check-dangling-links --self-test (percent-encoded space): FAIL." >&2
    return 1
  fi

  echo "check-dangling-links --self-test (percent-encoded space): OK."
  return 0
}

# --- Split-prompt function cross-check (#17340) --------------------------------
# check_core_function_defs ROOT: for each `<dir>/<role>.md` with siblings
# `<dir>/<role>-*.md` under defaults/.claude/commands/loom, flag a function
# defined (`name() {` at line start) only in a sibling yet called in the core's
# fenced code with no core definition and no `# external-fn: <name>` marker.
check_core_function_defs() {
  local root="$1" dir core base sib name rc=0 defs_sib calls
  dir="$root/defaults/.claude/commands/loom"
  [[ -d "$dir" ]] || return 0
  for core in "$dir"/*.md; do
    base="${core%.md}"
    [[ "${core##*/}" == *-*.md ]] && continue
    for sib in "$base"-*.md; do
      [[ -f "$sib" ]] || continue
      defs_sib="$(grep -oE '^[a-z_][a-z0-9_]*\(\) \{$' "$sib" | sed 's/() {$//' || true)"
      while IFS= read -r name; do
        [[ -n "$name" ]] || continue
        grep -qE "^${name}\(\) \{\$" "$core" && continue
        grep -qE "^# external-fn: ${name}( |\$)" "$core" && continue
        # a call = the name at a command position inside a fenced block
        calls="$(awk -v n="$name" '
          /^```/ { f = !f; next }
          f && $0 ~ "(^|[ |;(\"$])" n "([ ;)\"]|$)" && $0 !~ /^[[:space:]]*#/ { print FNR }
        ' "$core" | head -1)"
        if [[ -n "$calls" ]]; then
          echo "${core#"$root"/}:${calls}: calls \`${name}\`, defined only in ${sib#"$root"/} — define it in the core or add a \`# external-fn: ${name} - <trigger>\` load instruction" >&2
          rc=1
        fi
      done <<<"$defs_sib"
    done
  done
  return "$rc"
}

run_self_test_core_function_defs() {
  local tmp rc=0 d
  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' RETURN
  # A dashed directory in the ROOT path must not make the core look like a sibling.
  d="$tmp/dashed-root/defaults/.claude/commands/loom"
  mkdir -p "$d"
  printf '%s\n' '# core' '```bash' 'echo x | helper_fn' '```' >"$d/r.md"
  printf '%s\n' '# sib' '```bash' 'helper_fn() {' '  :' '}' '```' >"$d/r-reference.md"
  echo "check-dangling-links --self-test (function cross-check): asserting a sibling-only function called by the core is flagged..."
  if check_core_function_defs "$tmp/dashed-root" 2>/dev/null; then
    echo "  FAIL: sibling-only call was not flagged" >&2; rc=1
  fi
  printf '%s\n' '# core' '```bash' '# external-fn: helper_fn - only on trigger X; load r-reference.md first' 'echo x | helper_fn' '```' >"$d/r.md"
  echo "check-dangling-links --self-test (function cross-check): asserting an external-fn marker is accepted..."
  check_core_function_defs "$tmp/dashed-root" 2>/dev/null || { echo "  FAIL: marked call was flagged" >&2; rc=1; }
  printf '%s\n' '# core' '```bash' 'helper_fn() {' '  :' '}' 'echo x | helper_fn' '```' >"$d/r.md"
  echo "check-dangling-links --self-test (function cross-check): asserting a core-defined function is accepted..."
  check_core_function_defs "$tmp/dashed-root" 2>/dev/null || { echo "  FAIL: core-defined call was flagged" >&2; rc=1; }
  if [[ "$rc" -eq 0 ]]; then echo "check-dangling-links --self-test (function cross-check): OK."; else echo "check-dangling-links --self-test (function cross-check): FAIL." >&2; fi
  return "$rc"
}

# --- Entry point -------------------------------------------------------------
if [[ "${1:-}" == "--self-test" ]]; then
  self_test_status=0
  run_self_test || self_test_status=1
  echo ""
  run_self_test_installed_destination_mode || self_test_status=1
  echo ""
  run_self_test_percent_encoded_space || self_test_status=1
  echo ""
  run_self_test_core_function_defs || self_test_status=1
  exit "$self_test_status"
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [[ $# -ge 1 && -n "${1:-}" ]]; then
  ROOT="$1"
else
  if ROOT="$(git -C "$SCRIPT_DIR" rev-parse --show-toplevel 2>/dev/null)"; then
    :
  else
    ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
  fi
fi

# See the header comment: most of `defaults/**` is still skipped structurally
# — its install destination renames the subtree in a way this script does not
# model (`defaults/docs/*.md` is separately covered by
# check-docs-defaults-parity.sh; the rest — hooks/, roles/, scripts/,
# runtimes/, optional/, config/, and loose top-level files — is unaudited).
SKIP_PREFIXES=("defaults/")

# `defaults/**` subtrees that map to their installed destination via a plain
# "defaults/" prefix strip (no rename) — opted INTO the destination-aware
# check below instead of being skipped. See the header comment.
DIRECT_MAP_PREFIXES=("defaults/.loom/" "defaults/.claude/" "defaults/.github/")

is_skipped() {
  local relfile="$1" prefix
  for prefix in "${SKIP_PREFIXES[@]}"; do
    [[ "$relfile" == "$prefix"* ]] && return 0
  done
  return 1
}

# Returns the direct-map prefix `relfile` falls under via stdout, or empty +
# non-zero exit if it isn't under any of DIRECT_MAP_PREFIXES.
direct_map_prefix_for() {
  local relfile="$1" prefix
  for prefix in "${DIRECT_MAP_PREFIXES[@]}"; do
    if [[ "$relfile" == "$prefix"* ]]; then
      echo "$prefix"
      return 0
    fi
  done
  return 1
}

overall_fail=0
files_checked=0

while IFS= read -r -d '' relfile; do
  if prefix="$(direct_map_prefix_for "$relfile")"; then
    # Installed path = "defaults/" stripped (the mapped subtrees rename
    # nothing beyond that — see DIRECT_MAP_PREFIXES above).
    installed_relfile="${relfile#defaults/}"
    files_checked=$((files_checked + 1))
    check_file "$ROOT" "$relfile" "$(dirname "$installed_relfile")" || overall_fail=1
    continue
  fi
  is_skipped "$relfile" && continue
  files_checked=$((files_checked + 1))
  check_file "$ROOT" "$relfile" || overall_fail=1
done < <(cd "$ROOT" && git ls-files -z -- '*.md')

check_core_function_defs "$ROOT" || overall_fail=1

if [[ "$overall_fail" -ne 0 ]]; then
  {
    echo ""
    echo "check-dangling-links: FAIL — see violations above."
    echo ""
    echo "A relative markdown link/image target must resolve to a real file or"
    echo "directory in the repo (checked against git-tracked *.md files only). Fix"
    echo "the path, or rewrite the link to an absolute https://github.com/... URL if"
    echo "the target is genuinely elsewhere."
  } >&2
  exit 1
fi

echo "check-dangling-links: OK — checked ${files_checked} tracked markdown file(s), no dangling internal links found."
exit 0
