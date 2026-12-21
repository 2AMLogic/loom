# Linked Install Mode: Layout, `layout_version`, and Agents Decision (Issue #16389, Parent #16387)

**Status:** implemented by #16390–#16399 (layout contract). Two clauses are
recorded but not yet enforced, and say so where they appear: the `min_version`
gate (`L6`) and the daemon restart on a channel move. The Builder/Judge/Doctor
qualification of parent #16387 is recorded under
[Role-surface qualification](#role-surface-qualification-closeout-of-parent-16387-2026-12-08).
**Date:** 2026-12-01 (verified against `c8263ab50`)
**Contract alignment:** draft requirements `L1`–`L8` in `INSTALLER-CONTRACT.md` ([2AMLogic/repo#879](https://github.com/2AMLogic/repo/pull/879); reference implementation [2AMLogic/repo#880](https://github.com/2AMLogic/repo/issues/880))

## Problem and Design Goals

Traditional copy-mode Loom installs vendor ~870 files into every consumer
repository. Across a multi-repo fleet, each Loom release produces a resync PR
per consumer (measured at roughly one PR in twenty over the week ending
2026-12-01), allows scripts in a consumer repo to skew behind the host's
`loom-daemon`, and leaves guard scripts inside the consumer's writable git tree.

Linked install mode is an **opt-in second install mode**:

- **Copy mode stays the default** and does not change behaviour. Existing
  copy-mode installer, resync, and fleet-sync tests must pass unchanged.
- **Install once per machine, link per consumer:** a Loom release is installed
  once into an immutable, read-only host version tree alongside its matching
  `loom-daemon` binary; a linked consumer commits a small, fixed set of
  directory symlinks pointing through a host channel pointer (`stable` or
  `canary`).
- **Zero consumer diff on normal releases:** activating a new Loom release on a
  host moves one channel symlink atomically and changes nothing in any linked
  consumer repository. Only a structural change that bumps `layout_version`
  requires a PR in linked consumers.
- **Fail closed:** if the host link root is missing or unmounted, every
  `PreToolUse` guard blocks with a message naming the missing target rather
  than failing open.

This document specifies the host layout, the `layout_version: 1` consumer link
set, the consumer-owned file set, the decision for `.claude/agents/loom-*.md`,
the `.loom/resync-ignore` refusal rule, and the conformance mapping to `L1`–`L8`
consumed by implementation issues #16390–#16399.

---

## Host Layout and Channels (`L1`, `L2`)

### Link root and directory tree

The host payload lives under `<link-root>/loom/`, where `<link-root>` defaults
to **`/opt/2amlogic`** and may be overridden at install/link time with
`--root <dir>`. Because consumer symlinks commit the absolute path through
`<link-root>`, every developer machine, fleet worker, and container opening a
linked consumer must expose `<link-root>` at the same absolute path (a
read-only mount inside containers is sufficient).

```text
<link-root>/loom/
  stable -> versions/<version-a>        # channel symlink (atomic rename(2))
  canary -> versions/<version-b>        # channel symlink (atomic rename(2))
  versions/
    <version>/                          # immutable once written; read-only to agent sessions
      VERSION                           # exact release version, e.g. "0.21.0\n"
      layout_version                    # integer layout version, e.g. "1\n"
      libexec/
        loom-daemon                     # matching loom-daemon binary (installed as one unit)
        loom-tools                      # matching loom-tools binary (when shipped separately)
      bin/                              # consumer .loom/bin target (defaults/.loom/bin/)
        loom
      scripts/                          # consumer .loom/scripts target (defaults/scripts/, excl. tests/)
      roles/                            # consumer .loom/roles target (defaults/roles/)
      docs/                             # consumer .loom/docs target (defaults/docs/)
      runtimes/                         # consumer .loom/runtimes target (defaults/runtimes/)
      hooks/                            # consumer .loom/hooks target (defaults/hooks/, excl. tests/, example-context/, *.template)
      commands/
        loom/                           # consumer .claude/commands/loom target (defaults/.claude/commands/loom/, minus defaults/.loom-internal.list entries)
      skills/                           # consumer .agents/skills/loom target (defaults/.agents/skills/)
      agents/                           # source defaults/.claude/agents/ (for link-time stubs & optional user-scope links)
      CLAUDE.md                         # consumer-independent operating guide (#16398)
      AGENTS.md                         # consumer-independent dual-runtime guide (#16398)
      pricing.json                      # model rate card (defaults/pricing.json)
```

### Host install and channel rules (`L1`, `L2`)

- **Explicit host command (`L1`):** `install.sh --host [--root <dir>] [--channel <name>]`
  (or its `loom-daemon` equivalent in #16399) writes `<link-root>/loom/versions/<version>/`
  and takes no consumer argument. `--channel` defaults to **none**, so
  installing a version does not implicitly activate it. `-y` alone never implies
  `--host`.
  - **The commands (#16399):** the logic is the daemon's — `loom-daemon
    linked-install install [--root <dir>] [--channel <name>] [--dry-run]`,
    `linked-install activate --version <version> --channel <name>`,
    `linked-install list` and `linked-install prune`. From a source checkout
    `install.sh --host [ARGS]` builds the binary and hands `ARGS` over
    (`--host --activate V --channel C` becomes `activate --version V`), and
    `install.sh --link[=<channel>] [--root <dir>] <consumer>` runs
    `loom-daemon init --link[=<channel>] --link-root <dir> <consumer>`.
    The daemon installed into a version tree is the one that ran the command,
    so a tree's `libexec/loom-daemon` and its payload are one release by
    construction.
- **Immutability (`L1`):** once written, a version tree is never mutated in
  place (active sessions may be executing scripts or binaries from it).
  Re-running `--host` for an already-installed `<version>` either verifies the
  tree is byte-identical and reports it unchanged, or refuses. Build into a
  sibling staging directory, strip group/other write bits, and move into place
  atomically.
- **No consumer-specific content (`L1`, `L4`):** top-level `VERSION` and
  `layout_version` are the only generated metadata files in the version tree.
  `CLAUDE.md` and `AGENTS.md` contain no `{{INSTALL_DATE}}` or per-consumer
  link rebasing (#16398). Test suites (`defaults/scripts/tests/`,
  `defaults/hooks/tests/`), `defaults/hooks/example-context/`,
  `defaults/hooks/*.template`, and entries listed in `defaults/.loom-internal.list`
  are excluded from the version tree.
- **No `sudo` (`L1`):** creating `<link-root>` with the right owner is a
  one-time machine administration step. If `<link-root>` is missing or
  unwritable, `--host` exits non-zero and prints the exact admin command to
  create/chown it. `--dry-run` prints the tree and channel pointer it would
  create/move without modifying disk.
- **Atomic channel activation and rollback (`L2`):**
  - `install.sh --host --activate <version> --channel <name>` validates that
    `versions/<version>/` exists (failing with no changes if absent), creates a
    sibling temporary symlink `<link-root>/loom/.<channel>.tmp.<pid>` pointing
    to `versions/<version>`, and calls `rename(2)` onto
    `<link-root>/loom/<channel>` (`ln -sfn` is not atomic and is forbidden).
  - Rollback is the exact same command naming the previous `<version>`.
  - `install.sh --host --list` lists each installed version and which channels
    point at it.
  - `install.sh --host --prune` removes old version trees only on explicit
    request and refuses to remove any version referenced by an active channel.
- **Installed and activated as one unit with `loom-daemon`:**
  - `libexec/loom-daemon` is staged inside `<link-root>/loom/versions/<version>/`
    alongside `scripts/`, `hooks/`, `roles/`, and `pricing.json`.
  - On a host running linked mode, the supervised `loom-daemon` entrypoint
    (`~/.local/bin/loom-daemon` symlink or service unit binary path) points
    through `<link-root>/loom/<channel>/libexec/loom-daemon`, and activating
    the host's channel triggers the supervised restart primitive
    ([`supervised-restart-primitive.md`](supervised-restart-primitive.md)) so
    the running daemon and the scripts/hooks seen by every linked consumer
    always share one release. Not yet enforced (#16399): pointing the
    entrypoint through the channel is the operator's host-provisioning step,
    and `linked-install activate` moves the pointer and says that a daemon
    starting through the channel picks the version up on its next restart —
    it does not restart anything by itself.
  - The existing `~/.local/share/loom-daemon/hooks-home/<version>-<sha>/` unpack
    (`loom-daemon/src/hooks_home.rs`) remains unchanged for copy-mode consumers
    and hosts without `<link-root>`; in linked mode, the immutable version tree
    already provides a read-only, daemon-matched payload root.

---

## Consumer Layout (`layout_version: 1`)

### Committed directory symlinks (`L3`)

In `layout_version: 1`, `install.sh --link[=<channel>] [--root <dir>] <consumer>`
(default `<channel>` = `stable`, default `<root>` = `/opt/2amlogic`) creates
**exactly 8 committed directory symlinks** (`git ls-files -s` mode `120000`):

| # | Consumer path (mode `120000`) | Symlink target | Source tree in `defaults/` | Notes |
|---|---|---|---|---|
| 1 | `.loom/scripts` | `<link-root>/loom/<channel>/scripts` | `defaults/scripts/` (excl. `tests/`) | Scripts, `lib/`, `cli/`. Resolves consumer root via `LOOM_PROJECT_ROOT` then cwd git root (#16397). |
| 2 | `.loom/roles` | `<link-root>/loom/<channel>/roles` | `defaults/roles/` | Shipped role prompts and `.json` metadata. Consumer custom roles live in `.loom-project/roles/` (#16396). |
| 3 | `.loom/docs` | `<link-root>/loom/<channel>/docs` | `defaults/docs/` | Shipped runtime subsystem documentation. |
| 4 | `.loom/runtimes` | `<link-root>/loom/<channel>/runtimes` | `defaults/runtimes/` | Per-runtime capability manifests. |
| 5 | `.loom/bin` | `<link-root>/loom/<channel>/bin` | `defaults/.loom/bin/` | Agent-pool CLI wrapper (`loom`). |
| 6 | `.loom/hooks` | `<link-root>/loom/<channel>/hooks` | `defaults/hooks/` (excl. `tests/`, `example-context/`, `*.template`) | Guard hooks and `hook-wiring.sh`. Requires #16396 (consumer hook files moved to `.loom-project/hooks/`) and #16394 (logs written to `<consumer>/.loom/logs/`). |
| 7 | `.claude/commands/loom` | `<link-root>/loom/<channel>/commands/loom` | `defaults/.claude/commands/loom/` (excluding entries listed in `defaults/.loom-internal.list`) | `/loom:*` slash commands. `.claude/commands/` stays a real directory so co-installed tools (e.g. `repo`) can link sibling namespaces. |
| 8 | `.agents/skills/loom` | `<link-root>/loom/<channel>/skills` | `defaults/.agents/skills/` | One parent directory link holding all `loom-<name>/SKILL.md` directories (26 skills as of `c8263ab50`). Codex CLI 0.172.0 discovers skills one level below a linked parent (`2AMLogic/repo#879`). `.agents/skills/` stays a real directory for sibling tools. |

- **Spot-check invariant (`L3`):** in a freshly linked consumer,
  `git ls-files -s` shows **8** mode `120000` payload entries matching the table
  above, and zero per-file symlinks.
- **`--link` vs. `--dev` / `--dogfood` (`L3`):** `--link` is a distinct flag
  from `--dev` and `--dogfood`. `--dev`/`--dogfood` target a local source clone
  and are never committed to a consumer; `--link` targets `<link-root>/loom/<channel>/...`
  and **is** committed.
- **Non-empty directory refusal (`L3`):** before creating any of the 8 symlinks,
  `--link` checks whether the destination already exists as a real directory
  containing any file Loom does not ship (see [Repo-Owned Files Inside Managed
  Directories](#repo-owned-files-inside-managed-directories-and-loomresync-ignore-refusal-l3)
  below). If any non-Loom file is present, `--link` refuses, writes nothing,
  and names every offending file.

### Single-file payload surfaces outside the 8 linked directories

In copy mode, `loom-daemon init` and `resync-installed.sh` also copy a small set
of standalone payload files outside those 8 directories. To preserve `L3` (no
per-file symlinks, no per-release payload copies in a linked consumer), linked
mode handles each one explicitly:

| Copy-mode path | Linked-mode disposition | Rationale |
|---|---|---|
| `.loom/CLAUDE.md`, `.loom/AGENTS.md` | **Not copied per release.** Consumer-independent copies live in `<channel>/CLAUDE.md` and `<channel>/AGENTS.md` (#16398); root `CLAUDE.md` and `AGENTS.md` carry the version-independent Loom pointer block (`L8`). | Eliminates per-release resync diffs on `.loom/` top-level files while `.loom/` stays a real directory for consumer config and runtime state. |
| `.loom/pricing.json` | **Omitted in consumer.** Lives at `<channel>/pricing.json`; `loom-daemon` is installed as one unit with the version tree, so its compiled-in rate card matches the active release. | Avoids per-release consumer diffs for rate-card updates. |
| `.loom/README.md`, `.loom/credentials.md.example`, `.claude/README.md`, `.github/CONFIGURATION.md` | **Omitted in consumer.** Reference docs live under the linked `.loom/docs/` directory. | Static documentation already served via `.loom/docs`. |
| `.loom/biome.jsonc`, `.claude/biome.jsonc` | **Omitted in consumer** (or written once at link time if a consumer opts in; never resynced). | Existed in copy mode to shield copied Loom payload files from repo-wide Biome runs; linked consumers have no copied payload under `.loom/` or `.claude/commands/loom/`. |

When switching an existing consumer from copy mode to linked mode (`L7`),
`install.sh --link` removes the old copy-mode copies of these payload files
(after ownership checks confirm they are unmodified Loom files, never deleting
consumer-owned files) so no copy/linked hybrid remains.

### Consumer-owned set (`L8`)

Everything below stays in the consumer repository, outside all 8 linked
directories. None of these files may embed a Loom version string or install
date.

1. **Tracked consumer configuration and extension directories:**
   - `.loom/config.json` — repo-level Loom configuration (merged at link time, never overwritten on upgrades).
   - `.loom/config/` — consumer-editable config directory (e.g., `skill-routes.json`, install-time only).
   - `.loom/accounts.json` — optional per-repo token-pool profile allowlist.
   - `.loom/credentials.md` — optional task-credential name inventory (names only, no secret values).
   - `.loom/secret-scan-allow` — optional repo secret-scan allowlist.
   - `.loom/install-metadata.json` — linked-mode metadata (schema below, `L5`).
   - `.loom-project/` — tracked consumer extension tier:
     - `.loom-project/project.json` — project-tier config overrides.
     - `.loom-project/hooks/` — repo-owned hook scripts moved out of `.loom/hooks/` (#16396): `post-worktree.sh`, rendered `guard-readonly-dirs.sh`, and any custom repo hooks.
     - `.loom-project/roles/` — repo-owned custom roles (`<name>.md` and optional `<name>.json`), resolved ahead of `.loom/roles/` (#16396).
2. **Tracked merged / co-owned scaffolding files (written or merged at link time, never version-stamped):**
   - `.claude/settings.json` — merged hook wiring carrying version-independent, fail-closed launcher commands (`L6`, #16394).
   - `.claude/agents/loom-*.md` — 10 thin link-time subagent stubs (see [Agents Decision](#decision-record-claudeagentsloom-md) below). Non-`loom-*` files in `.claude/agents/` remain strictly consumer-owned.
   - `CLAUDE.md` and `AGENTS.md` — consumer root guides containing Loom's marker-delimited pointer blocks (`<!-- BEGIN/END LOOM ORCHESTRATION -->` and `<!-- BEGIN/END LOOM ORCHESTRATION (AGENTS) -->`).
   - `.gitignore` — consumer ignore file containing Loom's marker-delimited ephemeral block (`# >>> loom-managed (do not edit) >>>`).
   - `.github/labels.yml` — consumer label registry containing Loom's marker-delimited label block (`# BEGIN/END LOOM LABELS`).
   - `.gitattributes` — optional; `merge=ours` for `install-metadata.json` is harmless if present, though linked consumers no longer generate per-release stamp churn.
   - `.github/workflows/` — CI workflows cannot be symlinks (`L8`). Loom installs none by default; any opt-in workflow uses a short caller invoking a reusable workflow at a moving channel ref.
   - `.github/ISSUE_TEMPLATE/`, `.githooks/pre-commit`, `.codex/config.toml`, `package.json` stub — install-time scaffolding when present; consumer-owned once installed.
3. **Untracked / gitignored runtime and host-local state (never under `<link-root>`, `L4` / `L8`):**
   - `.loom-local/` — host-local config overlay (gitignored).
   - `.loom/logs/` — hook error logs, guard decision logs (#16394), sweep/daemon logs.
   - `.loom/worktrees/` — default issue worktree root (or `LOOM_WORKTREE_ROOT` / `worktree.root`).
   - `.loom/state/`, `.loom/sweep-checkpoint/`, `.loom/sweep-run/`, `.loom/exit-codes/`, `.loom/stats/`, `.loom/gh-config/`, `.loom/account-health.json`, `.loom/manifest.json` — ephemeral runtime state.

---

## `layout_version` and Tracked Metadata (`L5`)

### `layout_version` contract

`layout_version` is a monotonically increasing positive integer, starting at
**`1`**.

- **Host side (`L1`):** `<link-root>/loom/versions/<version>/layout_version`
  contains the integer as plain text (`1\n`).
- **Consumer side (`L5`):** `.loom/install-metadata.json` records
  `"layout_version": 1`.
- **When `layout_version` MUST bump:**
  - Adding, removing, or renaming any of the committed directory symlinks.
  - Changing the subdirectory path inside `<channel>/` that a consumer link targets.
  - Changing the `.claude/settings.json` hook-launcher contract in a way that
    requires consumers to re-wire merged entries.
  - Adding or removing a role in `.claude/agents/loom-*.md` (or retiring the
    project-level stubs in a future layout).
- **When `layout_version` MUST NOT bump:**
  - Any release that adds, modifies, renames, or removes files *inside* the 8
    linked directories (`scripts/`, `roles/`, `docs/`, `runtimes/`, `bin/`,
    `hooks/`, `commands/loom/`, `skills/`).
  - Updating `loom-daemon`, `CLAUDE.md`, `AGENTS.md`, or `pricing.json` in the
    host version tree.

### Linked-mode `.loom/install-metadata.json` schema (`L5`)

`.loom/install-metadata.json` remains at `.loom/install-metadata.json` because
`.loom/` itself is a real consumer-owned directory outside every linked surface.
In linked mode it records:

```json
{
  "mode": "linked",
  "link_root": "/opt/2amlogic",
  "channel": "stable",
  "layout_version": 1,
  "min_version": "0.21.0",
  "links": [
    ".loom/scripts",
    ".loom/roles",
    ".loom/docs",
    ".loom/runtimes",
    ".loom/bin",
    ".loom/hooks",
    ".claude/commands/loom",
    ".agents/skills/loom"
  ],
  "installed_links": [
    {"path": ".loom/scripts", "target": "/opt/2amlogic/loom/stable/scripts"},
    {"path": ".claude/commands/loom", "target": "/opt/2amlogic/loom/stable/commands/loom"}
  ]
}
```

| Field | Type | Meaning |
|---|---|---|
| `mode` | string (`"linked"`) | Authoritative discriminator for linked install mode. |
| `link_root` | string | Absolute link root the symlinks were created for (default `"/opt/2amlogic"`). |
| `channel` | string | Host channel name the symlinks traverse (`"stable"` or `"canary"`). |
| `layout_version` | integer | Consumer's symlink layout version (`1` for this spec). |
| `min_version` | string | Oldest host Loom version known to work with this consumer's layout and merged wiring (`L5`, `L6`). |
| `links` | string[] | Exact list of committed payload directory symlinks owned by Loom in this consumer; consumed by fleet-sync, `workspace_hold`, `resync-installed.sh` and the installers (#16391, #16392, #16399). |
| `installed_links` | object[] | The same links as `{"path", "target"}` pairs, each `target` the symlink's literal `readlink` string: the record the shell tools read (#16391). `verify-install.sh` checks it, and `uninstall-loom.sh` and the installer's stale sweep unlink by it. Written beside `links` since #16399, so neither reader needs the other's shape. |

**Forbidden fields in linked mode (`L5`):** linked-mode `install-metadata.json`
**MUST NOT** contain `loom_version`, `loom_commit`, `install_date`,
`last_resync`, `requires_daemon`, or `installed_files`. The active version is
always read from `<link_root>/loom/<channel>/VERSION`, and no C6 sidecar
(`.loom/loom-source-path`) is written.

### Single linked-consumer predicate (for #16390, #16391, #16392)

One predicate classifies a workspace:

- **Linked consumer:** `.loom/install-metadata.json` exists, parses as JSON,
  and has `"mode" == "linked"`.
- **Copy consumer:** `.loom/install-metadata.json` is absent, omits `"mode"`,
  or has `"mode" == "copy"`. Existing copy-mode code paths (including `#11426`
  in-repo symlink resolution in `loom-daemon/src/init/payload/linked_roots.rs`)
  run completely unchanged.
- **Partially linked / drifted consumer:**
  - If `"mode" == "linked"` and any path in `links` is missing, dangling, a real
    directory instead of a symlink, or points outside `<link_root>/loom/<channel>/`,
    `verify-install.sh` (#16391) fails naming the offending path, and fleet-sync
    (#16392) refuses to push a copy-mode resync commit (reporting a broken
    linked install instead of overwriting).
  - If `"mode"` is copy/absent and a managed directory is a symlink pointing
    outside the repo, `sync_managed_dir` and `resync-installed.sh` (#16390)
    skip it without writing through the symlink, and `linked_roots::locate`
    keeps its existing `Unreachable` safeguard.

---

## Decision Record: `.claude/agents/loom-*.md`

### Context

Loom ships **10** subagent definition files under `defaults/.claude/agents/`
(verified on `c8263ab50`, 2026-12-01): `loom-architect.md`, `loom-auditor.md`,
`loom-builder.md`, `loom-champion.md`, `loom-curator.md`, `loom-daemon.md`,
`loom-doctor.md`, `loom-guide.md`, `loom-hermit.md`, and `loom-judge.md`. Each
file is 19–32 lines (247 lines total): YAML frontmatter (`name`, `description`,
`tools`) followed by a short summary pointing the subagent to
`.loom/roles/<role>.md`.

Claude Code scans `.claude/agents/*.md` as flat files inside `.claude/agents/`,
and `.claude/agents/` is a **shared directory** where consumer repos may commit
their own non-Loom subagent definitions. It therefore cannot be replaced with a
single directory symlink (`L3`: "A link MUST NOT replace a directory that holds
anything the tool did not ship").

### Decision: **Stay copied** (thin link-time stubs, refreshed only on `layout_version` bump)

In `layout_version: 1`, `.claude/agents/loom-*.md` **stay regular files**
written at `--link` time (copied from `<link-root>/loom/<channel>/agents/`),
**not** per-file symlinks and **not** refreshed by fleet-sync on normal
releases.

### Rationale and evidence

1. **Complies with `L3`:** `L3` explicitly specifies directory symlinks and
   forbids per-file symlinks. The 8 directory links above remain the complete
   symlink surface (`layout_version: 1`).
2. **Protects consumer-owned agents:** `.claude/agents/` remains a normal
   directory, so consumer-authored agents (`.claude/agents/<custom>.md`)
   coexist with zero risk of clobbering or ownership confusion.
3. **Behavioral logic is already live-linked:** every `loom-<role>.md` file is
   a thin wrapper (~25 lines) delegating the actual role specification to
   `.loom/roles/<role>.md`, which *is* behind the `.loom/roles` directory
   symlink. Adding/removing roles or changing `tools:` frontmatter is rare (in
   the 60 days preceding 2026-12-01 there were zero role adds/removes and zero
   `tools:` changes) and naturally coincides with a `layout_version` bump. The
   drift that does occur is behavioral-prose edits to the stub bodies; see the
   authoring invariant below.
4. **Zero per-release fleet-sync churn:** because fleet-sync skips linked
   consumers whose `layout_version` matches (#16392), keeping these 10 stubs as
   link-time files produces no per-release resync PRs.
5. **No new `$HOME` prerequisite:** works in fresh clones and containers that
   mount `<link-root>` without requiring `provision-skills.sh` to pre-populate
   `~/.claude/agents/`.

**Authoring invariant:** keep behavioral rules, workflow changes, and CLI
conventions in `defaults/roles/<role>.md` (live-linked), not in
`defaults/.claude/agents/loom-*.md`. Over the 60 days preceding 2026-12-01
(measured at base `c8263ab50`), 10 commits edited behavioral prose in the
bodies of `defaults/.claude/agents/` stubs (for example the `gh pr checks` →
`loom-daemon forge wait-checks` CLI convention change in `loom-judge.md`,
Champion's merge-safety criteria list, and the re-key onto the
`loom:important` / `loom:very-important` labels). None of them added or
removed a role or changed `tools:`. Under linked mode, edits to those stubs do
not reach linked consumers until a `layout_version` bump or explicit
`install.sh --link` re-run, so the drift class is behavioral-prose edits to the
stub bodies, roughly monthly or more often. Keeping the stubs strictly minimal
(`name`, `description`, `tools`, and pointer to `.loom/roles/<role>.md`)
eliminates that drift, which makes the invariant load-bearing.

**Current state:** the invariant is **not yet satisfied**. The shipped stubs
still carry criteria lists and CLI conventions in their bodies. Trimming them to
the minimal form is a prerequisite for #16396 and #16399; until then, linked
consumers can run stale stub prose after a release.

### Alternatives rejected

- **Per-file symlinks (`.claude/agents/loom-<role>.md -> <channel>/agents/loom-<role>.md`):**
  - Violates `L3` ("never per-file symlinks").
  - Still breaks on role addition or removal: adding a role requires a PR in
    every consumer, and removing or renaming a role leaves dangling committed
    symlinks in every consumer until a PR lands (**partial-link drift**).
  - Mixes committed symlinks with consumer-authored regular files inside one
    shared directory, complicating `verify-install.sh` and `uninstall-loom.sh`.
- **Omit project copies entirely, rely only on user-scope `~/.claude/agents/loom-*.md`:**
  - User-scope agent links already exist (`scripts/install/provision-skills.sh`,
    Epic #3835 Phase 4), so this is viable as a future **`layout_version: 2`**
    simplification once every supported host and container guarantees user-scope
    provisioning. Rejected for `layout_version: 1` because `L1`/`L3` should only
    require `<link-root>` on the machine, not additional per-user `$HOME`
    symlink provisioning.

---

## Repo-Owned Files Inside Managed Directories and `.loom/resync-ignore` Refusal (`L3`)

### Repo-owned files inside managed directories

In copy mode, consumers may hold repo-owned files inside Loom-managed
directories (`defaults/docs/repo-owned-files.md`):

- `.loom/hooks/post-worktree.sh` and the rendered `.loom/hooks/guard-readonly-dirs.sh`
- Custom roles under `.loom/roles/<custom>.md` (and `<custom>.json`)
- Project-local helper scripts under `.loom/scripts/`

A directory symlink cannot hold repo-owned files alongside shipped files.

- **Extension-point relocation (#16396):** `post-worktree.sh` and rendered
  `guard-readonly-dirs.sh` move to **`.loom-project/hooks/`**, and custom roles
  move to **`.loom-project/roles/`**. Resolution checks `.loom-project/` first
  and legacy `.loom/` second so copy-mode repos keep working and can migrate
  idempotently before switching to linked mode.
- **Directory-replacement refusal (`L3`):** when `install.sh --link` runs on a
  consumer, it inspects every target directory in the 8-link table. If any
  existing real directory contains files not shipped by Loom (whether pinned or
  unpinned — e.g. an unmigrated `.loom/hooks/post-worktree.sh`, an unmigrated
  custom role in `.loom/roles/designer.md`, or a custom helper in
  `.loom/scripts/local.sh`), `--link` **MUST refuse** before modifying anything,
  list every offending path, and direct the operator to move hooks to
  `.loom-project/hooks/`, custom roles to `.loom-project/roles/`, or custom
  scripts outside `.loom/scripts/`.

### Refuse-with-message rule for `.loom/resync-ignore` pins (`L3`)

A `.loom/resync-ignore` pin declares either a fork of a shipped Loom file or a
repo-owned file sitting inside a managed directory. Neither can exist inside a
linked directory pointing at an immutable shared host tree.

**Detection:** before creating any symlink or modifying any file,
`install.sh --link` (and `loom-daemon init --link`) parses
`<consumer>/.loom/resync-ignore` using the exact semantics of
`loom-daemon/src/init/repo_owned.rs::parse_resync_ignore` and
`defaults/scripts/resync-installed.sh::is_ignored` (strip `#` comments, trim
whitespace, drop blank lines).

**Refusal contract:** if **one or more active entries** remain:

1. **Fail before any write:** exit non-zero without creating symlinks, deleting
   files, or updating `.loom/install-metadata.json`.
2. **Name the file and every active pin:** print `.loom/resync-ignore` and list
   every active pinned path, one per line.
3. **Explain why:** state that linked mode replaces managed directories with
   symlinks to a shared read-only host install, so per-file pins/forks cannot
   be held inside them.
4. **Print the three concrete resolutions:**
   - **Move repo-owned extensions** (e.g., `hooks/post-worktree.sh`, custom
     roles, local scripts) to `.loom-project/hooks/`, `.loom-project/roles/`,
     or a repo-owned directory, then remove those entries from
     `.loom/resync-ignore` (and `.loom/resync-pin-base` if present).
   - **Replace behavioral forks of shipped Loom files** with Loom's runtime
     configuration tiers (`.loom/config.json`, `.loom-project/project.json`,
     `.loom-local/local.json`) or upstream the change to `2AMLogic/loom`, then
     remove the pin.
   - **Stay on copy mode** (the default) if this repository requires a
     permanent fork of a shipped Loom file.

**Edge cases:**

- **Absent, empty, or comment-only `.loom/resync-ignore`:** zero active pins —
  allowed without refusal.
- **`.loom/resync-pin-base` sidecar:** if `.loom/resync-ignore` has zero active
  entries and `.loom/resync-pin-base` still has entries, emit a warning that
  the orphaned pin-base sidecar can be removed; do not treat it as an active
  pin.

---

## Runtime, Fail-Closed, and Lifecycle Invariants (`L4`, `L6`, `L7`)

### Consumer-independent runtime (`L4`)

- **Repo-root resolution (#16397):** shipped scripts and hooks resolve the
  consumer root from `LOOM_PROJECT_ROOT`, then `git rev-parse --show-toplevel`
  from cwd — never by walking up from `$SCRIPT_DIR`, `BASH_SOURCE`, or
  `realpath "$0"` (which resolve into `<link-root>/loom/versions/<version>/`).
  `$SCRIPT_DIR` is used strictly to locate sibling payload files inside the
  version tree.
- **No writes under `<link-root>` (#16394):** all hook error logs and guard
  decision logs write to `${LOOM_PROJECT_ROOT}/.loom/logs` (or consumer
  git-root `.loom/logs`), never `${SCRIPT_DIR}/../logs`. After any Builder,
  Judge, or Doctor run, `find <link-root> -newer <marker>` is empty.

### Role-surface qualification (closeout of parent #16387, 2026-12-08)

Parent #16387's criteria 2 and 5 asked for a Builder, Judge and Doctor
session run in a disposable linked consumer, with the host tree compared
before and after. Per the operator ruling of 2026-12-08 that evidence is a
hermetic committed test, not live attended sessions: those need cross-repo
forge access and cannot repeat in CI. The test is section 2 of
`tests/install/test-linked-install.sh` (`role_run builder`, `judge` and
`doctor`), which builds the layout from `defaults/` with no binary:

- **Builder:** the PreToolUse guards; `worktree.sh <N>` creating the issue
  worktree under `<consumer>/.loom/worktrees/`, registered in the consumer's
  repository, with every root it hands `loom-daemon` being the consumer's;
  `check-main-clean.sh` and `check-guards-installed.sh`.
- **Judge:** the guards, including the `gh pr merge` deny.
- **Doctor:** `verify-install.sh verify` and the `resync-installed.sh` offer.

Two fixture facts keep it hermetic. The consumer's `origin` is a local bare
repository, which no forge check treats as a forge. The `loom-daemon` that
`worktree.sh` delegates to records its arguments and refuses each call as a
daemon too old for the subcommand would, so every call site takes its
documented fail-open path and no lease or claim reaches a forge.

Around the three runs the suite asserts both halves of criterion 5 on a
writable host tree: `tar --sort=name --format=gnu -cf - -C "<link-root>" . |
sha256sum` is identical before and after (where GNU tar is present; a
portable per-file fingerprint runs everywhere), and `find "<link-root>"
-newer <stamp>` is empty for a stamp kept outside the root.

Verified against `3390c094b` with the closing PR's suite change applied:
`bash tests/install/test-linked-install.sh` reports `169 passed, 0 failed`.
A `worktree.sh` that derived its root from the script's physical location
fails 12 of those checks: every one that the link root was left unwritten,
and every one about where the worktree went.

### Fail closed (`L6`)

- **Dangling `.loom/hooks` link (#16394):** the project-level hook wiring in
  `.claude/settings.json` (`loom-daemon/src/init/hook_wiring.rs`,
  `scripts/install/provision-hooks.sh`, and `defaults/hooks/hook-wiring.sh`)
  distinguishes "not a Loom repo" (neither `-d` nor `-L` on `.loom/hooks` →
  silent exit 0) from "dangling `.loom/hooks` symlink" (`-L` and `! -d` →
  `PreToolUse` deny naming the missing `readlink` target and host-install
  remediation). Wiring invokes `hook-wiring.sh` via the stable path
  `$W/.loom/hooks/hook-wiring.sh` (version-independent; never names a version
  number).
- **`min_version` gate (`L6`):** at session start and daemon workspace check,
  compare `<link_root>/loom/<channel>/VERSION` against `min_version` in
  `.loom/install-metadata.json`. If the host version is older (or `VERSION` is
  unreadable), stop with a clear message naming the channel, installed host
  version, and required `min_version`. Not yet enforced: the installer records
  `min_version` (#16399), and no session or workspace check reads it yet.
- **Hosted CI runners:** hosted CI runners do not mount `<link-root>`.
  Non-safety surfaces (`.loom/docs`, `.claude/commands/loom`,
  `.agents/skills/loom`) dangle harmlessly unless a CI job walks symlinks
  (`find -L`, archive steps); any CI job that invokes Loom installs the host
  tree first.

### Resync, fleet-sync, uninstall, and mode switching (`L7`)

- **No writes through symlinks (#16390):** `sync_managed_dir`
  (`loom-daemon/src/init/mod.rs`) and `defaults/scripts/resync-installed.sh`
  detect a symlinked managed directory and skip it without cleaning, copying,
  or renaming into it.
- **`resync-installed.sh` in linked mode (`L7`):**
  - When consumer `layout_version` == `<link_root>/loom/<channel>/layout_version`:
    print `linked: nothing to refresh` and exit `0`, writing nothing.
  - When `layout_version` differs: print both versions and instruct the operator
    to run `install.sh --link`, then exit `2`, writing nothing.
- **Fleet-sync and workspace hold (#16392):**
  - When a linked consumer's `layout_version` matches the host channel's
    `layout_version`, `loom-daemon/src/fleet_sync/workspace_resync.rs` produces
    no diff and no resync commit, and `loom-daemon/src/workspace_hold.rs`
    raises no W3/W4 hold as host versions advance.
- **Uninstall, stale sweep, and verify (#16391):**
  - `scripts/uninstall-loom.sh` and `scripts/install-loom.sh`'s stale-file
    sweep never follow a managed-directory symlink or delete anything under
    `<link-root>`; in linked mode they remove only the symlinks listed in
    `links`, Loom's merged-file entries, and `.loom/install-metadata.json`.
  - `defaults/scripts/verify-install.sh` checks each path in `links` with
    `[[ -L ]]` and validates its `readlink` target against
    `<link_root>/loom/<channel>/...` (failing on dangling or mispointed links).
- **Switching modes (`L7`, #16399):**
  - Copy → linked: run `install.sh --link` (enforces pin refusal and non-Loom
    file refusal, removes old Loom-owned copies, creates the 8 links, writes
    linked-mode `install-metadata.json`).
  - Linked → copy: run `install.sh` in default copy mode (removes the 8 links
    without touching `<link-root>`, copies payload, writes copy-mode
    `install-metadata.json`). Neither transition leaves a mix of copied and
    linked payload behind. A bare `loom-daemon init` needs `--force` for this
    switch and refuses without it, naming the links it would remove: the
    installers pass `--force` on a reinstall, while an incidental `init`
    (`workspace add`'s auto-init, a repair on a host without the link root)
    must never switch a consumer's mode.

---

## Conformance Mapping (`L1`–`L8`) and Implementation Phases

Every requirement in `2AMLogic/repo#879` maps to concrete child issues under
parent #16387:

| Req | Requirement summary (`repo#879`) | Loom design decision | Implementing issues |
|---|---|---|---|
| **L1** | Immutable host version tree at `<link-root>/loom/versions/<version>/` (default `/opt/2amlogic`), `VERSION` + `layout_version`, no `sudo`, `--dry-run` | Version tree includes `libexec/loom-daemon` installed as one unit with payload; no consumer-rendered files | #16389, #16398, #16399 |
| **L2** | Atomic `stable`/`canary` channel symlinks (`rename(2)`), `--activate`, `--list`, `--prune`, rollback = re-activate | Channel move activates matching `loom-daemon` + scripts as one unit | #16389, #16399 |
| **L3** | Fixed set of committed directory symlinks, no per-file links, refuse non-Loom files & pins, distinct from `--dev` | 8 directory symlinks for `layout_version: 1`; `.claude/agents/loom-*.md` stays copied (10 thin link-time stubs); `.loom/resync-ignore` refusal rule | #16389, #16396, #16399 |
| **L4** | Consumer-independent payload; resolve consumer from env/cwd, never script location; no runtime writes under link root | Drop `{{INSTALL_DATE}}`/link-rebase (#16398); `LOOM_PROJECT_ROOT` → cwd git root (#16397); hook logs in `<consumer>/.loom/logs/` (#16394) | #16394, #16397, #16398 |
| **L5** | Tracked metadata outside linked dirs (`mode`, `link_root`, `channel`, `layout_version`, `min_version`), no version/commit, no C6 sidecar | `.loom/install-metadata.json` carries `mode: "linked"`, `link_root`, `channel`, `layout_version: 1`, `min_version`, `links`; omits copy-mode stamps | #16389, #16391, #16392, #16399 |
| **L6** | Fail-closed hook wiring on dangling links; version-independent wiring; `min_version` check at session start | `.claude/settings.json` + `hook-wiring.sh` deny on `[ -L "$W/.loom/hooks" ] && ! [ -d "$W/.loom/hooks" ]` naming `readlink` target; session/daemon `min_version` gate | #16392, #16394, #16399 |
| **L7** | `resync-installed.sh` exits `0` (match) / `2` (layout mismatch) writing nothing; uninstall never touches link root; clean mode switching | Symlink-safe init/resync (#16390); link-safe uninstall/verify (#16391); linked-aware fleet-sync/hold (#16392); clean copy↔linked switch (#16399) | #16390, #16391, #16392, #16399 |
| **L8** | Document consumer-owned files (merged files, config, runtime output, CI callers); no version strings in merged files | `.loom/config*`, `.loom-project/{hooks,roles}/`, `.loom-local/`, `.loom/logs/`, `.loom/worktrees/`, merged files, and `.claude/agents/loom-*.md` stubs documented above | #16389, #16396, #16399 |

### Verified codebase anchors (as of `c8263ab50`, 2026-12-01)

For downstream builders referencing parent #16387's survey, the verified paths
on `origin/main` are:

- `loom-daemon/src/init/mod.rs` — `sync_managed_dir`, `install_payload_files`
- `loom-daemon/src/init/repo_owned.rs` — `OwnershipBoundary`, `parse_resync_ignore`
- `loom-daemon/src/init/hook_wiring.rs` & `scripts/install/provision-hooks.sh` — project-level fail-closed launcher
- `loom-daemon/src/init/payload/linked_roots.rs` — `RootPath::{Direct, InRepo, Unreachable}` (cited as `payload/linked_roots.rs` in #16387)
- `loom-daemon/src/init/payload/surfaces.rs` — `EXTRA_SURFACES` and `INSTALL_TIME_ONLY`
- `loom-daemon/src/workspace_hold.rs` — W3/W4 dispatch hold (verified at crate root, not under `fleet_sync/`)
- `loom-daemon/src/fleet_sync/workspace_resync.rs` — auto-resync pass
- `loom-daemon/src/hooks_home.rs` — existing versioned hooks unpack for copy-mode hosts
- `defaults/scripts/resync-installed.sh` & `defaults/scripts/verify-install.sh` — shell resync and install verifier
- `scripts/install-loom.sh` & `scripts/uninstall-loom.sh` — shell installer, stale sweep, and uninstaller
