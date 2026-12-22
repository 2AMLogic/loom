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
| `config.json` | no | Per-checkout guard configuration, if any |
| `logs/` | no | Per-checkout hook logs |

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
Skills in `.claude/skills/repo/` (ignored by git). That directory could hold
per-checkout state: `config.json` and `logs/`.

Pulling the commit that adds the links **replaces that directory with the
symlink and deletes its contents** — git treats ignored files as expendable and
keeps no copy. To keep the state, move it out *before* pulling. Start from a
checkout with no uncommitted changes to tracked files (commit them, or put them
on a branch, first): the steps below assume `git status` shows nothing modified.

**By hand** — stops instead of overwriting anything already in `.repo/`:

```bash
git diff --quiet && git diff --cached --quiet || { echo "commit or branch your changes first"; exit 1; }
mkdir -p .repo
if [ -f .claude/skills/repo/config.json ]; then
  [ -e .repo/config.json ] && { echo ".repo/config.json exists: merge the two by hand"; exit 1; }
  mv .claude/skills/repo/config.json .repo/config.json
fi
if [ -d .claude/skills/repo/logs ]; then
  [ -e .repo/logs ] && { echo ".repo/logs exists: merge the two by hand"; exit 1; }
  mv .claude/skills/repo/logs .repo/logs
fi
```

**With the installer** — it moves `config.json` and `logs/` to `.repo/` and
refuses on a conflicting config or differing log entries, but it also edits
`CLAUDE.md` and `.claude/settings.json` and writes `.repo/install-metadata.json`,
all of which the pull brings in tracked form:

```bash
git diff --quiet && git diff --cached --quiet || { echo "commit or branch your changes first"; exit 1; }
/path/to/2AMLogic/repo/install.sh --link --no-codex -y .
git diff -- CLAUDE.md .claude/settings.json   # only the installer's edits, since the tree was clean
git checkout -- CLAUDE.md .claude/settings.json
rm -f .repo/install-metadata.json
```

Then pull. The `git checkout --` is safe only because the first line proved
those files had no edits of yours; never run it without that check, since it
discards every unstaged change in both files.

A checkout with neither `config.json` nor `logs/` loses nothing. Linked worktrees created by Loom
never had a copy install (the directory is ignored, so it is absent from a new
worktree) and need no step.

`--no-codex` is deliberate here: `.agents/skills` is a tracked symlink into
`defaults/`, the template Loom ships, so the Codex link must not be created.
