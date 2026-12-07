//! Project-level hook wiring for `.claude/settings.json` (#13793).
//!
//! The daemon resync used to write only payload files, so a hook script that
//! landed under `.loom/hooks/` stayed unwired in every fleet repo until an
//! operator ran `resync-installed.sh`. This module owns the same
//! `(event, matcher, script, timeout_s)` table as
//! `scripts/install/provision-hooks.sh` (a drift test compares the two) and
//! adds the missing entries additively.
//!
//! Rules, identical to `ensure_project_hook_wiring`:
//! * only a hook whose script exists under `.loom/hooks/` counts;
//! * "wired" means some command under the same event contains
//!   `.loom/hooks/<name>` (and is not the machine-level `defaults/hooks/`
//!   wrapper). A Repo Skills `.claude/skills/repo/hooks/…` path never matches;
//! * a missing entry is appended in the launcher form ([`project_command`]),
//!   the shape every Loom hook entry routes through
//!   (`defaults/hooks/hook-wiring.sh`, #7761). Until #15741 this module wrote
//!   the bare `"${CLAUDE_PROJECT_DIR}/.loom/hooks/<name>"` instead, which runs
//!   the script and nothing else — no broken-install signal, and no deny when
//!   a PreToolUse guard is missing. Nothing is removed or reordered;
//! * an entry an earlier Loom writer left in that bare form (quoted, or
//!   unquoted before #6544) is upgraded to the launcher form in place (#15741),
//!   and so are the earlier launcher generations: pre-#16394 (whose workspace
//!   gate let a dangling `.loom/hooks` symlink through to a silent allow,
//!   #16394) and #16394..#16679 (whose Git lookup ran in the hook's cwd
//!   instead of anchoring to `CLAUDE_PROJECT_DIR`, #16679). Only those exact
//!   commands are Loom's: a hand-written variant that merely references the
//!   same script — or edits a launcher by one byte — is never touched;
//! * a timeout-bearing hook converges a Loom-authored entry to the table's
//!   `timeout_s` in place (#13959) instead of leaving pre-timeout wiring
//!   unbounded;
//! * a file that is not a JSON object, or whose `hooks` shape is unexpected,
//!   is left untouched and reported.
//!
//! The table and the launcher text are also a *declaration* a daemon can read
//! back from another release ([`Wiring::parse`]): the resync waiver proves a
//! consumer's `.claude/settings.json` against what the release it installs
//! writes, which the daemon landing the PR may be too old to know (#16951).

use std::sync::OnceLock;

use serde_json::{json, Map, Value};

/// `(event, matcher, script, timeout_s)`; mirrors
/// `_PHOOK_TYPES/_MATCHERS/_NAMES/_TIMEOUTS`. `timeout_s` is the Claude Code
/// hook `timeout` (#13959): the seconds after which the client kills a hung
/// hook instead of letting it stall session start. `None` emits no field.
/// Only the SessionStart gh front carries one today: its worst measured step
/// is ~0.1 s (`gh-shim session-env`), the unresolved worst case (a binary
/// lookup that falls through to `cargo metadata`, a cold binary start under
/// load) is seconds, and the reported stall was 30–50 s — 10 s bounds the
/// pathology with two orders of magnitude of headroom over anything healthy.
/// The hook is fail-open and stdout-silent, so a killed run costs only the
/// PATH line, the same degradation as any other resolution failure.
pub(crate) const HOOKS: &[(&str, &str, &str, Option<u64>)] = &[
    ("PreToolUse", "Bash", "guard-destructive.sh", None),
    ("PreToolUse", "Bash", "guard-loom-workflow.sh", None),
    ("PreToolUse", "Edit|Write", "guard-worktree-paths.sh", None),
    ("PreToolUse", "mcp__loom__.*", "guard-mcp-tools.sh", None),
    ("UserPromptSubmit", "", "skill-router.sh", None),
    ("UserPromptSubmit", "", "methodology-inject.sh", None),
    ("Stop", "", "guard-background-subagents.sh", None),
    ("SessionStart", "", "gh-front-env.sh", Some(10)),
    ("PreToolUse", "*", "roll-pause.sh", None),
    ("PostToolUse", "*", "roll-pause.sh", None),
    ("PostToolUseFailure", "*", "roll-pause.sh", None),
    ("Stop", "", "guard-uncommitted-work.sh", None),
    ("SubagentStop", "", "guard-uncommitted-work.sh", None),
];

/// The result of [`wire`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Wired {
    /// Every present hook is already wired.
    Unchanged,
    /// The new file text.
    Changed(String),
    /// Left as is: why.
    Unusable(String),
}

/// PreToolUse hooks that are not guards: a missing copy must allow. Only
/// `roll-pause.sh` (#10830), which parks a tool call for a roll and is wired
/// match-all — failing closed there would block every tool call in the
/// checkout. Mirrors `_PHOOK_FAILOPEN` in `scripts/install/provision-hooks.sh`.
const FAIL_OPEN: &[&str] = &["roll-pause.sh"];

/// The `bash -c '...'` body of a project hook command ([`project_command`]).
/// The caller single-quotes it, so it carries no single quote of its own — that
/// is what lets it survive JSON round-tripping. Every `$` is expanded by the
/// hook's own shell at hook time, never here. `@EVENT@`, `@NAME@` and `@DENY@`
/// are filled in by [`project_command`].
///
/// The ladder, in order (`defaults/hooks/hook-wiring.sh`, whose fallback this
/// carries inline for a host whose `.loom/hooks/` lags the launcher):
/// 1. `$P` is `CLAUDE_PROJECT_DIR` when set, else the cwd; `$W` is the
///    worktree-aware main checkout resolved from inside `$P` (`git rev-parse
///    --git-common-dir`/..), else `$P` (#16679). `git rev-parse`'s output is
///    emptiness-tested BEFORE the `cd` (an empty substitution would make
///    `cd /..` succeed at `/`), and `CDPATH` is cleared in the subshell so a
///    relative `.git/..` never resolves against `CDPATH`.
/// 2. The launcher runs the hook when it is readable and owns everything from
///    there.
/// 3. Otherwise the hook runs inline: directly when executable, via `bash`
///    when merely readable, so a lost `+x` bit costs no coverage. Both pass
///    `LOOM_PROJECT_ROOT=$W`, so the hook's logs go to the consumer whatever
///    directory the hook itself was loaded from (#16394).
/// 4. A workspace with neither a `.loom/hooks/` directory nor a `.loom/hooks/`
///    symlink is not a Loom workspace: allow. A DANGLING symlink — `-L` but not
///    `-d`, a linked install whose target is gone — is NOT that case: it is a
///    workspace that expects guards and has none (#16394), so it falls through
///    to 5 with `$T` holding its `readlink -n` target for the stderr report and
///    `$J` the same, JSON-escaped for `\`, `"`, and all U+0001..U+001F control
///    characters with bash builtins only (no `jq`, no single quote), for the
///    decision (#16677). `readlink -n` prints the target and nothing else, so
///    `$T` carries it byte for byte; a plain `readlink` appends a newline of
///    its own, and stripping that drops the target's last byte on macOS, whose
///    `readlink(1)` appends none to a target that already ends in one (#16817).
/// 5. Otherwise the install is broken: say so on stderr, and [`DENY`] for a
///    PreToolUse guard.
const BODY: &str = r##"P=${CLAUDE_PROJECT_DIR:-$PWD}; R=$(CDPATH=; cd -- "$P" 2>/dev/null && D=$(git rev-parse --git-common-dir 2>/dev/null) && [ -n "$D" ] && cd -- "$D/.." 2>/dev/null && pwd); W=${R:-$P}; L=$W/.loom/hooks/hook-wiring.sh; [ -r "$L" ] && LOOM_PROJECT_ROOT=$W exec bash "$L" @EVENT@ @NAME@; G=$W/.loom/hooks/@NAME@; [ -x "$G" ] && LOOM_PROJECT_ROOT=$W exec "$G"; [ -r "$G" ] && LOOM_PROJECT_ROOT=$W exec bash "$G"; [ -d "$W/.loom/hooks" ] || [ -L "$W/.loom/hooks" ] || exit 0; T=""; J=""; if [ -L "$W/.loom/hooks" ] && ! [ -d "$W/.loom/hooks" ]; then T=$(readlink -n "$W/.loom/hooks" 2>/dev/null; printf .); T=${T%.}; J=${T//\\/\\\\}; J=${J//\"/\\\"}; for c in 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d 0e 0f 10 11 12 13 14 15 16 17 18 19 1a 1b 1c 1d 1e 1f; do printf -v C "\\x$c"; J=${J//"$C"/\\u00$c}; done; fi; echo "[loom] BROKEN GUARD INSTALL: @NAME@ is not installed in this Loom workspace ($W/.loom/hooks/@NAME@)${T:+; .loom/hooks is a DANGLING SYMLINK whose target is missing: $T}; re-run scripts/install-loom.sh." >&2; @DENY@exit 0"##;

/// Rung 5 for a PreToolUse guard: a deny, expressed the way every Loom guard
/// expresses one — exit 0 plus a `hookSpecificOutput.permissionDecision`
/// document, never a non-zero exit that could wedge the client in a retry
/// loop. Emitted with `printf`, not `jq`: a host missing `jq` must still get
/// the decision. `LOOM_GUARD_WIRING_FAILOPEN=1` downgrades it to the
/// warn-and-allow every other event gets. `$J` is the launcher body's
/// JSON-escaped symlink target — empty unless `.loom/hooks` is dangling, in
/// which case the reason names the missing install (#16394).
const DENY: &str = r##"[ "${LOOM_GUARD_WIRING_FAILOPEN:-0}" = "1" ] && exit 0; printf %s "{\"hookSpecificOutput\":{\"hookEventName\":\"@EVENT@\",\"permissionDecision\":\"deny\",\"permissionDecisionReason\":\"Loom hook @NAME@ is not installed in this workspace (no .loom/hooks/hook-wiring.sh and no .loom/hooks/@NAME@), but this workspace has a .loom/hooks/ entry, so it carries per-repo hook copies and expects this one.${J:+ .loom/hooks is a DANGLING SYMLINK whose target is missing: $J -- restore that install or re-run scripts/install-loom.sh.} A missing guard is a broken install, not an opt-out, and this session runs without permission prompts. Repair: re-run scripts/install-loom.sh (or .loom/scripts/check-guards-installed.sh), then restart Claude Code. Set LOOM_GUARD_WIRING_FAILOPEN=1 in the environment to downgrade this deny to a warning.\"}}"; "##;

/// The pre-#16394 launcher, verbatim. Its gate was `[ -d "$W/.loom/hooks" ] ||
/// exit 0` — a dangling symlink fails `-d`, so a linked install whose target
/// was missing allowed every guard silently — and its inline rung 3 did not
/// pass `LOOM_PROJECT_ROOT`. Nothing is emitted from it any more; it exists so
/// [`converge`] recognizes the entries it wrote as Loom's own (whole-command
/// equality, like [`bare_forms`]) and upgrades them in place instead of
/// leaving every already-wired repo on the fail-open gate.
const PRIOR_BODY: &str = r##"R=$(git rev-parse --git-common-dir 2>/dev/null); R=${R:+$(cd "$R/.." 2>/dev/null && pwd)}; W=${R:-${CLAUDE_PROJECT_DIR:-$PWD}}; L=$W/.loom/hooks/hook-wiring.sh; [ -r "$L" ] && LOOM_PROJECT_ROOT=$W exec bash "$L" @EVENT@ @NAME@; G=$W/.loom/hooks/@NAME@; [ -x "$G" ] && exec "$G"; [ -r "$G" ] && exec bash "$G"; [ -d "$W/.loom/hooks" ] || exit 0; echo "[loom] BROKEN GUARD INSTALL: @NAME@ is not installed in this Loom workspace ($W/.loom/hooks/@NAME@); re-run scripts/install-loom.sh." >&2; @DENY@exit 0"##;

