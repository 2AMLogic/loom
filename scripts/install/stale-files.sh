#!/usr/bin/env bash
# Stale-entry sweep (upgrade path) for install-loom.sh (#3450, #3492, #16391).
#
# Sourced by scripts/install-loom.sh and by
# tests/install/test-uninstall-linked-mode.sh. It lives in its own file for
# the same reason retired-files.sh does (#14846): install-loom.sh runs argv
# parsing and installs at top level, so a test cannot source it.
#
# Callers must provide the install.sh logging helpers `info`, `success` and
# `warning`. Defining this file has no side effects beyond the function below,
# plus sourcing manifest.sh for the helpers the function uses.
#
# On upgrade, entries the PREVIOUS install recorded in
# .loom/install-metadata.json that the new install no longer delivers are
# orphans from upstream renames/deletions and must go, so they don't
# accumulate. Only files the installer originally wrote are candidates --
# operator-added files are never in the previous manifest, so they are safe by
# construction.
#
# Issue #3450 defense-in-depth: v0.7.2 (and earlier) wrote an over-broad
# manifest that included consumer-authored .github/workflows/*.yml, custom
# .gitignore entries, and pre-existing CLAUDE.md. The narrowed manifest no
# longer lists those paths -- but the sweep below would happily git-rm them as
# "stale". The carve-out here mirrors the uninstall-side skip list so an
# upgrade from a v0.7.2 install does NOT delete consumer-owned files. See
# scripts/uninstall-loom.sh near the "v0.7.2's over-broad manifest" comment.
#
# Issue #3492 ownership-boundary intersection: in addition to that allowlist,
# every candidate is intersected against the CURRENT Loom ownership set
# (_emit_loom_ownership_set -- the same path set
# _emit_installed_files_manifest produces). If a stale-manifest entry is NOT in
# the current ownership set, the current defaults/ does not ship it; it is
# preserved with a warning rather than git-rm'd. This defends against
# pre-#3450 manifests that listed consumer-authored .claude/skills/**,
# .claude/commands/<non-loom>/**, etc.
#
# Issue #16391 (linked install mode): a previous `installed_files` entry that
# sits under a symlinked managed directory is never swept -- `[[ -e ]]` is
# true through the link, and `git rm` would delete INSIDE the shared host
# install the link points at. Stale `installed_links` entries (a link the
# previous install recorded that the new one no longer delivers) are swept by
# removing ONLY the symlink itself. The host tree is never traversed.

# Provides _has_symlink_ancestor_under, _parse_installed_files,
# _parse_installed_links and LOOM_MANAGED_LINK_DIRS. Side-effect free.
# shellcheck source=scripts/install/manifest.sh
source "$(dirname "${BASH_SOURCE[0]}")/manifest.sh"

