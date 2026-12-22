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

The `SessionStart` hooks in `.claude/settings.json` run the channel's dispatcher
and **fail closed**: with no channel, or one older than `min_version`, a session
in this repository does not start and the message names the command above.

## Migrating a checkout that had a copy install

Before the linked install was committed, some checkouts carried a copy of Repo
Skills in `.claude/skills/repo/` (ignored by git). That directory could hold
per-checkout state: `config.json` and `logs/`.

Pulling the commit that adds the links **replaces that directory with the
symlink and deletes its contents** — git treats ignored files as expendable and
keeps no copy. To keep the state, do one of these *before* pulling:

```bash
# Preferred: let the installer migrate (moves config.json and logs/ to .repo/)
/path/to/2AMLogic/repo/install.sh --link --no-codex -y .
git checkout -- CLAUDE.md .claude/settings.json   # the pull brings the tracked versions
rm -f .repo/install-metadata.json                 # likewise

# Or by hand
mkdir -p .repo
[ -f .claude/skills/repo/config.json ] && mv .claude/skills/repo/config.json .repo/config.json
[ -d .claude/skills/repo/logs ] && mv .claude/skills/repo/logs .repo/logs
```

A checkout with neither file loses nothing. Linked worktrees created by Loom
never had a copy install (the directory is ignored, so it is absent from a new
worktree) and need no step.

`--no-codex` is deliberate here: `.agents/skills` is a tracked symlink into
`defaults/`, the template Loom ships, so the Codex link must not be created.