const PRIOR_DENY: &str = r##"[ "${LOOM_GUARD_WIRING_FAILOPEN:-0}" = "1" ] && exit 0; printf %s "{\"hookSpecificOutput\":{\"hookEventName\":\"@EVENT@\",\"permissionDecision\":\"deny\",\"permissionDecisionReason\":\"Loom hook @NAME@ is not installed in this workspace (no .loom/hooks/hook-wiring.sh and no .loom/hooks/@NAME@), but .loom/hooks/ exists, so this workspace does carry per-repo hook copies and expects this one. A missing guard is a broken install, not an opt-out, and this session runs without permission prompts. Repair: re-run scripts/install-loom.sh (or .loom/scripts/check-guards-installed.sh), then restart Claude Code. Set LOOM_GUARD_WIRING_FAILOPEN=1 in the environment to downgrade this deny to a warning.\"}}"; "##;

/// The #16394 (v0.20.78) launcher, verbatim. It carried the dangling-symlink
/// gate and inline `LOOM_PROJECT_ROOT`, but ran `git rev-parse --git-common-dir`
/// in the hook process's cwd instead of anchoring to `CLAUDE_PROJECT_DIR`
/// (#16679), and its inline JSON escaping handled `\` and `"` only, leaving
/// control characters unencoded (#16677). Kept alongside [`PRIOR_BODY`] so
/// [`converge`] upgrades entries from every earlier launcher generation in place.
const PRIOR_16394_BODY: &str = r##"R=$(git rev-parse --git-common-dir 2>/dev/null); R=${R:+$(cd "$R/.." 2>/dev/null && pwd)}; W=${R:-${CLAUDE_PROJECT_DIR:-$PWD}}; L=$W/.loom/hooks/hook-wiring.sh; [ -r "$L" ] && LOOM_PROJECT_ROOT=$W exec bash "$L" @EVENT@ @NAME@; G=$W/.loom/hooks/@NAME@; [ -x "$G" ] && LOOM_PROJECT_ROOT=$W exec "$G"; [ -r "$G" ] && LOOM_PROJECT_ROOT=$W exec bash "$G"; [ -d "$W/.loom/hooks" ] || [ -L "$W/.loom/hooks" ] || exit 0; T=""; J=""; if [ -L "$W/.loom/hooks" ] && ! [ -d "$W/.loom/hooks" ]; then T=$(readlink "$W/.loom/hooks" 2>/dev/null); J=${T//\\/\\\\}; J=${J//\"/\\\"}; fi; echo "[loom] BROKEN GUARD INSTALL: @NAME@ is not installed in this Loom workspace ($W/.loom/hooks/@NAME@)${T:+; .loom/hooks is a DANGLING SYMLINK whose target is missing: $T}; re-run scripts/install-loom.sh." >&2; @DENY@exit 0"##;

/// The #16679 launcher, verbatim: anchored to `CLAUDE_PROJECT_DIR`, but with the
/// same unhardened JSON escaping as [`PRIOR_16394_BODY`] (#16677).
const PRIOR_16679_BODY: &str = r##"P=${CLAUDE_PROJECT_DIR:-$PWD}; R=$(CDPATH=; cd -- "$P" 2>/dev/null && D=$(git rev-parse --git-common-dir 2>/dev/null) && [ -n "$D" ] && cd -- "$D/.." 2>/dev/null && pwd); W=${R:-$P}; L=$W/.loom/hooks/hook-wiring.sh; [ -r "$L" ] && LOOM_PROJECT_ROOT=$W exec bash "$L" @EVENT@ @NAME@; G=$W/.loom/hooks/@NAME@; [ -x "$G" ] && LOOM_PROJECT_ROOT=$W exec "$G"; [ -r "$G" ] && LOOM_PROJECT_ROOT=$W exec bash "$G"; [ -d "$W/.loom/hooks" ] || [ -L "$W/.loom/hooks" ] || exit 0; T=""; J=""; if [ -L "$W/.loom/hooks" ] && ! [ -d "$W/.loom/hooks" ]; then T=$(readlink "$W/.loom/hooks" 2>/dev/null); J=${T//\\/\\\\}; J=${J//\"/\\\"}; fi; echo "[loom] BROKEN GUARD INSTALL: @NAME@ is not installed in this Loom workspace ($W/.loom/hooks/@NAME@)${T:+; .loom/hooks is a DANGLING SYMLINK whose target is missing: $T}; re-run scripts/install-loom.sh." >&2; @DENY@exit 0"##;

/// The #16677 launcher, verbatim: the first to JSON-escape every control
/// character of a dangling link's target. It read that target with a plain
/// `readlink` and stripped the newline the tool appends, which on macOS — its
/// `readlink(1)` appends none to a target that already ends in one — dropped
/// the target's last byte (#16817).
const PRIOR_16677_BODY: &str = r##"P=${CLAUDE_PROJECT_DIR:-$PWD}; R=$(CDPATH=; cd -- "$P" 2>/dev/null && D=$(git rev-parse --git-common-dir 2>/dev/null) && [ -n "$D" ] && cd -- "$D/.." 2>/dev/null && pwd); W=${R:-$P}; L=$W/.loom/hooks/hook-wiring.sh; [ -r "$L" ] && LOOM_PROJECT_ROOT=$W exec bash "$L" @EVENT@ @NAME@; G=$W/.loom/hooks/@NAME@; [ -x "$G" ] && LOOM_PROJECT_ROOT=$W exec "$G"; [ -r "$G" ] && LOOM_PROJECT_ROOT=$W exec bash "$G"; [ -d "$W/.loom/hooks" ] || [ -L "$W/.loom/hooks" ] || exit 0; T=""; J=""; if [ -L "$W/.loom/hooks" ] && ! [ -d "$W/.loom/hooks" ]; then T=$(readlink "$W/.loom/hooks" 2>/dev/null; printf .); printf -v C "\\x0a"; T=${T%.}; T=${T%"$C"}; J=${T//\\/\\\\}; J=${J//\"/\\\"}; for c in 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d 0e 0f 10 11 12 13 14 15 16 17 18 19 1a 1b 1c 1d 1e 1f; do printf -v C "\\x$c"; J=${J//"$C"/\\u00$c}; done; fi; echo "[loom] BROKEN GUARD INSTALL: @NAME@ is not installed in this Loom workspace ($W/.loom/hooks/@NAME@)${T:+; .loom/hooks is a DANGLING SYMLINK whose target is missing: $T}; re-run scripts/install-loom.sh." >&2; @DENY@exit 0"##;

/// The command a project-level `.claude/settings.json` entry runs to execute
/// `name` on `event`.
///
/// Byte-identical to `_phook_project_cmd` in
/// `scripts/install/provision-hooks.sh`, which writes the same entries from the
/// installer; a test generates every table row through both and compares.
fn project_command(event: &str, name: &str) -> String {
    command(BODY, DENY, event, name, FAIL_OPEN.contains(&name))
}

/// Every earlier launcher generation [`Row::converge`] upgrades in place, as
/// the `(body, deny)` each one wrote. Kept as data, so that a release's
/// declaration is read whole from this file ([`Wiring::parse`]).
///
/// The generations, in [`prior_project_commands`]' order:
/// 0. pre-#16394 (byte-identical to `_phook_prior_project_cmd`),
/// 1. #16394 (v0.20.78; byte-identical to `_phook_prior_project_cmd_16394`),
/// 2. #16679 (byte-identical to `_phook_prior_16679_project_cmd`),
/// 3. #16677 (byte-identical to `_phook_prior_16677_project_cmd`).
const PRIOR_GENERATIONS: [(&str, &str); 4] = [
    (PRIOR_BODY, PRIOR_DENY),
    (PRIOR_16394_BODY, DENY),
    (PRIOR_16679_BODY, DENY),
    (PRIOR_16677_BODY, DENY),
];

/// Every earlier launcher command [`project_command`] emitted that
/// [`Row::converge`] upgrades in place, in [`PRIOR_GENERATIONS`]'s order.
fn prior_project_commands(event: &str, name: &str) -> [String; PRIOR_GENERATIONS.len()] {
    PRIOR_GENERATIONS
        .map(|(body, deny)| command(body, deny, event, name, FAIL_OPEN.contains(&name)))
}

/// The `bash -c '…'` command one generation's `body` and `deny` make for
/// `event` and `name`; `fail_open` prefixes the escape hatch.
fn command(body: &str, deny: &str, event: &str, name: &str, fail_open: bool) -> String {
    // The escape hatch is exported inside the hook's own shell, so only that
    // process sees it — hook-wiring.sh's one committed exception (#10830).
    let pre = if event == "PreToolUse" && fail_open {
        "export LOOM_GUARD_WIRING_FAILOPEN=1; "
    } else {
        ""
    };
    let deny = if event == "PreToolUse" {
        deny.replace("@EVENT@", event).replace("@NAME@", name)
    } else {
        String::new()
    };
    let body = body
        .replace("@DENY@", &deny)
        .replace("@EVENT@", event)
        .replace("@NAME@", name);
    format!("bash -c '{pre}{body}'")
}

/// The bare `${CLAUDE_PROJECT_DIR}` commands pre-#15741 Loom writers emitted
/// for `name`: quoted since #6544, unquoted before. Together with
/// [`project_command`]'s and [`prior_project_commands`]'s output, the only
/// commands that count as Loom-authored.
fn bare_forms(name: &str) -> [String; 2] {
    [
        format!("\"${{CLAUDE_PROJECT_DIR}}/.loom/hooks/{name}\""),
        format!("${{CLAUDE_PROJECT_DIR}}/.loom/hooks/{name}"),
    ]
}

fn is_wired(entries: &[Value], name: &str) -> bool {
    let marker = format!(".loom/hooks/{name}");
    entries
        .iter()
        .filter_map(|e| e.get("hooks").and_then(Value::as_array))
        .flatten()
        .filter_map(|h| h.get("command").and_then(Value::as_str))
        .any(|c| c.contains(&marker) && !c.contains("defaults/hooks/"))
}

/// One row of a release's hook table with the commands that release writes
/// for it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    event: String,
    matcher: String,
    name: String,
    timeout: Option<u64>,
    /// What the release appends when the script is not wired.
    command: String,
    /// What it rewrites to `command` in place: the command every earlier
    /// launcher generation wrote for this row.
    priors: Vec<String>,
}

impl Row {
    /// The row of a release that writes the launcher `current`, a
    /// `(body, deny)`, and upgrades the generations in `priors` in place.
    fn declaring(
        (event, matcher, name, timeout): (String, String, String, Option<u64>),
        fail_open: bool,
        current: (&str, &str),
        priors: &[(String, String)],
    ) -> Self {
        let launcher = |(body, deny): (&str, &str)| command(body, deny, &event, &name, fail_open);
        Self {
            command: launcher(current),
            priors: priors
                .iter()
                .map(|(body, deny)| launcher((body.as_str(), deny.as_str())))
                .collect(),
            event,
            matcher,
            name,
            timeout,
        }
    }

    /// Bring the Loom-authored entries for this row up to date (#13959,
    /// #15741, #16394, #16679, #16817): a bare-form or prior-launcher command
    /// is rewritten to the launcher form, and a launcher-form entry of a
    /// timeout-bearing hook gets the table's `timeout`. Returns whether
    /// anything changed. Nothing else is touched: only the row's own command,
    /// its prior generations and the two [`bare_forms`] are Loom's, so a
    /// hand-written variant that merely references the same script is left
    /// alone.
    fn converge(&self, entries: &mut [Value]) -> bool {
        let bare = bare_forms(&self.name);
        let mut changed = false;
        for hook in entries
            .iter_mut()
            .filter_map(|e| e.get_mut("hooks").and_then(Value::as_array_mut))
            .flatten()
        {
            let command = hook.get("command").and_then(Value::as_str);
            let is_bare = bare.iter().any(|b| Some(b.as_str()) == command);
            let is_prior = self.priors.iter().any(|p| Some(p.as_str()) == command);
            if command != Some(self.command.as_str()) && !is_bare && !is_prior {
                continue;
            }
            let Some(obj) = hook.as_object_mut() else {
                continue;
            };
            if is_bare || is_prior {
                obj.insert("command".to_string(), Value::String(self.command.clone()));
                changed = true;
            }
            if let Some(t) = self.timeout {
                if obj.get("timeout").and_then(Value::as_u64) != Some(t) {
                    obj.insert("timeout".to_string(), json!(t));
                    changed = true;
                }
            }
        }
        changed
    }
}