# loom_sweep_stale_files <read_root> <git_root> <installed_files_json> <installed_links_json> <ownership_set> <confirm>
#   read_root             repo whose previous .loom/install-metadata.json is
#                         read (install-loom.sh passes "$TARGET_PATH"); the
#                         symlink-ancestor check runs against it AND git_root.
#   git_root              directory `git rm` runs in, via `git -C` (the install
#                         worktree -- install-loom.sh has cd'd there, so this
#                         preserves the pre-extraction behavior).
#   installed_files_json  the NEW install's "installed_files" array literal.
#   installed_links_json  the NEW install's "installed_links" array literal
#                         (`[]` in copy mode, so every previously recorded link
#                         is stale).
#   ownership_set         output of _emit_loom_ownership_set.
#   confirm               "yes" removes without asking; anything else asks [y/N]
#                         first.
# Requires jq to read the previous metadata (as before #16391 -- without it
# the sweep is a no-op and stale files simply accumulate). Never relies on the
# caller's cwd. Always returns 0.
loom_sweep_stale_files() {
  local read_root="$1" git_root="$2" installed_files_json="$3"
  local installed_links_json="$4" ownership_set="$5" confirm="$6"
  local metadata_path="$read_root/.loom/install-metadata.json"
  local -a stale_files=() stale_links=() preserved_not_owned=() new_link_paths=()
  local prev_file link_path d f rest deleted is_managed still_linked
  local proceed=true confirm_answer=""

  if [[ -f "$metadata_path" ]] && command -v jq >/dev/null 2>&1; then
    # The new link set, as plain paths, for the stale-link comparison below.
    rest="$installed_links_json"
    while [[ "$rest" == *'"path"'* ]]; do
      rest="${rest#*\"path\"}"
      rest="${rest#*:}"
      rest="${rest#"${rest%%[![:space:]]*}"}"
      rest="${rest#\"}"
      new_link_paths+=("${rest%%\"*}")
    done

    while IFS= read -r -d '' prev_file; do
      [[ -n "$prev_file" ]] || continue

      # Defense-in-depth (#3450, #3480): never sweep files in Loom's
      # "consumer-owned" carve-out, even if they appear in the previous
      # manifest. Mirrors the uninstall-side skip list.
      #
      # .github/ is an ALLOWLIST: only the files Loom actually ships into
      # targets (source of truth: defaults/.github/ as walked by
      # scripts/install/manifest.sh) fall through to the sweep. Everything
      # else under .github/ -- consumer workflows, composite actions,
      # dependabot.yml, etc. -- is consumer-owned by default and never swept,
      # even when a legacy over-broad manifest (v0.7.x, #3450) lists it.
      # If Loom ever ships new .github/ files (e.g. workflows), add those
      # exact paths here AND in scripts/uninstall-loom.sh.
      case "$prev_file" in
        CLAUDE.md|AGENTS.md|.gitignore|.claude/settings.json)
          continue
          ;;
        .github/labels.yml|.github/CONFIGURATION.md|.github/ISSUE_TEMPLATE/config.yml|.github/ISSUE_TEMPLATE/task.yml)
          # Loom-shipped -- fall through to the sweep. Note (#4187): labels.yml is
          # co-owned -- Loom manages only its BEGIN/END LOOM LABELS block. This
          # sweep only fires if Loom STOPS shipping the file entirely; while it is
          # shipped the block-merge in loom-daemon init owns updates. If labels.yml
          # is ever retired, a whole-file git rm here would still take consumer
          # labels with it -- prefer a marker-block strip (see uninstall-loom.sh).
          ;;
        .github/*)
          # Consumer-owned by default.
          continue
          ;;
      esac

      # Issue #3492: intersect against the current ownership boundary. A
      # path the previous manifest claimed Loom owned but that the current
      # defaults/ no longer ships is consumer-authored (captured by an
      # over-broad pre-#3450 manifest) and must NOT be git-rm'd.
      # Issue #7285: here-string, never `printf ... | grep -q` -- the
      # ownership set is multi-KB, so an early-exiting `grep -q` can
      # SIGPIPE printf mid-write and, under `pipefail`, that broken-pipe
      # status masks a real match (inverting this ownership decision).
      if [[ -n "$ownership_set" ]] \
          && ! grep -Fxq -- "$prev_file" <<<"$ownership_set"; then
        preserved_not_owned+=("$prev_file")
        continue
      fi

      # Linked install (#16391): a file reached through a symlinked managed
      # directory lives in the shared host install, not in this repo. `git rm`
      # on that path would delete it there, for every consumer on the host, so
      # it is not a sweep candidate under either root.
      if _has_symlink_ancestor_under "$read_root" "$prev_file" \
          || _has_symlink_ancestor_under "$git_root" "$prev_file"; then
        continue
      fi

      # Is this file still in the new installed set?
      if [[ "$installed_files_json" != *"\"${prev_file}\""* ]]; then
        stale_files+=("$prev_file")
      fi
    done < <(_parse_installed_files "$metadata_path")

    # Linked install (#16391): a managed directory symlink the previous install
    # recorded that the new install no longer delivers is stale. Only a
    # Loom-managed directory may be named here; removal below is of the link
    # itself alone.
    while IFS= read -r -d '' link_path && IFS= read -r -d '' _; do
      [[ -n "$link_path" ]] || continue
      is_managed=false
      for d in "${LOOM_MANAGED_LINK_DIRS[@]}"; do
        if [[ "$link_path" == "$d" || "$link_path" == "$d"/* ]]; then
          is_managed=true
          break
        fi
      done
      [[ "$is_managed" == "true" ]] || continue
      still_linked=false
      for d in ${new_link_paths[@]+"${new_link_paths[@]}"}; do
        if [[ "$d" == "$link_path" ]]; then
          still_linked=true
          break
        fi
      done
      if [[ "$still_linked" == "false" ]]; then
        stale_links+=("$link_path")
      fi
    done < <(_parse_installed_links "$metadata_path")
  fi

  # Issue #3492: surface preserved paths so operators can audit their tree
  # for other pre-#3450 contamination. Single warning per file, no silent
  # skip.
  if (( ${#preserved_not_owned[@]} > 0 )); then
    for f in "${preserved_not_owned[@]}"; do
      warning "preserving ${f} (not owned by current Loom defaults/; likely consumer-authored, captured by pre-#3450 manifest)"
    done
  fi

  if (( ${#stale_files[@]} > 0 )); then
    echo ""
    info "Stale files from previous Loom install (removed or renamed upstream):"
    for f in "${stale_files[@]}"; do
      echo "    - $f"
    done
    echo ""
    if [[ "$confirm" != "yes" ]]; then
      read -r -p "Remove these ${#stale_files[@]} stale file(s)? [y/N] " confirm_answer
      [[ "$confirm_answer" =~ ^[Yy]$ ]] || proceed=false
    fi
    if [[ "$proceed" == "true" ]]; then
      deleted=0
      for f in "${stale_files[@]}"; do
        # Defense in depth (#16391): the candidate list already excludes paths
        # behind a symlinked directory; re-check here so `git rm` can never be
        # handed one, whatever a future caller passes in.
        if _has_symlink_ancestor_under "$git_root" "$f"; then
          warning "skipping stale file ${f} (reached through a symlinked directory)"
          continue
        fi
        if git -C "$git_root" rm --quiet --force "$f" 2>/dev/null; then
          (( deleted++ )) || true
        else
          warning "Could not remove stale file: $f (may have been removed already)"
        fi
      done
      success "Removed $deleted stale file(s) from previous Loom version"
    else
      info "Skipping stale file removal (user declined)"
    fi
  fi

  if (( ${#stale_links[@]} > 0 )); then
    echo ""
    info "Stale Loom-managed symlinks from previous Loom install (no longer delivered as links):"
    for f in "${stale_links[@]}"; do
      echo "    - $f"
    done
    echo ""
    proceed=true
    if [[ "$confirm" != "yes" ]]; then
      read -r -p "Remove these ${#stale_links[@]} symlink(s)? [y/N] " confirm_answer
      [[ "$confirm_answer" =~ ^[Yy]$ ]] || proceed=false
    fi
    if [[ "$proceed" == "true" ]]; then
      deleted=0
      for f in "${stale_links[@]}"; do
        # Only the symlink itself, never anything it points at: `git rm` and
        # `rm -f` on a symlink path (no trailing "/") unlink the name. A path
        # that is not a symlink right now (already gone, or replaced by a real
        # directory) is left alone -- a real directory is never removed here.
        if [[ -L "$git_root/$f" ]]; then
          if git -C "$git_root" rm --quiet --force "$f" 2>/dev/null \
              || rm -f "$git_root/$f"; then
            (( deleted++ )) || true
          fi
        fi
      done
      success "Removed $deleted stale symlink(s) from previous Loom version"
    else
      info "Skipping stale symlink removal (user declined)"
    fi
  fi
  return 0
}
