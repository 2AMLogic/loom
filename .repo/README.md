# `.repo/` — Repo Skills state for this repository

[Repo Skills](https://github.com/2AMLogic/repo) (`/repo:*`) is installed here in
**linked mode**: `.claude/commands/repo` and `.claude/skills/repo` are committed
symlinks into the `stable` channel of the machine's link root
(`/opt/2amlogic/repo/stable`). This directory holds what belongs to this
repository rather than to the shared payload.

| Path | Tracked | Purpose |
|---|---|---|
| `install-metadata.json` | yes | Linked-mode record: link root, channel, layout version, minimum version |
| `release-policy.md` | yes | Release policy read by `/repo:release` |
| `config.json` | no | Per-checkout configuration for the Repo Skills guard, if any; not read by the guard this repository runs (below) |
| `logs/` | no | Per-checkout hook logs |

## Which command guard runs here

Not the one in the linked payload. `.loom/config.json` sets
`guards.genericGuard: "vendored"`, so Loom's dispatcher keeps running
`.loom/hooks/guard-destructive-generic.sh`, configured by `.loom/config.json`.
See "Which generic guard is authoritative" in `defaults/docs/guard-hooks.md`.

## What a machine needs

A `stable` channel at or above `min_version` in `install-metadata.json`:

```bash
# from a clone of 2AMLogic/repo, once per machine
./install.sh --host --root /opt/2amlogic --channel stable
```

The `SessionStart` hooks in `.claude/settings.json` run the channel's dispatcher.
With no channel, or one older than `min_version`, the hook exits 2 and prints
the version error with the command above, and the Repo Skills handoff is
skipped. **The session itself still starts**: Claude Code records the failed
hook and carries on. Nothing here refuses a whole session; that would need
enforcement at session launch.

## Migrating a checkout that had a copy install

Before the linked install was committed, some checkouts carried a copy of Repo
Skills in `.claude/commands/repo/` and `.claude/skills/repo/` (both ignored by
git). Those directories can hold things that exist nowhere else: the guard's
`config.json`, hook `logs/`, a `resync-ignore` pin list, and any command or
skill file edited in place.

Pulling the commit that adds the links **replaces both directories with
symlinks and deletes their contents** — git treats ignored files as expendable
and keeps no copy. So before pulling, copy both directories somewhere outside
the checkout. This keeps everything, whatever it is, and changes nothing in the
checkout:

```bash
set -eu
root="$(git rev-parse --show-toplevel)"     # works from any subdirectory; stops here outside a checkout
backup="${XDG_STATE_HOME:-$HOME/.local/state}/repo-skills-copy-backup/$(basename "$root")-$(date +%Y%m%d%H%M%S)"
mkdir -p "$backup"
saved=0
for d in .claude/commands/repo .claude/skills/repo; do
  if [ -d "$root/$d" ] && [ ! -L "$root/$d" ]; then
    mkdir -p "$backup/$(dirname "$d")"
    cp -Rp "$root/$d" "$backup/$d"
    diff -r "$root/$d" "$backup/$d" >/dev/null
    saved=$((saved + 1))
  fi
done
if [ "$saved" -eq 0 ]; then
  rmdir "$backup"
  echo "no copy install in $root: nothing to save"
else
  echo "saved $saved copy-install director$([ "$saved" -eq 1 ] && echo y || echo ies) from $root to $backup"
fi
```

The block finds the checkout root itself, so it can be run from any directory
inside the checkout. `set -e` stops it at the first failure, including a failed
copy or a copy that does not compare equal, so do not pull unless it printed
one of the two final lines. Read that line: it says how many directories were
saved, or that there was no copy install to save. A directory that is already a
symlink is skipped, because that checkout is already linked.

Then pull, and bring back what you still want from the backup:

- `config.json` -> `.repo/config.json` and `logs/` -> `.repo/logs/`. If either
  already exists in `.repo/`, merge by hand; do not overwrite. A guard setting
  you still want in this repository belongs under `guards` in
  `.loom/config.json` instead.
- Edited commands or skills, and the pins that protected them, have no place in
  a linked install: the links point at a payload shared by every linked
  repository on the machine, so do not edit files through them. Keep the
  backup and carry the change upstream to 2AMLogic/repo, or keep your version
  under a different command name.

Delete the backup when nothing in it is still needed.

Do not use Repo Skills' `install.sh --link` as the migration step here. It
migrates `config.json` and `logs/` and refuses on pins or conflicts, but it also
rewrites `CLAUDE.md` and `.claude/settings.json`, which the pull brings in
tracked form.

A new linked worktree has no copy install, because the directories are ignored.
One may have been installed there later, though, and `git status` does not show
it. Run the block above in every checkout and worktree created before the links
were committed: it reports "nothing to save" where there is none.

`--no-codex` is deliberate here: `.agents/skills` is a tracked symlink into
`defaults/`, the template Loom ships, so the Codex link must not be created.