/// The project hook wiring a Loom release declares: [`HOOKS`], with the
/// commands its installer writes for each row. [`Wiring::current`] is this
/// daemon's own, the constants above; [`Wiring::parse`] reads another
/// release's from its copy of this file, so that a proof can recompute what
/// that release writes without running any of its code (#16951).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Wiring {
    rows: Vec<Row>,
}

/// Where a release declares its project hook wiring in `2AMLogic/loom`: this
/// file, at the same path at every tag.
pub(crate) const SOURCE: &str = "loom-daemon/src/init/hook_wiring.rs";

impl Wiring {
    /// The wiring compiled into this daemon: for every row of [`HOOKS`],
    /// [`project_command`]'s output and [`prior_project_commands`]'s.
    pub(crate) fn current() -> &'static Self {
        static CURRENT: OnceLock<Wiring> = OnceLock::new();
        CURRENT.get_or_init(|| Self {
            rows: HOOKS
                .iter()
                .map(|&(event, matcher, name, timeout)| Row {
                    event: event.to_string(),
                    matcher: matcher.to_string(),
                    name: name.to_string(),
                    timeout,
                    command: project_command(event, name),
                    priors: prior_project_commands(event, name).into_iter().collect(),
                })
                .collect(),
        })
    }

    /// The script names of the table, one per row, in order.
    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.rows.iter().map(|row| row.name.as_str())
    }

    /// The wiring `src` declares, `src` being this file's text at a release
    /// tag: the `HOOKS` table, `FAIL_OPEN`, the `BODY` and `DENY` strings and
    /// the generations named in `PRIOR_GENERATIONS`. It is read as Rust
    /// tokens, so a comment or a string cannot pose as a declaration, and
    /// nothing in it runs. Whatever is missing, declared twice or not in the
    /// shape named here is an error.
    pub(crate) fn parse(src: &str) -> Result<Self, String> {
        let tokens = lex(src)?;
        let body = text(&tokens, "BODY")?;
        let deny = text(&tokens, "DENY")?;
        let fail_open = list(&tokens, "FAIL_OPEN", true, |cursor| cursor.string())?;
        let priors: Vec<(String, String)> = list(&tokens, "PRIOR_GENERATIONS", false, generation)?
            .into_iter()
            .map(|(prior_body, prior_deny)| {
                Ok((text(&tokens, &prior_body)?, text(&tokens, &prior_deny)?))
            })
            .collect::<Result<_, String>>()?;
        let rows = list(&tokens, "HOOKS", true, row)?
            .into_iter()
            .map(|row| {
                let fail_open = fail_open.contains(&row.2);
                Row::declaring(row, fail_open, (&body, &deny), &priors)
            })
            .collect();
        Ok(Self { rows })
    }

    /// Add the missing entries for every hook `present` reports to `text`.
    pub(crate) fn wire(&self, text: &str, present: impl Fn(&str) -> bool) -> Wired {
        let mut root: Value = match serde_json::from_str(text) {
            Ok(v) => v,
            Err(e) => return Wired::Unusable(format!("not valid JSON: {e}")),
        };
        let Some(obj) = root.as_object_mut() else {
            return Wired::Unusable("top level is not a JSON object".to_string());
        };
        let mut changed = false;
        for row in &self.rows {
            if !present(&row.name) {
                continue;
            }
            let hooks = obj
                .entry("hooks")
                .or_insert_with(|| Value::Object(Map::new()));
            let Some(hooks) = hooks.as_object_mut() else {
                return Wired::Unusable("`hooks` is not an object".to_string());
            };
            let entries = hooks
                .entry(row.event.as_str())
                .or_insert_with(|| Value::Array(Vec::new()));
            let Some(entries) = entries.as_array_mut() else {
                return Wired::Unusable(format!("`hooks.{}` is not an array", row.event));
            };
            if is_wired(entries, &row.name) {
                changed |= row.converge(entries);
                continue;
            }
            let new_hook = match row.timeout {
                Some(t) => json!({"type": "command", "command": row.command, "timeout": t}),
                None => json!({"type": "command", "command": row.command}),
            };
            let slot = entries.iter_mut().find(|e| {
                e.get("matcher").and_then(Value::as_str).unwrap_or("") == row.matcher
                    && e.get("hooks").is_none_or(Value::is_array)
            });
            match slot {
                Some(entry) => {
                    let list = entry
                        .as_object_mut()
                        .map(|o| o.entry("hooks").or_insert_with(|| Value::Array(Vec::new())))
                        .and_then(Value::as_array_mut);
                    match list {
                        Some(list) => list.push(new_hook),
                        None => {
                            return Wired::Unusable(format!(
                                "`hooks.{}` entry is malformed",
                                row.event
                            ));
                        }
                    }
                }
                None => entries.push(json!({"matcher": row.matcher, "hooks": [new_hook]})),
            }
            changed = true;
        }
        if !changed {
            return Wired::Unchanged;
        }
        match serde_json::to_string_pretty(&root) {
            Ok(mut s) => {
                s.push('\n');
                Wired::Changed(s)
            }
            Err(e) => Wired::Unusable(format!("cannot serialize: {e}")),
        }
    }
}

/// Add the missing entries of this daemon's wiring for every hook `present`
/// reports to `text`.
pub(crate) fn wire(text: &str, present: impl Fn(&str) -> bool) -> Wired {
    Wiring::current().wire(text, present)
}

/// One token of the Rust source [`Wiring::parse`] reads.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    /// A text string literal: a `"…"` with its escapes resolved, or a raw
    /// `r#"…"#` as written.
    Str(String),
    Ident(String),
    Num(u64),
    /// Any other ASCII character, one per token.
    Punct(char),
}

/// The tokens between the `=` and the `;` of `const NAME`, both outside any
/// bracket: `None` when the source does not declare it, an error when it
/// declares it twice or the declaration has no value or does not end.
fn value<'a>(tokens: &'a [Token], name: &str) -> Result<Option<&'a [Token]>, String> {
    let mut found = None;
    for i in 0..tokens.len().saturating_sub(1) {
        if !is(&tokens[i], "const") || !is(&tokens[i + 1], name) {
            continue;
        }
        if found.is_some() {
            return Err(format!("`const {name}` appears twice"));
        }
        let after = &tokens[i + 2..];
        let (mut depth, mut start, mut end) = (0usize, None, None);
        for (j, token) in after.iter().enumerate() {
            match token {
                Token::Punct('(' | '[' | '{') => depth += 1,
                Token::Punct(')' | ']' | '}') => depth = depth.saturating_sub(1),
                Token::Punct('=') if depth == 0 && start.is_none() => start = Some(j + 1),
                Token::Punct(';') if depth == 0 => {
                    end = Some(j);
                    break;
                }
                _ => {}
            }
        }
        let Some(end) = end else {
            return Err(format!("`const {name}` does not end"));
        };
        let Some(start) = start else {
            return Err(format!("`const {name}` has no value"));
        };
        found = Some(&after[start..end]);
    }
    Ok(found)
}

/// The text of the string constant `name`.
fn text(tokens: &[Token], name: &str) -> Result<String, String> {
    match value(tokens, name)? {
        None => Err(format!("`const {name}` is not declared")),
        Some([Token::Str(found)]) => Ok(found.clone()),
        Some(_) => Err(format!("`const {name}` is not a string literal")),
    }
}

/// The items of the list constant `name`, an `&[…]` when `reference` and an
/// `[…]` otherwise, each as `item` reads it.
fn list<T>(
    tokens: &[Token],
    name: &str,
    reference: bool,
    mut item: impl FnMut(&mut Cursor<'_>) -> Result<T, String>,
) -> Result<Vec<T>, String> {
    let value = value(tokens, name)?.ok_or_else(|| format!("`const {name}` is not declared"))?;
    let mut cursor = Cursor::new(value);
    if reference {
        cursor.punct('&')?;
    }
    cursor.punct('[')?;
    let mut items = Vec::new();
    while cursor.peek() != Some(&Token::Punct(']')) {
        items.push(item(&mut cursor)?);
        if cursor.peek() == Some(&Token::Punct(',')) {
            cursor.next();
        } else {
            break;
        }
    }
    cursor.punct(']')?;
    cursor.end()?;
    Ok(items)
}

/// One `(event, matcher, script, timeout)` row of [`HOOKS`].
fn row(cursor: &mut Cursor<'_>) -> Result<(String, String, String, Option<u64>), String> {
    cursor.punct('(')?;
    let event = cursor.string()?;
    cursor.punct(',')?;
    let matcher = cursor.string()?;
    cursor.punct(',')?;
    let name = cursor.string()?;
    if name.is_empty() || name.contains('/') || name == "." || name == ".." {
        return Err(format!("a hook script is a file name, not `{name}`"));
    }
    cursor.punct(',')?;
    let timeout = match cursor.next() {
        Some(Token::Ident(option)) if option == "None" => None,
        Some(Token::Ident(option)) if option == "Some" => {
            cursor.punct('(')?;
            let seconds = cursor.number()?;
            cursor.punct(')')?;
            Some(seconds)
        }
        _ => return Err("a row's timeout is `None` or `Some(<seconds>)`".to_string()),
    };
    cursor.punct(')')?;
    Ok((event, matcher, name, timeout))
}

/// One `(body, deny)` prior generation of [`PRIOR_GENERATIONS`], by the names
/// of its constants.
fn generation(cursor: &mut Cursor<'_>) -> Result<(String, String), String> {
    cursor.punct('(')?;
    let body = cursor.name()?;
    cursor.punct(',')?;
    let deny = cursor.name()?;
    cursor.punct(')')?;
    Ok((body, deny))
}

/// The tokens of one declaration's value, read left to right.
struct Cursor<'a> {
    tokens: &'a [Token],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn new(tokens: &'a [Token]) -> Self {
        Self { tokens, at: 0 }
    }

    fn peek(&self) -> Option<&'a Token> {
        self.tokens.get(self.at)
    }

    fn next(&mut self) -> Option<&'a Token> {
        let next = self.peek();
        if next.is_some() {
            self.at += 1;
        }
        next
    }

    fn punct(&mut self, expected: char) -> Result<(), String> {
        match self.next() {
            Some(Token::Punct(found)) if *found == expected => Ok(()),
            _ => Err(format!("expected `{expected}`")),
        }
    }

    fn string(&mut self) -> Result<String, String> {
        match self.next() {
            Some(Token::Str(found)) => Ok(found.clone()),
            _ => Err("expected a string literal".to_string()),
        }
    }

    fn name(&mut self) -> Result<String, String> {
        match self.next() {
            Some(Token::Ident(found)) => Ok(found.clone()),
            _ => Err("expected a name".to_string()),
        }
    }

    fn number(&mut self) -> Result<u64, String> {
        match self.next() {
            Some(Token::Num(found)) => Ok(*found),
            _ => Err("expected a number".to_string()),
        }
    }

    fn end(&self) -> Result<(), String> {
        if self.at == self.tokens.len() {
            Ok(())
        } else {
            Err("more tokens follow the value".to_string())
        }
    }
}

fn is(token: &Token, ident: &str) -> bool {
    matches!(token, Token::Ident(found) if found == ident)
}

/// `src` as tokens. Whitespace, comments, byte strings, numbers with a
/// suffix and lifetimes are no token: no value of a declaration is made of
/// them. Only a malformed literal is an error.
fn lex(src: &str) -> Result<Vec<Token>, String> {
    let bytes = src.as_bytes();
    let (mut i, mut tokens) = (0, Vec::new());
    while i < bytes.len() {
        let (token, len) = step(&bytes[i..])?;
        if let Some(token) = token {
            tokens.push(token);
        }
        i += len;
    }
    Ok(tokens)
}

/// The next token of `src`, when it is one, and how many bytes it takes.
fn step(src: &[u8]) -> Result<(Option<Token>, usize), String> {
    let c = src[0];
    if matches!(c, b'b' | b'c')
        && (matches!(src.get(1).copied(), Some(b'"' | b'\'')) || raw(&src[1..]).is_some())
    {
        return Ok((None, literal(&src[1..])? + 1));
    }
    Ok(match c {
        _ if c.is_ascii_whitespace() => (None, 1),
        b'/' if src.starts_with(b"//") => {
            (None, src.iter().position(|&x| x == b'\n').unwrap_or(src.len()))
        }
        b'/' if src.starts_with(b"/*") => (None, block(src)?),
        b'"' => {
            let (text, len) = quoted(src)?;
            (Some(Token::Str(text)), len)
        }
        b'r' => match raw(src) {
            Some(Ok((text, len))) => (Some(Token::Str(text)), len),
            Some(Err(why)) => return Err(why),
            None => ident(src),
        },
        b'\'' => (None, char_like(src)?),
        _ if c.is_ascii_digit() => number(src),
        _ if c.is_ascii_alphabetic() || c == b'_' => ident(src),
        _ if c < 0x80 => (Some(Token::Punct(char::from(c))), 1),
        _ => (None, 1),
    })
}

/// The length of the string or character literal at `src[0]`.
fn literal(src: &[u8]) -> Result<usize, String> {
    match src[0] {
        b'"' => quoted(src).map(|(_, len)| len),
        b'\'' => char_like(src),
        _ => raw(src)
            .unwrap_or(Err("not a string literal".to_string()))
            .map(|(_, len)| len),
    }
}

/// The string literal at `src[0] == b'"'`: its text and length.
fn quoted(src: &[u8]) -> Result<(String, usize), String> {
    const SIMPLE: [(u8, u8); 7] = [
        (b'n', b'\n'),
        (b'r', b'\r'),
        (b't', b'\t'),
        (b'0', b'\0'),
        (b'\\', b'\\'),
        (b'"', b'"'),
        (b'\'', b'\''),
    ];
    const BAD: &str = "unsupported escape in a string literal";
    let (mut out, mut i) = (Vec::new(), 1);
    loop {
        match src.get(i).copied() {
            None => return Err("unterminated string literal".to_string()),
            Some(b'"') => break,
            Some(b'\\') => {
                let escape = src.get(i + 1).copied().ok_or(BAD)?;
                i += 2;
                match escape {
                    b'\n' => {
                        while src.get(i).is_some_and(u8::is_ascii_whitespace) {
                            i += 1;
                        }
                    }
                    b'x' => {
                        let digits = src.get(i..i + 2).ok_or(BAD)?;
                        out.push(u8::try_from(hex(digits)?).map_err(|_| BAD.to_string())?);
                        i += 2;
                    }
                    b'u' if src.get(i) == Some(&b'{') => {
                        let close = src[i..]
                            .iter()
                            .take(9)
                            .position(|&c| c == b'}')
                            .ok_or(BAD)?;
                        let point = char::from_u32(hex(&src[i + 1..i + close])?).ok_or(BAD)?;
                        let mut buffer = [0; 4];
                        out.extend_from_slice(point.encode_utf8(&mut buffer).as_bytes());
                        i += close + 1;
                    }
                    simple => match SIMPLE.iter().find(|&&(e, _)| e == simple) {
                        Some(&(_, c)) => out.push(c),
                        None => return Err(BAD.to_string()),
                    },
                }
            }
            Some(c) => {
                out.push(c);
                i += 1;
            }
        }
    }
    let text = String::from_utf8(out).map_err(|_| "string literal is not UTF-8".to_string())?;
    Ok((text, i + 1))
}

/// `digits` as hexadecimal, every one of them.
fn hex(digits: &[u8]) -> Result<u32, String> {
    if digits.is_empty() {
        return Err("unsupported escape in a string literal".to_string());
    }
    digits.iter().try_fold(0u32, |value, &d| {
        let digit = match d {
            d if d.is_ascii_digit() => u32::from(d - b'0'),
            b'a'..=b'f' => u32::from(d - b'a' + 10),
            b'A'..=b'F' => u32::from(d - b'A' + 10),
            _ => return Err("unsupported escape in a string literal".to_string()),
        };
        value
            .checked_mul(16)
            .and_then(|value| value.checked_add(digit))
            .ok_or_else(|| "unsupported escape in a string literal".to_string())
    })
}

/// The raw string literal at `src`, when one starts there: `r"…"` or `r#"…"#`
/// with any number of `#`. Its text and length.
fn raw(src: &[u8]) -> Option<Result<(String, usize), String>> {
    if src.first() != Some(&b'r') {
        return None;
    }
    let hashes = src[1..].iter().take_while(|&&c| c == b'#').count();
    if src.get(1 + hashes) != Some(&b'"') {
        return None;
    }
    let open = 2 + hashes;
    let body = &src[open..];
    let end = (0..body.len()).find(|&k| {
        body[k] == b'"'
            && body[k + 1..]
                .iter()
                .take(hashes)
                .filter(|&&c| c == b'#')
                .count()
                == hashes
    });
    match end {
        None => Some(Err("unterminated raw string".to_string())),
        Some(k) => Some(
            std::str::from_utf8(&body[..k])
                .map(|text| (text.to_string(), open + k + 1 + hashes))
                .map_err(|_| "raw string is not UTF-8".to_string()),
        ),
    }
}

/// The length of the block comment at `src`, nesting included.
fn block(src: &[u8]) -> Result<usize, String> {
    let (mut depth, mut i) = (1, 2);
    while depth > 0 {
        if i >= src.len() {
            return Err("unterminated block comment".to_string());
        }
        if src[i..].starts_with(b"/*") {
            depth += 1;
            i += 2;
        } else if src[i..].starts_with(b"*/") {
            depth -= 1;
            i += 2;
        } else {
            i += 1;
        }
    }
    Ok(i)
}

/// The length of the character literal or lifetime at `src[0] == b'\''`.
fn char_like(src: &[u8]) -> Result<usize, String> {
    let mut i = 1;
    match src.get(i).copied() {
        Some(b'\\') => {
            let escape = src
                .get(i + 1)
                .copied()
                .ok_or("unterminated character literal")?;
            i += 2;
            if escape == b'u' {
                i += src
                    .get(i..)
                    .unwrap_or_default()
                    .iter()
                    .take(9)
                    .position(|&c| c == b'}')
                    .ok_or("unterminated character literal")?
                    + 1;
            }
            if src.get(i) == Some(&b'\'') {
                i += 1;
            }
        }
        Some(first) => {
            let width = match first {
                0xC0..=0xDF => 2,
                0xE0..=0xEF => 3,
                0xF0..=0xFF => 4,
                _ => 1,
            };
            if src.get(i + width) == Some(&b'\'') {
                i += width + 1;
            } else {
                i += src[i..]
                    .iter()
                    .take_while(|&&c| c.is_ascii_alphanumeric() || c == b'_')
                    .count();
            }
        }
        None => {}
    }
    Ok(i)
}

/// The number literal at `src[0]` when it is a plain integer, and its length.
fn number(src: &[u8]) -> (Option<Token>, usize) {
    let len = src
        .iter()
        .take_while(|&&c| c.is_ascii_alphanumeric() || c == b'.' || c == b'_')
        .count();
    let digits = String::from_utf8_lossy(&src[..len]).replace('_', "");
    let plain = digits.bytes().all(|c| c.is_ascii_digit());
    (plain.then(|| digits.parse().ok()).flatten().map(Token::Num), len)
}

/// The identifier at `src[0]` and its length.
fn ident(src: &[u8]) -> (Option<Token>, usize) {
    let len = src
        .iter()
        .take_while(|&&c| c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80)
        .count();
    (Some(Token::Ident(String::from_utf8_lossy(&src[..len]).into_owned())), len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::Path;
    use std::process::{Command, Stdio};

    use tempfile::TempDir;

    const SCRIPT: &str = include_str!("../../../scripts/install/provision-hooks.sh");

    /// `scripts/install/provision-hooks.sh` on disk, quoted for `source`.
    fn provision_hooks_sh() -> String {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../scripts/install/provision-hooks.sh")
            .to_string_lossy()
            .replace('\'', "'\\''")
    }

    /// Every table row's project command, generated by the named function in
    /// `scripts/install/provision-hooks.sh`.
    fn shell_commands_from(func: &str) -> Vec<String> {
        let out = Command::new("bash")
            .arg("-c")
            .arg(format!(
                "source '{}'; for i in \"${{!_PHOOK_NAMES[@]}}\"; do \
                 {func} \"${{_PHOOK_TYPES[i]}}\" \"${{_PHOOK_NAMES[i]}}\"; printf '\\n'; done",
                provision_hooks_sh()
            ))
            .output()
            .expect("bash is required for the provision-hooks.sh drift tests");
        assert!(out.status.success(), "{func} failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// Every table row's project command, generated by the installer's own
    /// `_phook_project_cmd` in bash.
    fn shell_commands() -> Vec<String> {
        shell_commands_from("_phook_project_cmd")
    }

    /// Run the installer's `ensure_project_hook_wiring` on `dir`, a stand-in
    /// consumer repo, and return the project settings it leaves behind.
    fn shell_wire(dir: &Path) -> String {
        let out = Command::new("bash")
            .arg("-c")
            .arg(format!(
                "source '{}'; ensure_project_hook_wiring \"$1\" >/dev/null 2>&1",
                provision_hooks_sh()
            ))
            .arg("hook_wiring_test")
            .arg(dir)
            .output()
            .expect("bash is required for the provision-hooks.sh drift tests");
        assert!(
            out.status.success(),
            "ensure_project_hook_wiring failed (is jq installed?): {}",
            String::from_utf8_lossy(&out.stderr)
        );
        fs::read_to_string(dir.join(".claude/settings.json")).unwrap()
    }

    /// A project settings file as the pre-#15741 writers left it: every table
    /// hook wired as the bare quoted command, one entry per matcher, with a
    /// stale bound on the timeout-bearing hook.
    fn bare_install() -> String {
        let mut hooks = Map::new();
        for (event, matcher, name, timeout) in HOOKS {
            let mut hook = json!({"type": "command", "command": bare_forms(name)[0]});
            if timeout.is_some() {
                hook["timeout"] = json!(3);
            }
            let slots = hooks
                .entry((*event).to_string())
                .or_insert_with(|| json!([]));
            let slots = slots.as_array_mut().unwrap();
            match slots.iter_mut().find(|s| s["matcher"] == *matcher) {
                Some(slot) => slot["hooks"].as_array_mut().unwrap().push(hook),
                None => slots.push(json!({"matcher": matcher, "hooks": [hook]})),
            }
        }
        json!({"permissions": {"allow": ["Bash(gh:*)"]}, "hooks": hooks}).to_string()
    }

    /// `text` wires exactly one Loom entry per table row — the launcher command
    /// for its own event — carrying the row's timeout, and nothing else moved.
    fn assert_one_launcher_per_row(text: &str) {
        let v: Value = serde_json::from_str(text).unwrap();
        assert_eq!(v["permissions"]["allow"][0], "Bash(gh:*)", "unrelated settings survive");
        for (event, _, name, timeout) in HOOKS {
            let command = project_command(event, name);
            let hooks: Vec<&Value> = v["hooks"][event]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|e| e["hooks"].as_array().unwrap())
                .collect();
            let mine: Vec<&str> = hooks
                .iter()
                .filter_map(|h| h["command"].as_str())
                .filter(|c| c.contains(&format!(".loom/hooks/{name}")))
                .collect();
            assert_eq!(
                mine,
                vec![command.as_str()],
                "exactly one launcher entry for {event}/{name}"
            );
            assert_eq!(
                hooks.iter().find(|h| h["command"] == command).unwrap()["timeout"],
                json!(timeout),
                "timeout of {event}/{name}"
            );
        }
    }

    /// The JSON document a PreToolUse command's inline fallback prints, once
    /// bash has unescaped it; `None` for a command that prints no decision.
    fn deny_document(command: &str) -> Option<Value> {
        let rest = command.split_once("printf %s \"")?.1;
        let (document, _) = rest.split_once("\"; exit 0")?;
        serde_json::from_str(&document.replace("\\\"", "\"")).ok()
    }

    fn all(_: &str) -> bool {
        true
    }

    fn words(block: &str) -> Vec<String> {
        block
            .split_whitespace()
            .map(|w| w.trim_matches('"').to_string())
            .collect()
    }

    /// Text between `NAME=(` and the closing `)`.
    fn array(name: &str) -> String {
        let start = SCRIPT.find(&format!("{name}=(")).expect(name) + name.len() + 2;
        SCRIPT[start..start + SCRIPT[start..].find(')').unwrap()].to_string()
    }

    /// Words of an array body, quote-aware: a mix of bare words (`Bash`) and
    /// quoted words, including quoted EMPTY strings (`""`).
    fn quoted_words(block: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let (mut cur, mut quoted, mut open) = (String::new(), false, false);
        for c in block.chars() {
            match c {
                '"' => {
                    quoted = !quoted;
                    open = true;
                }
                c if c.is_whitespace() && !quoted => {
                    if open {
                        out.push(std::mem::take(&mut cur));
                        open = false;
                    }
                }
                c => {
                    cur.push(c);
                    open = true;
                }
            }
        }
        if open {
            out.push(cur);
        }
        out
    }

    #[test]
    fn table_matches_provision_hooks_sh() {
        let types = words(&array("_PHOOK_TYPES"));
        let names = words(&array("_PHOOK_NAMES"));
        // Matchers and timeouts mix bare and quoted words, and may be empty.
        let matchers = quoted_words(&array("_PHOOK_MATCHERS"));
        let timeouts = quoted_words(&array("_PHOOK_TIMEOUTS"));
        let rust: Vec<_> = HOOKS.iter().collect();
        assert_eq!(types.len(), rust.len());
        assert_eq!(names.len(), rust.len());
        assert_eq!(matchers.len(), rust.len());
        assert_eq!(timeouts.len(), rust.len());
        for (i, (e, m, n, t)) in HOOKS.iter().enumerate() {
            assert_eq!((types[i].as_str(), matchers[i].as_str(), names[i].as_str()), (*e, *m, *n));
            assert_eq!(timeouts[i].parse::<u64>().ok(), *t, "timeout of {} at index {i}", names[i]);
        }
    }

    /// #13959: the SessionStart gh front is wired with the table's `timeout`;
    /// hooks whose table entry has none get no field at all.
    #[test]
    fn sessionstart_entry_carries_timeout_and_others_do_not() {
        let Wired::Changed(out) = wire("{}", all) else {
            panic!("expected change")
        };
        let v: Value = serde_json::from_str(&out).unwrap();
        let session: Vec<_> = v["hooks"]["SessionStart"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|e| e["hooks"].as_array().unwrap())
            .collect();
        assert_eq!(session.len(), 1);
        assert_eq!(session[0]["command"], project_command("SessionStart", "gh-front-env.sh"));
        assert_eq!(session[0]["timeout"], 10);
        let bash: Vec<_> = v["hooks"]["PreToolUse"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|e| e["hooks"].as_array().unwrap())
            .collect();
        assert!(bash.iter().all(|h| h.get("timeout").is_none()));
    }

    /// #13959, #15741: a bare Loom entry converges to the launcher form AND the
    /// table's `timeout` in place (no duplicate), a hand-written entry
    /// referencing the same script is left alone, and an already-converged
    /// file is byte-stable.
    #[test]
    fn wired_entry_converges_to_timeout_without_touching_hand_written_entries() {
        let before = r#"{"hooks":{"SessionStart":[
            {"matcher":"","hooks":[
              {"type":"command","command":"\"${CLAUDE_PROJECT_DIR}/.loom/hooks/gh-front-env.sh\""},
              {"type":"command","command":"bash .loom/hooks/gh-front-env.sh"}]}]}}"#;
        let Wired::Changed(out) = wire(before, |n| n == "gh-front-env.sh") else {
            panic!("expected change")
        };
        let v: Value = serde_json::from_str(&out).unwrap();
        let list = v["hooks"]["SessionStart"][0]["hooks"].as_array().unwrap();
        assert_eq!(list.len(), 2, "no duplicate appended");
        assert_eq!(
            list[0]["command"],
            project_command("SessionStart", "gh-front-env.sh"),
            "the bare Loom entry was upgraded to the launcher form"
        );
        assert_eq!(list[0]["timeout"], 10, "Loom-authored entry gained the timeout");
        assert_eq!(list[1]["command"], "bash .loom/hooks/gh-front-env.sh");
        assert!(list[1].get("timeout").is_none(), "hand-written entry untouched");
        // A second pass on the converged file changes nothing (byte-stable).
        assert_eq!(wire(&out, |n| n == "gh-front-env.sh"), Wired::Unchanged);
    }

    #[test]
    fn wires_everything_into_repo_skills_only_settings_and_keeps_order() {
        let before = r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[
            {"type":"command","command":".claude/skills/repo/hooks/guard-destructive.sh"}]}]}}"#;
        let Wired::Changed(out) = wire(before, all) else {
            panic!("expected change")
        };
        let v: Value = serde_json::from_str(&out).unwrap();
        let bash = &v["hooks"]["PreToolUse"][0]["hooks"];
        assert_eq!(bash[0]["command"], ".claude/skills/repo/hooks/guard-destructive.sh");
        assert_eq!(bash[1]["command"], project_command("PreToolUse", "guard-destructive.sh"));
        let count: usize = v["hooks"]
            .as_object()
            .unwrap()
            .values()
            .flat_map(|e| e.as_array().unwrap())
            .map(|e| e["hooks"].as_array().unwrap().len())
            .sum();
        assert_eq!(count, 1 + HOOKS.len());
    }

    #[test]
    fn second_pass_is_a_no_op() {
        let Wired::Changed(out) = wire("{}", all) else {
            panic!()
        };
        assert_eq!(wire(&out, all), Wired::Unchanged);
    }

    #[test]
    fn absent_scripts_are_not_wired() {
        assert_eq!(wire("{}", |_| false), Wired::Unchanged);
        let Wired::Changed(out) = wire("{}", |n| n == "gh-front-env.sh") else {
            panic!()
        };
        assert!(out.contains("gh-front-env.sh") && !out.contains("skill-router.sh"));
    }

    #[test]
    fn unusable_files_are_left_alone() {
        for text in [
            "not json",
            "[]",
            r#"{"hooks":[]}"#,
            r#"{"hooks":{"Stop":{}}}"#,
            "",
        ] {
            assert!(matches!(wire(text, all), Wired::Unusable(_)), "{text}");
        }
    }

    /// #15741, #16679: both writers emit the same command for every table row —
    /// the installer's `_phook_project_cmd` and [`project_command`], plus every
    /// prior-generation upgrade command — so a resync and an install converge
    /// instead of duplicating.
    #[test]
    fn project_commands_match_provision_hooks_sh() {
        let theirs = shell_commands();
        assert_eq!(theirs.len(), HOOKS.len());
        for ((event, _, name, _), theirs) in HOOKS.iter().zip(theirs) {
            assert_eq!(project_command(event, name), theirs, "command for {event}/{name}");
        }
        for (idx, func) in [
            "_phook_prior_project_cmd",
            "_phook_prior_project_cmd_16394",
            "_phook_prior_16679_project_cmd",
            "_phook_prior_16677_project_cmd",
        ]
        .into_iter()
        .enumerate()
        {
            let theirs = shell_commands_from(func);
            assert_eq!(theirs.len(), HOOKS.len(), "{func}");
            for ((event, _, name, _), theirs) in HOOKS.iter().zip(theirs) {
                assert_eq!(
                    prior_project_commands(event, name)[idx],
                    theirs,
                    "{func} for {event}/{name}"
                );
            }
        }
    }

    /// #15741: every command is a launcher command for its OWN event and hook.
    #[test]
    fn command_is_a_launcher_for_its_own_event_and_hook() {
        for (event, _, name, _) in HOOKS {
            let (event, name) = (*event, *name);
            let command = project_command(event, name);
            let body = command
                .strip_prefix("bash -c '")
                .and_then(|b| b.strip_suffix('\''))
                .unwrap_or_else(|| panic!("not a single-quoted bash -c command: {command}"));
            // What the dedup and the shell both rely on.
            assert!(!body.contains('\''), "a quote inside would end the bash -c string early");
            assert!(
                !command.contains("defaults/hooks/"),
                "the dedup reads that as the machine-level wrapper"
            );
            assert!(
                !command.contains("${CLAUDE_PROJECT_DIR}/"),
                "the project path is never embedded as text (#6544)"
            );
            assert!(body.ends_with("exit 0"), "never exits non-zero");
            // ...and the ladder: root (anchored to CLAUDE_PROJECT_DIR, #16679),
            // launcher, inline fallback, gate, report.
            assert!(body.contains(concat!(
                "P=${CLAUDE_PROJECT_DIR:-$PWD}; ",
                "R=$(CDPATH=; cd -- \"$P\" 2>/dev/null && ",
                "D=$(git rev-parse --git-common-dir 2>/dev/null) && ",
                "[ -n \"$D\" ] && cd -- \"$D/..\" 2>/dev/null && pwd); ",
                "W=${R:-$P}; "
            )));
            assert!(body.contains(&format!(
                "L=$W/.loom/hooks/hook-wiring.sh; [ -r \"$L\" ] && \
                 LOOM_PROJECT_ROOT=$W exec bash \"$L\" {event} {name}; "
            )));
            assert!(body.contains(&format!(
                "G=$W/.loom/hooks/{name}; [ -x \"$G\" ] && \
                 LOOM_PROJECT_ROOT=$W exec \"$G\"; \
                 [ -r \"$G\" ] && LOOM_PROJECT_ROOT=$W exec bash \"$G\"; "
            )));
            // #16394, #16677: the workspace gate admits a DANGLING `.loom/hooks`
            // symlink to the broken-install path (a bare `-d` let it through
            // to a silent allow), JSON-escapes `\`, `"`, and U+0001..U+001F
            // control characters, and names the link's target in the report.
            // #16817: the target is read with `readlink -n`, so nothing has to
            // be stripped off its end afterwards.
            assert!(body.contains(
                r##"[ -d "$W/.loom/hooks" ] || [ -L "$W/.loom/hooks" ] || exit 0; T=""; J=""; if [ -L "$W/.loom/hooks" ] && ! [ -d "$W/.loom/hooks" ]; then T=$(readlink -n "$W/.loom/hooks" 2>/dev/null; printf .); T=${T%.}; J=${T//\\/\\\\}; J=${J//\"/\\\"}; for c in 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d 0e 0f 10 11 12 13 14 15 16 17 18 19 1a 1b 1c 1d 1e 1f; do printf -v C "\\x$c"; J=${J//"$C"/\\u00$c}; done; fi; echo "[loom] BROKEN GUARD INSTALL: "##
            ));
            assert!(body.contains(&format!(
                "($W/.loom/hooks/{name})${{T:+; .loom/hooks is a DANGLING SYMLINK \
                 whose target is missing: $T}}; re-run scripts/install-loom.sh.\" >&2; "
            )));
            // Every PreToolUse command carries the deny document (the fail-open
            // hook's too — its exported escape hatch exits before the printf);
            // no other event has a deny channel and so carries none.
            let fail_open = FAIL_OPEN.contains(&name);
            assert_eq!(
                body.starts_with("export LOOM_GUARD_WIRING_FAILOPEN=1; "),
                event == "PreToolUse" && fail_open,
                "fail-open prefix of {event}/{name}"
            );
            if event == "PreToolUse" {
                let doc = deny_document(&command)
                    .unwrap_or_else(|| panic!("no parsable deny document in {command}"));
                assert_eq!(doc["hookSpecificOutput"]["hookEventName"], event);
                assert_eq!(doc["hookSpecificOutput"]["permissionDecision"], "deny");
                assert!(doc["hookSpecificOutput"]["permissionDecisionReason"]
                    .as_str()
                    .unwrap()
                    .contains(name));
                // #16394: the reason carries the launcher body's escaped target,
                // interpolated by the hook's own shell (empty unless dangling).
                assert!(
                    body.contains(
                        "${J:+ .loom/hooks is a DANGLING SYMLINK whose target is missing: $J -- \
                         restore that install or re-run scripts/install-loom.sh.}"
                    ),
                    "{command}"
                );
            } else {
                assert!(deny_document(&command).is_none(), "{event}/{name} must carry no decision");
            }
        }
    }

    /// #15741: both bare forms an earlier Loom writer emitted are upgraded in
    /// place, each to its own event's launcher command, with nothing duplicated
    /// and nothing reordered; a second pass changes nothing.
    #[test]
    fn bare_loom_commands_upgrade_in_place() {
        let before = r#"{"hooks":{
            "PreToolUse":[{"matcher":"Bash","hooks":[
              {"type":"command","command":"\"${CLAUDE_PROJECT_DIR}/.loom/hooks/guard-destructive.sh\""},
              {"type":"command","command":"${CLAUDE_PROJECT_DIR}/.loom/hooks/guard-loom-workflow.sh"}]}],
            "Stop":[{"matcher":"","hooks":[
              {"type":"command","command":"\"${CLAUDE_PROJECT_DIR}/.loom/hooks/guard-uncommitted-work.sh\""}]}]}}"#;
        let present = |n: &str| {
            matches!(
                n,
                "guard-destructive.sh" | "guard-loom-workflow.sh" | "guard-uncommitted-work.sh"
            )
        };
        let Wired::Changed(out) = wire(before, present) else {
            panic!("expected change")
        };
        let v: Value = serde_json::from_str(&out).unwrap();
        let bash = v["hooks"]["PreToolUse"][0]["hooks"].as_array().unwrap();
        assert_eq!(bash.len(), 2, "no duplicate appended");
        assert_eq!(
            bash[0]["command"],
            project_command("PreToolUse", "guard-destructive.sh"),
            "the quoted bare form is upgraded"
        );
        assert_eq!(
            bash[1]["command"],
            project_command("PreToolUse", "guard-loom-workflow.sh"),
            "the unquoted bare form is upgraded"
        );
        let stop = v["hooks"]["Stop"][0]["hooks"].as_array().unwrap();
        assert_eq!(stop.len(), 1, "upgraded in place, not duplicated");
        assert_eq!(
            stop[0]["command"],
            project_command("Stop", "guard-uncommitted-work.sh"),
            "the upgrade carries the entry's own event"
        );
        assert_eq!(
            v["hooks"].as_object().unwrap().keys().collect::<Vec<_>>(),
            ["PreToolUse", "Stop", "SubagentStop"]
        );
        assert_eq!(wire(&out, present), Wired::Unchanged, "a second pass is a no-op");
    }

    /// A project settings file as an earlier launcher writer left it: every
    /// table hook wired as `prior_project_commands(event, name)[generation]`.
    fn prior_launcher_install(generation: usize) -> String {
        let mut hooks = Map::new();
        for (event, matcher, name, timeout) in HOOKS {
            let mut hook = json!({
                "type": "command",
                "command": prior_project_commands(event, name)[generation],
            });
            if timeout.is_some() {
                hook["timeout"] = json!(10);
            }
            let slots = hooks
                .entry((*event).to_string())
                .or_insert_with(|| json!([]));
            let slots = slots.as_array_mut().unwrap();
            match slots.iter_mut().find(|s| s["matcher"] == *matcher) {
                Some(slot) => slot["hooks"].as_array_mut().unwrap().push(hook),
                None => slots.push(json!({"matcher": matcher, "hooks": [hook]})),
            }
        }
        json!({"permissions": {"allow": ["Bash(gh:*)"]}, "hooks": hooks}).to_string()
    }

    /// Run `command` from `cwd`, with `CLAUDE_PROJECT_DIR` set to `project_dir`
    /// (or removed when `None`) and an isolated `HOME`/`LOOM_HOME`, returning
    /// `(exit, stdout, stderr)`.
    fn run_command_at(
        cwd: &Path,
        project_dir: Option<&Path>,
        command: &str,
        env: &[(&str, &str)],
    ) -> (i32, String, String) {
        let mut cmd = Command::new("bash");
        cmd.arg("-c")
            .arg(command)
            .current_dir(cwd)
            .env_remove("LOOM_PROJECT_ROOT")
            .env_remove("LOOM_GUARD_WIRING_FAILOPEN")
            .env_remove("CLAUDE_PROJECT_DIR")
            .env("HOME", cwd.join("home"))
            .env("LOOM_HOME", cwd.join("loom-home"))
            .envs(env.iter().copied())
            .stdin(Stdio::null());
        if let Some(p) = project_dir {
            cmd.env("CLAUDE_PROJECT_DIR", p);
        }
        let out = cmd
            .output()
            .expect("bash is required for the provision-hooks.sh drift tests");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    /// Run `command` the way Claude Code does — from inside `dir`, with
    /// `CLAUDE_PROJECT_DIR` set to it and an isolated `HOME`/`LOOM_HOME` — and
    /// return `(exit, stdout, stderr)`.
    fn run_command(dir: &Path, command: &str, env: &[(&str, &str)]) -> (i32, String, String) {
        run_command_at(dir, Some(dir), command, env)
    }

    /// #16394, #16679, #16817: the entries earlier launcher generations wrote
    /// (pre-#16394, #16394..#16679, and #16677) are upgraded in place — with
    /// nothing duplicated or reordered; a launcher edited by one byte is the
    /// operator's and stays.
    #[test]
    fn prior_launcher_entries_upgrade_in_place() {
        for generation in [0, 1, 2, 3] {
            let before = prior_launcher_install(generation);
            let Wired::Changed(out) = wire(&before, all) else {
                panic!("expected change for prior generation {generation}")
            };
            assert_one_launcher_per_row(&out);
            let after: Value = serde_json::from_str(&out).unwrap();
            let before: Value = serde_json::from_str(&before).unwrap();
            assert_eq!(
                after["hooks"]
                    .as_object()
                    .unwrap()
                    .keys()
                    .collect::<Vec<_>>(),
                before["hooks"]
                    .as_object()
                    .unwrap()
                    .keys()
                    .collect::<Vec<_>>(),
                "event order preserved (generation {generation})"
            );
            for (event, entries) in before["hooks"].as_object().unwrap() {
                assert_eq!(
                    after["hooks"][event].as_array().unwrap().len(),
                    entries.as_array().unwrap().len(),
                    "no entry added or removed under {event} (generation {generation})"
                );
            }
            assert_eq!(after["permissions"], before["permissions"]);
            assert_eq!(wire(&out, all), Wired::Unchanged, "a second pass is a no-op");

            let mut edited =
                prior_project_commands("PreToolUse", "guard-destructive.sh")[generation].clone();
            edited.insert(8, ' ');
            let before = json!({"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[
                {"type":"command","command":edited}]}]}});
            assert_eq!(
                wire(&before.to_string(), |n| n == "guard-destructive.sh"),
                Wired::Unchanged,
                "a one-byte edit of prior generation {generation} is hand-written"
            );
        }
    }

    /// #16394: a `.loom/hooks` symlink whose target is gone — a linked install
    /// on a host whose link root is missing — is a broken install, not "not a
    /// Loom workspace". Every PreToolUse guard entry denies with a reason
    /// naming the missing target; the fail-open entry allows, still reported;
    /// a repo with no `.loom/hooks` entry at all stays silent.
    #[test]
    fn dangling_hooks_symlink_denies_naming_the_missing_target() {
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let loom_home = dir.path().join("loom-home");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&loom_home).unwrap();
        let init = |repo: &Path| {
            fs::create_dir_all(repo.join(".loom")).unwrap();
            assert!(Command::new("git")
                .args(["init", "-q"])
                .current_dir(repo)
                .status()
                .unwrap()
                .success());
        };
        // The target carries a space, a quote and a backslash: the inline body
        // escapes it for JSON with parameter expansion alone.
        let target = r#"/opt/2amlogic/loom/versions/0.20.68 "canary"\hooks"#;
        let linked = dir.path().join("linked");
        init(&linked);
        symlink(target, linked.join(".loom/hooks")).unwrap();

        let command = project_command("PreToolUse", "guard-destructive.sh");
        let (code, stdout, stderr) = run_command(&linked, &command, &[]);
        assert_eq!(code, 0, "a deny is a decision, never a non-zero exit");
        let doc: Value = serde_json::from_str(&stdout).expect("the deny document is valid JSON");
        assert_eq!(doc["hookSpecificOutput"]["hookEventName"], "PreToolUse");
        assert_eq!(doc["hookSpecificOutput"]["permissionDecision"], "deny");
        let reason = doc["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .unwrap();
        assert!(reason.contains("guard-destructive.sh"), "{reason}");
        assert!(
            reason.contains(&format!("DANGLING SYMLINK whose target is missing: {target}")),
            "{reason}"
        );
        assert!(
            stderr.contains("BROKEN GUARD INSTALL") && stderr.contains(target),
            "stderr names it too: {stderr}"
        );

        // Every PreToolUse guard in the table, not only the one above.
        for (event, _, name, _) in HOOKS {
            let (event, name) = (*event, *name);
            if event != "PreToolUse" || FAIL_OPEN.contains(&name) {
                continue;
            }
            let (_, stdout, _) = run_command(&linked, &project_command(event, name), &[]);
            let doc: Value =
                serde_json::from_str(&stdout).unwrap_or_else(|_| panic!("{name}: {stdout}"));
            assert_eq!(doc["hookSpecificOutput"]["permissionDecision"], "deny", "{name}");
            assert!(
                doc["hookSpecificOutput"]["permissionDecisionReason"]
                    .as_str()
                    .unwrap()
                    .contains(target),
                "{name}"
            );
        }

        // The escape hatch downgrades the deny; the report stays.
        let (_, stdout, stderr) =
            run_command(&linked, &command, &[("LOOM_GUARD_WIRING_FAILOPEN", "1")]);
        assert_eq!(stdout, "");
        assert!(stderr.contains("DANGLING SYMLINK") && stderr.contains(target), "{stderr}");

        // roll-pause.sh is not a guard: it allows, loudly.
        let (code, stdout, stderr) =
            run_command(&linked, &project_command("PreToolUse", "roll-pause.sh"), &[]);
        assert_eq!((code, stdout.as_str()), (0, ""));
        assert!(stderr.contains("DANGLING SYMLINK") && stderr.contains(target), "{stderr}");

        // A non-PreToolUse event has no deny channel: report and allow.
        let (code, stdout, stderr) =
            run_command(&linked, &project_command("Stop", "guard-uncommitted-work.sh"), &[]);
        assert_eq!((code, stdout.as_str()), (0, ""));
        assert!(stderr.contains("DANGLING SYMLINK"), "{stderr}");

        // No `.loom/hooks` entry at all — a copy-free repo, or one that never
        // installed Loom — is not this failure: silent allow, unchanged.
        let copy_free = dir.path().join("copy-free");
        let plain = dir.path().join("plain");
        init(&copy_free);
        init(&plain);
        for repo in [&copy_free, &plain] {
            for (event, _, name, _) in HOOKS {
                let (code, stdout, stderr) = run_command(repo, &project_command(event, name), &[]);
                assert_eq!((code, stdout.as_str(), stderr.as_str()), (0, "", ""), "{event}/{name}");
            }
        }
    }

    /// #16677: control characters (newline, tab, CR, backspace, formfeed,
    /// U+0001..U+001F, trailing newline) in a dangling `.loom/hooks` symlink
    /// target produce valid JSON in every PreToolUse deny decision and
    /// preserve the target path verbatim — on this host's `readlink(1)` and
    /// on macOS's, which appends its newline only to a target that does not
    /// already end in one (#16817).
    #[test]
    fn dangling_hooks_symlink_control_chars_emit_valid_json() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("home")).unwrap();
        fs::create_dir_all(dir.path().join("loom-home")).unwrap();
        let linked = dir.path().join("linked-ctrl");
        fs::create_dir_all(linked.join(".loom")).unwrap();
        assert!(Command::new("git")
            .args(["init", "-q"])
            .current_dir(&linked)
            .status()
            .unwrap()
            .success());

        let target = "/opt/loom/dir\nwith\ttab\rcr\x08bs\x0cff\x01soh\x1besc\x1fus\"q\\s\n";
        symlink(target, linked.join(".loom/hooks")).unwrap();

        let macos_env = macos_readlink_env(dir.path());
        let macos = [("BASH_ENV", macos_env.as_str())];
        let hosts: [(&str, &[(&str, &str)]); 2] = [
            ("this host's readlink(1)", &[]),
            ("macOS readlink(1)", &macos),
        ];
        for (host, env) in hosts {
            for (event, _, name, _) in HOOKS {
                let (event, name) = (*event, *name);
                if event != "PreToolUse" || FAIL_OPEN.contains(&name) {
                    continue;
                }
                let (code, stdout, stderr) =
                    run_command(&linked, &project_command(event, name), env);
                assert_eq!(code, 0, "{host}: {name}: deny must exit 0");
                let doc: Value = serde_json::from_str(&stdout)
                    .unwrap_or_else(|e| panic!("{host}: {name}: invalid JSON ({e}): {stdout}"));
                assert_eq!(
                    doc["hookSpecificOutput"]["permissionDecision"], "deny",
                    "{host}: {name}"
                );
                let reason = doc["hookSpecificOutput"]["permissionDecisionReason"]
                    .as_str()
                    .unwrap();
                assert!(
                    reason.contains(&format!("DANGLING SYMLINK whose target is missing: {target}")),
                    "{host}: {name}: expected target verbatim in reason: {reason:?}"
                );
                assert!(stderr.contains(target), "{host}: {name}: stderr names it too: {stderr}");
            }
        }

        // The emulation carries the real rule, not a no-op: every
        // non-interactive bash sources it, and under it the #16677 launcher —
        // a plain `readlink` plus a strip of "the tool's" newline — reports
        // the target without its last byte, the defect the current generation
        // closes.
        let priors = prior_project_commands("PreToolUse", "guard-destructive.sh");
        let prior = &priors[3];
        let shimmed = Command::new("bash")
            .args(["-c", "declare -F readlink"])
            .env("BASH_ENV", &macos_env)
            .output()
            .expect("bash is required for the provision-hooks.sh drift tests");
        assert_eq!(shimmed.stdout, b"readlink\n", "the macOS readlink shim is sourced");
        let (code, stdout, _) = run_command(&linked, prior, &macos);
        assert_eq!(code, 0, "the prior launcher exits 0");
        let reason = run_reason(&stdout)
            .unwrap_or_else(|| panic!("the prior launcher denied no reason: {stdout}"));
        assert!(
            !reason.contains(&format!("DANGLING SYMLINK whose target is missing: {target}")),
            "under macOS readlink(1) the #16677 launcher drops the target's last byte: {reason:?}"
        );
        assert!(
            reason.contains(&format!(
                "DANGLING SYMLINK whose target is missing: {}",
                target.strip_suffix('\n').unwrap()
            )),
            "{reason:?}"
        );
    }

    /// A `BASH_ENV` file: every non-interactive bash that starts with it
    /// sourced sees macOS `readlink(1)` semantics (#16817). macOS ships `stat`
    /// under the name, which appends its newline only to a target that does
    /// not already end in one; `-n` behaves as everywhere else.
    fn macos_readlink_env(dir: &Path) -> String {
        let shim = dir.join("macos-readlink.bash");
        fs::write(
            &shim,
            r#"readlink() {
    local nonl=0 out mark
    [[ "${1:-}" == -n ]] && nonl=1
    out="$(command readlink "$@" 2>/dev/null && printf '\001' || printf '\002')"
    mark="${out: -1}"
    out="${out%?}"
    if [[ "$mark" == $'\002' ]]; then return 1; fi
    if [[ "$nonl" -eq 0 ]]; then
        out="${out%$'\n'}"
        printf '%s' "$out"
        [[ "$out" == *$'\n' ]] || printf '\n'
    else
        printf '%s' "$out"
    fi
    return 0
}
"#,
        )
        .unwrap();
        shim.to_string_lossy().into_owned()
    }

    /// The `permissionDecisionReason` of the deny document on `stdout`.
    fn run_reason(stdout: &str) -> Option<String> {
        let doc: Value = serde_json::from_str(stdout).ok()?;
        doc["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .map(str::to_owned)
    }

    /// #16677, #16817: entries written by the #16394 (v0.20.78), #16679 and
    /// #16677 launchers upgrade in place to the current launcher without
    /// duplication.
    #[test]
    fn prior_16394_16679_and_16677_launcher_entries_upgrade_in_place() {
        for generation in [1, 2, 3] {
            let prior = &prior_project_commands("PreToolUse", "guard-destructive.sh")[generation];
            let before = json!({"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[
                {"type":"command","command":prior}]}]}})
            .to_string();
            let Wired::Changed(out) = wire(&before, |n| n == "guard-destructive.sh") else {
                panic!("expected prior generation {generation} launcher entry to upgrade")
            };
            let after: Value = serde_json::from_str(&out).unwrap();
            let list = after["hooks"]["PreToolUse"][0]["hooks"].as_array().unwrap();
            assert_eq!(list.len(), 1, "upgraded in place, not duplicated");
            assert_eq!(list[0]["command"], project_command("PreToolUse", "guard-destructive.sh"));
            assert_eq!(
                wire(&out, |n| n == "guard-destructive.sh"),
                Wired::Unchanged,
                "second pass is a no-op"
            );
        }
    }

    /// #15741: anything that is not one of Loom's own commands is the
    /// operator's. It still counts as wiring the hook (nothing is appended),
    /// but it is never rewritten.
    #[test]
    fn hand_written_variants_are_neither_upgraded_nor_duplicated() {
        let mut edited_launcher = project_command("PreToolUse", "guard-destructive.sh");
        edited_launcher.insert(8, ' ');
        for theirs in [
            "bash \"${CLAUDE_PROJECT_DIR}/.loom/hooks/guard-destructive.sh\"",
            "${CLAUDE_PROJECT_DIR}/.loom/hooks/guard-destructive.sh --verbose",
            "\"${CLAUDE_PROJECT_DIR}/.loom/hooks/guard-destructive.sh\" --verbose",
            ".loom/hooks/guard-destructive.sh",
            edited_launcher.as_str(),
        ] {
            let before = json!({"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[
                {"type":"command","command":theirs,"timeout":7}]}]}});
            let before = serde_json::to_string(&before).unwrap();
            assert_eq!(
                wire(&before, |n| n == "guard-destructive.sh"),
                Wired::Unchanged,
                "{theirs}"
            );
        }
    }

    /// #13959: a launcher-form entry of the timeout-bearing hook that lost (or
    /// never had) its bound gets it back, in place.
    #[test]
    fn launcher_entry_converges_to_the_table_timeout() {
        let command = project_command("SessionStart", "gh-front-env.sh");
        for stale in [None, Some(3)] {
            let mut hook = json!({"type": "command", "command": command, "status": "mine"});
            if let Some(t) = stale {
                hook["timeout"] = json!(t);
            }
            let before = json!({"hooks":{"SessionStart":[{"matcher":"","hooks":[hook]}]}});
            let before = serde_json::to_string(&before).unwrap();
            let Wired::Changed(out) = wire(&before, |n| n == "gh-front-env.sh") else {
                panic!("expected change for {before}")
            };
            let v: Value = serde_json::from_str(&out).unwrap();
            let hook = &v["hooks"]["SessionStart"][0]["hooks"][0];
            assert_eq!(hook["command"], command, "command untouched");
            assert_eq!(hook["timeout"], 10);
            assert_eq!(hook["status"], "mine", "the operator's other fields survive");
        }
    }

    /// #15741, #16394, #16679: the two writers are interchangeable. Over an
    /// install the earlier writers left — bare-form, the pre-#16394 launcher,
    /// or the #16394..#16679 launcher — whichever goes first, the other's pass
    /// on the result changes nothing — and either order leaves one launcher
    /// entry per (event, hook), with the table's timeout.
    #[test]
    fn the_two_writers_converge_on_the_same_entries() {
        for before in [
            bare_install(),
            prior_launcher_install(0),
            prior_launcher_install(1),
        ] {
            let rust_then_shell = TempDir::new().unwrap();
            let shell_then_rust = TempDir::new().unwrap();
            for dir in [rust_then_shell.path(), shell_then_rust.path()] {
                let hooks = dir.join(".loom/hooks");
                fs::create_dir_all(&hooks).unwrap();
                for (_, _, name, _) in HOOKS {
                    fs::write(hooks.join(name), "#!/bin/sh\n").unwrap();
                }
                fs::create_dir_all(dir.join(".claude")).unwrap();
                fs::write(dir.join(".claude/settings.json"), &before).unwrap();
            }

            // The daemon resync, then the installer: the installer's pass must
            // not add or change anything.
            let Wired::Changed(after_rust) = wire(&before, all) else {
                panic!("expected change")
            };
            fs::write(rust_then_shell.path().join(".claude/settings.json"), &after_rust).unwrap();
            let after_shell = shell_wire(rust_then_shell.path());
            assert_eq!(
                serde_json::from_str::<Value>(&after_shell).unwrap(),
                serde_json::from_str::<Value>(&after_rust).unwrap(),
                "the installer's pass over the daemon's output changed it"
            );
            assert_one_launcher_per_row(&after_rust);

            // The installer, then the daemon resync: the resync's pass is a
            // no-op.
            let after_shell = shell_wire(shell_then_rust.path());
            assert_eq!(
                wire(&after_shell, all),
                Wired::Unchanged,
                "the daemon's pass over the installer's output changed it"
            );
            assert_one_launcher_per_row(&after_shell);
        }
    }

    /// #16679: project hook commands anchor Git lookup to `CLAUDE_PROJECT_DIR`
    /// when set (including from an unrelated working repository, a project
    /// subdirectory, and a linked worktree), fall back to the working directory
    /// when unset, and keep the inline missing-launcher fallback anchored to
    /// the same project checkout.
    #[test]
    fn project_commands_anchor_to_claude_project_dir_and_preserve_fallbacks() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let project = base.join("project");
        let other = base.join("other");
        let linked = base.join("linked");
        let sub = project.join("a/b");
        let non_git = base.join("non-git-loom");
        let plain = base.join("plain");

        let git_in = |cwd: &Path, args: &[&str]| {
            let status = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .current_dir(cwd)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_COMMON_DIR")
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed in {}", cwd.display());
        };
        let write_stub = |path: &Path, body: &str, executable: bool| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
            let mode = if executable { 0o755 } else { 0o644 };
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        };
        let make_repo = |repo: &Path, marker: &str| {
            fs::create_dir_all(repo).unwrap();
            write_stub(
                &repo.join(".loom/hooks/hook-wiring.sh"),
                &format!(
                    "#!/usr/bin/env bash\nprintf '{marker}:%s:%s:%s\\n' \"$1\" \"$2\" \"$LOOM_PROJECT_ROOT\"\n"
                ),
                true,
            );
            git_in(repo, &["init", "-q"]);
            git_in(repo, &["add", "-A"]);
            git_in(repo, &["commit", "-q", "-m", "init"]);
        };

        make_repo(&project, "PROJECT");
        make_repo(&other, "DECOY");
        fs::create_dir_all(&sub).unwrap();
        git_in(
            &project,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "wt",
                linked.to_str().unwrap(),
            ],
        );
        fs::create_dir_all(&plain).unwrap();
        write_stub(
            &non_git.join(".loom/hooks/hook-wiring.sh"),
            "#!/usr/bin/env bash\nprintf 'NONGIT:%s:%s:%s\\n' \"$1\" \"$2\" \"$LOOM_PROJECT_ROOT\"\n",
            true,
        );

        let project_str = project.display().to_string();
        let non_git_str = non_git.display().to_string();

        // Every one of the 13 table commands selects the project launcher (never
        // the decoy's) across all four anchoring scenarios, plus unset fallback.
        for (event, _, name, _) in HOOKS {
            let cmd = project_command(event, name);
            let expected = format!("PROJECT:{event}:{name}:{project_str}");

            // 1. cwd drifted into an unrelated git repository with its own launcher.
            let (code, stdout, stderr) = run_command_at(&other, Some(&project), &cmd, &[]);
            assert_eq!(
                (code, stdout.trim(), stderr.as_str()),
                (0, expected.as_str(), ""),
                "other cwd: {event}/{name}"
            );

            // 2. cwd inside a project subdirectory (and CLAUDE_PROJECT_DIR as subdir).
            let (code, stdout, stderr) = run_command_at(&sub, Some(&project), &cmd, &[]);
            assert_eq!(
                (code, stdout.trim(), stderr.as_str()),
                (0, expected.as_str(), ""),
                "project subdir cwd: {event}/{name}"
            );
            let (code, stdout, stderr) = run_command_at(&other, Some(&sub), &cmd, &[]);
            assert_eq!(
                (code, stdout.trim(), stderr.as_str()),
                (0, expected.as_str(), ""),
                "project subdir anchor: {event}/{name}"
            );

            // 3. CLAUDE_PROJECT_DIR is a linked worktree while cwd is the other repo.
            let (code, stdout, stderr) = run_command_at(&other, Some(&linked), &cmd, &[]);
            assert_eq!(
                (code, stdout.trim(), stderr.as_str()),
                (0, expected.as_str(), ""),
                "linked worktree anchor: {event}/{name}"
            );

            // 4. CLAUDE_PROJECT_DIR unset -> working-directory fallback preserved
            //    from main checkout, subdirectory, and linked worktree.
            for (label, cwd) in [
                ("main", project.as_path()),
                ("subdir", sub.as_path()),
                ("linked", linked.as_path()),
            ] {
                let (code, stdout, stderr) = run_command_at(cwd, None, &cmd, &[]);
                assert_eq!(
                    (code, stdout.trim(), stderr.as_str()),
                    (0, expected.as_str(), ""),
                    "unset fallback ({label}): {event}/{name}"
                );
            }

            // 5. CLAUDE_PROJECT_DIR is a non-git Loom dir while cwd is the decoy git repo.
            let (code, stdout, stderr) = run_command_at(&other, Some(&non_git), &cmd, &[]);
            assert_eq!(
                (code, stdout.trim(), stderr.as_str()),
                (0, format!("NONGIT:{event}:{name}:{non_git_str}").as_str(), ""),
                "non-git project anchor: {event}/{name}"
            );

            // 6. CLAUDE_PROJECT_DIR is a non-Loom dir while cwd is the decoy Loom repo -> silent allow.
            let (code, stdout, stderr) = run_command_at(&other, Some(&plain), &cmd, &[]);
            assert_eq!(
                (code, stdout.as_str(), stderr.as_str()),
                (0, "", ""),
                "non-Loom project anchor: {event}/{name}"
            );
        }

        // Missing-launcher fallback stays anchored to CLAUDE_PROJECT_DIR even
        // when cwd is the unrelated decoy repo (which still HAS a launcher).
        fs::remove_file(project.join(".loom/hooks/hook-wiring.sh")).unwrap();
        write_stub(
            &project.join(".loom/hooks/guard-destructive.sh"),
            "#!/usr/bin/env bash\nprintf 'INLINE-EXEC:%s\\n' \"$LOOM_PROJECT_ROOT\"\n",
            true,
        );
        let guard_cmd = project_command("PreToolUse", "guard-destructive.sh");
        let (code, stdout, stderr) = run_command_at(&other, Some(&linked), &guard_cmd, &[]);
        assert_eq!(
            (code, stdout.trim(), stderr.as_str()),
            (0, format!("INLINE-EXEC:{project_str}").as_str(), ""),
            "missing launcher, executable inline guard runs from project main checkout"
        );

        // Non-executable inline guard still runs via bash from project checkout.
        fs::set_permissions(
            project.join(".loom/hooks/guard-destructive.sh"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let (code, stdout, stderr) = run_command_at(&other, Some(&linked), &guard_cmd, &[]);
        assert_eq!(
            (code, stdout.trim(), stderr.as_str()),
            (0, format!("INLINE-EXEC:{project_str}").as_str(), ""),
            "missing launcher, non-executable inline guard runs via bash from project main checkout"
        );

        // Both launcher and guard missing in project (decoy still intact): denies
        // naming the project path, never runs decoy.
        fs::remove_file(project.join(".loom/hooks/guard-destructive.sh")).unwrap();
        let (code, stdout, stderr) = run_command_at(&other, Some(&linked), &guard_cmd, &[]);
        assert_eq!(code, 0);
        let doc: Value = serde_json::from_str(&stdout).expect("deny decision JSON");
        assert_eq!(doc["hookSpecificOutput"]["permissionDecision"], "deny");
        assert!(
            stderr.contains(&format!("{project_str}/.loom/hooks/guard-destructive.sh")),
            "stderr names project path, not decoy: {stderr}"
        );
    }

    /// A declaration as a test reads it back: every lookalike a comment or a
    /// string can carry, and one of each literal the reader steps over.
    const DECLARED: &str = r###"
        //! `const BODY: &str = r##"doc"##;` is prose here.
        /* as is const HOOKS: &[(&str, &str, &str, Option<u64>)] = &[]; /* nested */ */
        const LOOKS_LIKE: &str = "const BODY: &str = r##\"in a string\"##;";
        const FAIL_OPEN: &[&str] = &["roll-pause.sh"];
        const BODY: &str = r##"body @EVENT@ @NAME@ @DENY@"##;
        const DENY: &str = r##"deny @EVENT@ @NAME@"##;
        const OLD_BODY: &str = "old \"quoted\" body @DENY@\n";
        const PRIOR_GENERATIONS: [(&str, &str); 1] = [(OLD_BODY, DENY)];
        pub(crate) const HOOKS: &[(&str, &str, &str, Option<u64>)] = &[
            ("PreToolUse", "Bash", "guard-x.sh", None),
            ("PreToolUse", "*", "roll-pause.sh", None),
            ("SessionStart", "", "gh-front-env.sh", Some(10)),
        ];
        fn irrelevant(bytes: &[u8], text: &str, flag: bool) -> char {
            let raw = br#"const HOOKS: &[(&str, &str, &str, Option<u64>)] = &[];"#;
            let c = c"const DENY: &str = \"c string\";";
            let lifetime: &'static str = "a lifetime: 'a and 'static";
            let ch = '\u{1F600}';
            let quoted = '\n';
            let r#type = 1.5f64 < 1_000u64;
            'label: loop { break 'label; }
            'z'
        }
    "###;

    /// #16951: a declaration is read from its tokens. Every lookalike above
    /// is ignored, escapes are resolved, the fail-open prefix and the deny
    /// document follow the row's event, and the prior generations are the
    /// commands of the constants the pairs name.
    #[test]
    fn a_declaration_is_read_from_its_tokens() {
        let declared = Wiring::parse(DECLARED).expect("a declaration");
        let [guard, pause, front] = declared.rows.as_slice() else {
            panic!("three rows");
        };
        assert_eq!(
            (guard.event.as_str(), guard.matcher.as_str(), guard.name.as_str(), guard.timeout),
            ("PreToolUse", "Bash", "guard-x.sh", None)
        );
        assert_eq!(
            guard.command,
            "bash -c 'body PreToolUse guard-x.sh deny PreToolUse guard-x.sh'"
        );
        assert_eq!(guard.priors, ["bash -c 'old \"quoted\" body deny PreToolUse guard-x.sh\n'"]);
        assert_eq!(
            pause.command,
            "bash -c 'export LOOM_GUARD_WIRING_FAILOPEN=1; body PreToolUse roll-pause.sh deny \
             PreToolUse roll-pause.sh'"
        );
        assert_eq!(
            (front.event.as_str(), front.matcher.as_str(), front.name.as_str(), front.timeout),
            ("SessionStart", "", "gh-front-env.sh", Some(10))
        );
        assert_eq!(front.command, "bash -c 'body SessionStart gh-front-env.sh '");
        assert_eq!(front.priors, ["bash -c 'old \"quoted\" body \n'"]);
        assert_eq!(
            declared.names().collect::<Vec<_>>(),
            ["guard-x.sh", "roll-pause.sh", "gh-front-env.sh"]
        );
    }

    /// #16951: a declaration missing anything, declaring it twice, or in any
    /// other shape is refused, naming what is wrong.
    #[test]
    fn anything_short_of_the_declaration_is_refused() {
        let body = r###"const BODY: &str = r##"body @EVENT@ @NAME@ @DENY@"##;"###;
        for (src, why) in [
            (String::new(), "`const BODY` is not declared"),
            ("const BODY: &str;".to_string(), "`const BODY` has no value"),
            ("const BODY: &str = ".to_string(), "`const BODY` does not end"),
            (
                DECLARED.replace("const DENY:", "const NO_DENY:"),
                "`const DENY` is not declared",
            ),
            (
                DECLARED.replace("const FAIL_OPEN:", "const NO_FAIL_OPEN:"),
                "`const FAIL_OPEN` is not declared",
            ),
            (
                DECLARED.replace("const PRIOR_GENERATIONS:", "const NO_GENERATIONS:"),
                "`const PRIOR_GENERATIONS` is not declared",
            ),
            (
                DECLARED.replace("const HOOKS:", "const NO_HOOKS:"),
                "`const HOOKS` is not declared",
            ),
            (
                format!("{DECLARED}\nconst BODY: &str = \"twice\";"),
                "`const BODY` appears twice",
            ),
            (
                DECLARED.replace(body, "const BODY: &str = concat!(\"a\", \"b\");"),
                "`const BODY` is not a string literal",
            ),
            (
                DECLARED.replace("(OLD_BODY, DENY)", "(MISSING, DENY)"),
                "`const MISSING` is not declared",
            ),
            (DECLARED.replace("guard-x.sh", "../guard-x.sh"), "a hook script is a file name"),
            (DECLARED.replace("Some(10)", "Some(\"ten\")"), "expected a number"),
            (DECLARED.replace("Some(10)", "10"), "a row's timeout"),
            (
                DECLARED.replace("\"roll-pause.sh\"", "roll-pause.sh"),
                "expected a string literal",
            ),
            (
                DECLARED.replace("&[\"roll-pause.sh\"]", "&[\"roll-pause.sh\" \"twice\"]"),
                "expected `]`",
            ),
            (
                DECLARED.replace("const BODY: &str", "static BODY: &str"),
                "`const BODY` is not declared",
            ),
            ("const BODY: &str = \"unterminated".to_string(), "unterminated"),
            ("const BODY: &str = r##\"unterminated".to_string(), "unterminated"),
            ("const BODY: &str = \"bad \\q escape\";".to_string(), "unsupported escape"),
            ("const BODY: &str = \"short \\x\";".to_string(), "unsupported escape"),
            ("const BODY: &str = r##\"cut\"#".to_string(), "unterminated raw string"),
            ("const BODY: &str = r##\"cut\"".to_string(), "unterminated raw string"),
            ("const X: char = '\\".to_string(), "unterminated character literal"),
            ("const X: char = '\\u".to_string(), "unterminated character literal"),
            ("/* never closed".to_string(), "unterminated block comment"),
        ] {
            let found = Wiring::parse(&src).expect_err("refused");
            assert!(found.contains(why), "{why}: {found}");
        }
    }

    /// #16951: this file is its own declaration. What a later daemon reads
    /// back from the tag is exactly what this one compiles, and wires the same.
    #[test]
    fn the_compiled_wiring_is_the_one_this_file_declares() {
        let declared =
            Wiring::parse(include_str!("hook_wiring.rs")).expect("this file declares the wiring");
        assert_eq!(&declared, Wiring::current());
        assert_eq!(declared.names().count(), HOOKS.len());
        let installed = [
            bare_install(),
            prior_launcher_install(0),
            prior_launcher_install(3),
        ];
        for before in ["not json", "[]", "{}", r#"{"hooks":{"Stop":{}}}"#]
            .iter()
            .map(ToString::to_string)
            .chain(installed)
        {
            assert_eq!(declared.wire(&before, all), wire(&before, all), "{before}");
        }
    }
}
