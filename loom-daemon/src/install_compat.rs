//! The installed-Loom / daemon compatibility contract (#10716, tracker #10698
//! decisions D3/D4).
//!
//! Each side declares what it needs from the other, so a version mismatch on
//! its own never decides anything:
//!
//! * the **installed Loom** (`.loom/install-metadata.json` on a repo's default
//!   branch) records `loom_version`, the release whose installed files these
//!   are, and `requires_daemon`, the oldest daemon those files work with;
//! * the **daemon** knows its running version (`CARGO_PKG_VERSION`) and
//!   [`SUPPORTS_INSTALLED`], the oldest installed Loom it still works with.
//!
//! [`classify`] turns one pair into a [`Compat`], the input to the workspace
//! states (W0-W4) the tracker defines. Nothing here acts on the result: the
//! resync (#10717, #10718) and the dispatch hold (#10719) do. The claims are
//! proven in CI by [`crate::install_compat_harness`] across adjacent releases.
//!
//! Both constants move only when a release breaks compatibility. Where and how
//! they are bumped is in `defaults/docs/release-cadence.md`
//! ("Compatibility contract").

use serde::Deserialize;
use std::fmt;
use std::path::Path;

/// The oldest installed Loom (`install-metadata.json` `loom_version`) this
/// daemon works with.
///
/// 0.19.175 is the first release whose installed watchdog delegates to
/// `loom-daemon daemon-watchdog`. The 0.19.174 watchdog still calls the
/// retired `peer-claims` subcommand.
///
/// It must name a release tag. `ci-daily.yml` (`Compatibility Floor`) runs
/// that release's installed files against today's daemon every day (#10868).
/// If that fails, raise this to the oldest release that passes, or restore
/// what the old files need (`defaults/docs/release-cadence.md`).
pub const SUPPORTS_INSTALLED: &str = "0.19.175";

/// The oldest daemon the installed files this release ships work with. The
/// install-metadata writers record it as `requires_daemon`.
///
/// It must be at least every hard `# requires-daemon: <sub> >= <version>`
/// floor in the shipped shell (`defaults/`); the CI harness and the unit test
/// `no_shipped_hard_floor_is_above_requires_daemon` both enforce that.
/// It is also at least the release that introduced every daemon subcommand
/// those files call: 0.19.1088 is the first release with `host-id` (#11530),
/// called by the host-export scripts (#10023); 0.19.1081 added `push-lease`
/// (#9487, #10771). 0.19.1146 is the first release whose `curation-complete`
/// applies `loom:curated` (#11676), called by `create-issue.sh` (#11787).
/// 0.19.1312 is the first release with the `resolve-role-model` subcommand
/// (#13956; 0.19.1311 was cut before the merge and lacks it), called by the
/// `resolve-role-model.sh` script-helper, whose hard
/// floor is the same release. 0.20.34 is the first release with
/// `session-exec claude-seat` (#14371, #15308; 0.20.33 lacks it), called by
/// `spawn-claude.sh` for an adopted Claude seat, whose hard floor is the same.
/// That call is a floor, not `optional`: a daemon as old as 0.20.33 can adopt
/// a seat (`accounts session start --provider claude`), and on such a daemon
/// it refuses the step with exit 78 instead of degrading.
/// No hard floor covers a verb a shipped role prompt calls directly
/// (`defaults/.claude/commands/loom/*.md`, `defaults/roles/minimal/*.md`), so
/// those are dated here instead:
/// 0.20.30 is the first release with `guide work-plan-splice` and
/// `guide work-plan-receipt`, which the Guide role runs (#14204, #14259), and
/// 0.20.34 the first with `forge workflow-secrets-check`, which the Champion
/// merge gate fails closed on (#14915, #15639). 0.20.58 is the first with
/// `branch-update apply`, which the Doctor prompt's update blocks call (#15913).
/// 0.20.62 is the first with `forge pr-stack`, which the Guide and Champion
/// prompts call (#15970). 0.20.84 is the first with `forge verdict-proof`,
/// which the Judge prompt's independent second review reads (#16709). It was
/// set provisionally to 0.20.83 (`VERSION` + 1, #14985), but v0.20.83 was cut
/// from the commit before #16723 merged, so it lacks the verb.
/// The protected-merge prompts (#16712) require `forge grant-widening`,
/// `forge revert-safety` and the configured-CI check. Their provisional floor
/// is 0.20.118 (`VERSION` + 1, #14985): v0.20.117 was published without them.
/// The Builder, Doctor, Judge, Sweep and cargo-target-isolation prompts call
/// `scratch dir` (#16718). Its floor is 0.20.99: versions 0.20.85 through
/// 0.20.98 were cut before #16735 merged and lack the subcommand. It was set
/// provisionally to 0.20.97 (`VERSION` + 1), but v0.20.97 and v0.20.98 were
/// cut from the commit before #16735 merged, so they lack the verb (#14985,
/// #16999).
/// The strict-base instructions in the Judge and Champion roles (#17231)
/// rely on `merge-pr merge-exec` updating a BEHIND branch. The older executor
/// holds indefinitely. The 0.20.121 build from main (fd239a566) still has
/// the 0.20.120 executor, making 0.20.122 the provisional floor (#14985).
/// The Guide role's Step 5 requires `guide create-docs-pr` (#15851), whose
/// floor (0.20.92) the same constant already covers.
/// A changed output contract counts like a new verb: 0.20.93 is the first
/// release whose `champion-hold ratification` answers `action=doctor` and
/// prints the `ee=` / `market=` / `gate=` columns that
/// `champion-ratification-hold.md` reads (#16715). An older daemon answers
/// `stands` for a head the ee key rejected. v0.20.93 through v0.20.98
/// shipped that prompt with `requires_daemon` 0.20.92, so a 0.20.92 host was
/// compatible with a 0.20.95 workspace and held a spec PR for six hours
/// (#17032). The value covers it; `requires_daemon_covers_the_ratification_handoff`
/// keeps it there.
/// The Champion merge-digest prompt calls `merge-pr aged-holds` (#17035).
/// Its floor is 0.20.107: releases 0.20.101 through 0.20.106 were all cut
/// before #17086 merged and lack the verb. It was set provisionally to
/// 0.20.106 (`VERSION` + 1, #14985), but that release was cut before the
/// merge (#17252). Corrected once the verb was on `main` under `VERSION`
/// 0.20.107, so every release from 0.20.107 on carries it.
/// `defaults/scripts/lib/sandbox-wrap.sh` calls `sandbox exec` (#17185) when
/// the opt-in sweep sandbox is on. Its floor is 0.20.109, the first release
/// cut after that verb merged (v0.20.108 and earlier lack it).
/// The Guide role's Step 3 depends on a changed contract of two `guide`
/// verbs (#17358): `work-plan-splice` records the `written` receipt with a
/// render hash it derives from the plan body it wrote, and
/// `work-plan-receipt record` refuses that outcome. A daemon of 0.20.122 or
/// older splices and records nothing, so the prompt that no longer records
/// `written` itself leaves a changed region unreceipted and Step 5 fails it
/// closed (#16079). Its floor is 0.20.123 (`VERSION` + 1, #14985), the
/// release this change ships as.
///
/// `resync-installed.sh` moves custom roles to `.loom-project/roles/`
/// (#16396). Daemon 0.20.93 is the first that reads the prompt and its
/// `suggestedModel` there. The direction B check runs the real migration
/// and verifies both lookups with the floor daemon before and after the
/// move (#16935).
/// The targeted Judge prompts (`defaults/roles/minimal/judge.md`,
/// `defaults/.claude/commands/loom/judge.md`, `judge-claim.md`) gate
/// protected-merge second-review claims with
/// `forge verdict-proof <PR> --protected-second-review` (#16709).
/// Daemon 0.20.139 shipped without the option, so the provisional floor is
/// 0.20.140 (`VERSION` + 1, #14985). Direction B probes the option at that floor.
/// The Champion prompt (`defaults/.claude/commands/loom/champion-pr-merge.md`)
/// calls `champion-hold capped-recovery` (#17447). Daemon 0.20.140 lacks the
/// verb, so the provisional floor is 0.20.141 (`VERSION` + 1, #14985).
/// The Guide prompt needs `guide work-plan-splice --if-changed --check`
/// (#17505). Daemon 0.20.151 lacks the conditional splice, so the
/// provisional floor is 0.20.152 (`VERSION` + 1, #14985).
/// The Champion prompt (`champion-protected-merge.md`) calls
/// `main-ci-watch register` (#16710). Its floor is 0.20.176: it was set
/// provisionally to 0.20.174 (`VERSION` + 1, #14985), but the prompt reached
/// `main` before its verb (#16776), and v0.20.174 and v0.20.175 were both cut
/// in between. Neither release carries the verb, so direction B failed against
/// the published v0.20.174 (#17754). The verb is on `main` under `VERSION`
/// 0.20.175, so every release from 0.20.176 on carries it.
/// The Champion prompt's Capped-PR Recovery Pass routes a held PR on
/// `champion-hold capped-routing` (#17616). Daemon 0.20.177 lacks the verb,
/// so the provisional floor is 0.20.178 (`VERSION` + 1, #14985).
/// The short Champion contract (`defaults/roles/minimal/champion.md`), the
/// one the default `auto` profile runs, gates every merge on
/// `champion-hold recency` (#17869). Daemon 0.20.188 lacks the verb, so the
/// provisional floor is 0.20.189 (`VERSION` + 1, #14985).
/// 0.20.217 first shipped `tokens current-name`. Without it,
/// `claude-wrapper.sh` cannot mark a failed account before rotating when
/// the launch omitted `LOOM_TOKEN_NAME` (#18132).
/// The Champion prompt's `read_ci_checks` calls `forge settle-checks`
/// (#18135). Daemon 0.20.218 lacks the verb, so the provisional floor is
/// 0.20.219 (`VERSION` + 1, #14985). The call itself degrades on an older
/// daemon (the rows stand as `gh` read them), but a prompt call has no
/// `optional` marker, and a Champion without the verb holds an approved PR
/// behind a finished check for as long as its head stands.
///
/// Keep this on one line in exactly this shape: the installer
/// (`scripts/install/loom-source-path.sh`) reads it from this file with
/// `sed`, because the tree it installs can be newer than any binary it has.
pub const REQUIRES_DAEMON: &str = "0.20.219";

/// Installed scripts advertise this contract so a daemon can reject an old
/// Builder recipe and helper before dispatch, without executing workspace code.
pub(crate) const STRICT_BUILDER_CAPABILITY: &str = "# loom:capability strict-builder-ownership";

pub(crate) fn require_builder_worktree(script: &Path) -> Result<(), String> {
    let source = std::fs::read_to_string(script).map_err(|err| {
        format!("cannot read Builder worktree helper {}: {err}", script.display())
    })?;
    if source.lines().any(|line| line == STRICT_BUILDER_CAPABILITY) {
        Ok(())
    } else {
        Err(format!(
            "{} lacks strict Builder ownership support; resync the installed Loom scripts before dispatch",
            script.display()
        ))
    }
}

// compat:invoked-files:begin
/// The installed files this daemon executes in a workspace. An installed tree
/// missing one of them cannot be dispatched into, whatever its version says.
///
/// The CI harness reads the list for an OLD daemon out of that release's copy
/// of this file, between the `compat:invoked-files` markers, so keep one
/// quoted path per line.
pub const DAEMON_INVOKED_INSTALLED_FILES: &[&str] = &[
    ".loom/scripts/spawn-worker.sh",
    ".loom/scripts/claude-wrapper.sh",
    ".loom/scripts/sweep-lease-publish.sh",
    ".loom/scripts/sweep-lease-renew.sh",
];
// compat:invoked-files:end

/// Where the installed Loom's metadata lives, relative to the repo root.
pub const INSTALL_METADATA_PATH: &str = ".loom/install-metadata.json";

/// A `MAJOR.MINOR.PATCH` release version. Strict on purpose: `"unknown"`, an
/// empty string or a pre-release suffix is not a version, and the classifier
/// treats it as "not recorded" rather than guessing an order for it.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct Version {
    /// Major component.
    pub major: u64,
    /// Minor component.
    pub minor: u64,
    /// Patch component.
    pub patch: u64,
}

impl Version {
    /// Parse `MAJOR.MINOR.PATCH`, with an optional leading `v` and surrounding
    /// whitespace. Anything else is `None`.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        let s = s.strip_prefix('v').unwrap_or(s);
        let mut parts = s.split('.');
        let mut next = || -> Option<u64> {
            let p = parts.next()?;
            if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            p.parse().ok()
        };
        let v = Self {
            major: next()?,
            minor: next()?,
            patch: next()?,
        };
        if parts.next().is_some() {
            return None;
        }
        Some(v)
    }

    /// The next patch release: what the post-merge bump of `VERSION` makes.
    #[must_use]
    pub fn next_patch(self) -> Self {
        Self {
            patch: self.patch + 1,
            ..self
        }
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// The contract fields of `.loom/install-metadata.json`. Every other key in
/// the file is ignored here. Both version fields are optional and default to
/// `None`, so metadata written before #10716 (no `requires_daemon`) still
/// parses. `held_back` is optional as well and defaults to no paths: the
/// resync adds it only when it withholds a file (#14434).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct InstallMeta {
    /// The release whose installed files these are: the repo's active version.
    #[serde(default)]
    pub loom_version: Option<String>,
    /// The oldest daemon these installed files work with.
    #[serde(default)]
    pub requires_daemon: Option<String>,
    /// Installed paths the last resync withheld because they looked like a
    /// local fix (#14434). Non-empty means `loom_version` names a release
    /// whose bytes these files do not match: the install is not current.
    #[serde(default)]
    pub held_back: Vec<String>,
}

impl InstallMeta {
    /// Parse the contents of an `install-metadata.json`.
    ///
    /// # Errors
    /// The text is not a JSON object; a version field is neither a string nor
    /// `null`; or `held_back` is present but is not an array of strings
    /// (`null` included). A version that is a string but not
    /// `MAJOR.MINOR.PATCH` is not an error: it parses, and [`classify`]
    /// treats it as not recorded.
    pub fn parse(json: &str) -> Result<Self, serde_json::Error> {
        Self::from_value(&serde_json::from_str(json)?)
    }

    pub(crate) fn from_value(value: &serde_json::Value) -> Result<Self, serde_json::Error> {
        // Via `Value` so a top-level array is refused: serde would otherwise
        // read `[]` as a struct with every field defaulted.
        if !value.is_object() {
            return Err(serde::de::Error::custom("install metadata is not a JSON object"));
        }
        Self::deserialize(value)
    }
}

/// What the daemon side brings to a classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DaemonCompat {
    /// The RUNNING daemon version, never the on-disk binary's.
    pub running: Version,
    /// The oldest installed Loom this daemon works with.
    pub supports_installed: Version,
    /// The fleet floor (`loom_min_version`), when one is set. An installed
    /// version below it is treated like one below `supports_installed`.
    pub floor: Option<Version>,
}

impl DaemonCompat {
    /// This binary's own side of the contract.
    ///
    /// `None` only if this crate's version or [`SUPPORTS_INSTALLED`] is not
    /// `MAJOR.MINOR.PATCH`, which a unit test rules out.
    #[must_use]
    pub fn this_binary(floor: Option<Version>) -> Option<Self> {
        Some(Self {
            running: Version::parse(env!("CARGO_PKG_VERSION"))?,
            supports_installed: Version::parse(SUPPORTS_INSTALLED)?,
            floor,
        })
    }
}

/// The classification of one installed Loom against one daemon. Each variant
/// is the input to one workspace state of tracker #10698:
///
/// | Variant | Workspace state | Dispatch |
/// |---|---|---|
/// | `Compatible` | W0 Current or W1 Stale (an installed-file diff decides) | yes |
/// | `ResyncOwed` | W1 Stale | yes |
/// | `InstalledTooOld` | W3 Too old | held |
/// | `NeedsNewerDaemon` | W4 Needs newer daemon | held |
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compat {
    /// Both claims are recorded and both hold.
    Compatible,
    /// A resync is owed, for one of two reasons:
    ///
    /// * No usable claim is recorded: `loom_version` or `requires_daemon` is
    ///   absent or not a version. Every install before #10716 lands here. It
    ///   keeps dispatching as today. The first resync that changes a file
    ///   writes the fields. One whose files already match the payload writes
    ///   `requires_daemon` alone, when the payload's floor is above what is
    ///   recorded ([`floor_owed`], #17974), and never `loom_version`, so an
    ///   install with no version on record stays `ResyncOwed` (#10718).
    /// * `held_back` is not empty (#14434): the last resync withheld those
    ///   paths as local fixes and still advanced `loom_version`, so the stamp
    ///   does not describe every installed file. Only a resync that holds
    ///   nothing back clears the field.
    ///
    /// [`classify`] reaches this variant only after ruling out
    /// [`Compat::NeedsNewerDaemon`] and [`Compat::InstalledTooOld`], which win
    /// whatever `held_back` says.
    ResyncOwed,
    /// The installed `loom_version` is below this daemon's
    /// `supports_installed`, or below the fleet floor.
    InstalledTooOld,
    /// The installed files' `requires_daemon` is above the running daemon.
    NeedsNewerDaemon,
}

/// Classify an installed Loom against a daemon. Pure.
///
/// Order matters, and each step is the conservative reading:
///
/// 1. `requires_daemon` above the running daemon wins over everything. The
///    files are ahead of this host; resyncing them from this daemon would be
///    a downgrade, which the fix-forward principle rules out.
/// 2. A recorded `loom_version` below `supports_installed` or the floor is
///    too old, whether or not `requires_daemon` was recorded. The migration
///    rule ("no `requires_daemon` means compatible but owed a resync") only
///    holds while the daemon still supports that version.
/// 3. Any claim missing or unparseable means a resync is owed, and so does a
///    non-empty `held_back` (#14434): the stamp advanced past a file the
///    resync withheld.
///
/// `Compatible` and `ResyncOwed` say nothing about the resync's direction.
/// A present but unparseable `requires_daemon` lands in `ResyncOwed`, and a
/// recorded `loom_version` above the running daemon is not checked here at
/// all. So the resync itself (#10717, #10718) must refuse whenever the
/// installed `loom_version` is above the running daemon, whatever
/// `requires_daemon` parses to: that resync would be the downgrade step 1
/// rules out.
#[must_use]
pub fn classify(installed: &InstallMeta, daemon: &DaemonCompat) -> Compat {
    let requires = installed
        .requires_daemon
        .as_deref()
        .and_then(Version::parse);
    let version = installed.loom_version.as_deref().and_then(Version::parse);

    if requires.is_some_and(|r| r > daemon.running) {
        return Compat::NeedsNewerDaemon;
    }
    if let Some(v) = version {
        let oldest = daemon
            .floor
            .map_or(daemon.supports_installed, |f| f.max(daemon.supports_installed));
        if v < oldest {
            return Compat::InstalledTooOld;
        }
    }
    if requires.is_none() || version.is_none() || !installed.held_back.is_empty() {
        return Compat::ResyncOwed;
    }
    Compat::Compatible
}

/// The `requires_daemon` a copy of the installed files must record once they
/// are known to equal a payload whose floor is `payload`: that floor when the
/// recorded one is absent or below it, `None` when the recorded one already
/// covers it. Pure.
///
/// A file-by-file match says the files need exactly what the payload's do,
/// so a recorded floor under it is stale, not a lesser need: the dispatch
/// hold reads the recorded floor, and a daemon between the two can be
/// dispatched into files it cannot run (#17974). Absent, empty and
/// `"unknown"` count as no floor, like everywhere in the contract.
///
/// Never below the recorded one. A floor above the payload's is the repo's
/// own claim (its files under `.loom/` may need a newer daemon than Loom's
/// do), and a value that cannot be ordered is refused by the resync gate
/// before anything is written, so callers pass a floor the gate accepted.
#[must_use]
pub fn floor_owed(recorded: Option<&str>, payload: Version) -> Option<Version> {
    match recorded.and_then(Version::parse) {
        Some(r) if r >= payload => None,
        _ => Some(payload),
    }
}

/// Read a repo's install metadata as it stands on its default branch, from
/// the local clone's remote-tracking ref (`origin/HEAD`, else `origin/main`).
/// The caller fetches first if it needs it current.
///
/// `Ok(None)` when the default branch has no `.loom/install-metadata.json`
/// (Loom is not installed there).
///
/// # Errors
/// No default-branch ref resolves, `git` cannot run, or the file is not
/// valid metadata JSON.
pub fn read_default_branch(repo_root: &Path) -> anyhow::Result<Option<InstallMeta>> {
    let branch = default_branch_ref(repo_root).ok_or_else(|| {
        anyhow::anyhow!(
            "no default branch ref (origin/HEAD or origin/main) in {}",
            repo_root.display()
        )
    })?;
    read_at_ref(repo_root, &branch)
}

/// Read the install metadata at an arbitrary git ref. `Ok(None)` when the
/// ref has no `.loom/install-metadata.json`.
///
/// # Errors
/// `git` cannot run, the ref does not resolve, or the file does not parse.
pub fn read_at_ref(repo_root: &Path, git_ref: &str) -> anyhow::Result<Option<InstallMeta>> {
    let spec = format!("{git_ref}:{INSTALL_METADATA_PATH}");
    let exists = git(repo_root, &["cat-file", "-e", &spec])?;
    if !exists.status.success() {
        let commit = git(
            repo_root,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{git_ref}^{{commit}}"),
            ],
        )?;
        anyhow::ensure!(
            commit.status.success(),
            "ref {git_ref} does not resolve in {}",
            repo_root.display()
        );
        return Ok(None);
    }
    let shown = git(repo_root, &["show", &spec])?;
    anyhow::ensure!(
        shown.status.success(),
        "git show {spec} failed: {}",
        String::from_utf8_lossy(&shown.stderr).trim()
    );
    let meta = InstallMeta::parse(&String::from_utf8_lossy(&shown.stdout))
        .map_err(|e| anyhow::anyhow!("{spec} is not valid install metadata: {e}"))?;
    Ok(Some(meta))
}

fn default_branch_ref(repo_root: &Path) -> Option<String> {
    if let Some(short) = crate::git_utils::remote_head_short(repo_root, "origin") {
        return Some(short);
    }
    let main = git(
        repo_root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "refs/remotes/origin/main",
        ],
    )
    .ok()?;
    main.status.success().then(|| "origin/main".to_string())
}

fn git(repo_root: &Path, args: &[&str]) -> anyhow::Result<std::process::Output> {
    crate::git_utils::git_run(repo_root, args)
        .map_err(|e| anyhow::anyhow!("could not run git: {e}"))
}

/// The schema version of [`capabilities_json`]. Bump when a key is removed or
/// changes meaning; adding a key does not.
pub const CAPABILITIES_SCHEMA_VERSION: u32 = 1;

/// The commands `loom-tools` serves, as typed after the binary name: the one
/// capability list (#14395). `capabilities --json` and `install-compat show
/// --json` both print it as `tools_commands`, so a wrapper asks the binary
/// what it serves and carries no list of its own.
///
/// Sub-verbs are listed only where the verb has sub-verbs (`forge`,
/// `forge merge-queue`, `forge parent`; every `merge-queue` verb is served
/// since #14520, `parent link` is not); the tests in
/// `src/bin/loom_tools.rs` and `src/cli/forge_read/tests.rs` fail when this
/// list and the clap tree disagree.
pub const TOOLS_COMMANDS: &[&str] = &[
    "strip-ansi",
    "checkpoint",
    "config",
    "release-fetch",
    "install-binary",
    "resync-payload",
    "resolve-model",
    "resolve-role-model",
    "capabilities",
    "champion-hold capped-recovery",
    "champion-hold capped-routing",
    "champion-hold classify",
    "champion-hold merge-failed-marker",
    "champion-hold recency",
    "champion-hold ratification",
    "champion-hold self-release-calibration",
    "curation-complete",
    "notify-cleared-blockers",
    "forge issue",
    "forge pr",
    "forge auth",
    "forge check-open-pr",
    "forge priority-labels",
    "forge rebase-guard",
    "forge pr-congestion",
    "forge pr-stack",
    "forge wait-checks",
    "forge check-claim",
    "forge check-branch",
    "forge tree-unchanged",
    "forge verdict-equivalent",
    "forge version-only-diff",
    "forge additive-migrations",
    "forge locked-deps-only",
    "forge grant-widening",
    "forge revert-safety",
    "forge resync-waiver",
    "forge suspect-critical-diff",
    "forge merge-method",
    "forge merge-config",
    // #14519: the shared non-queue writes.
    "forge comment",
    "forge create-issue",
    "forge rerun",
    "forge auto-merge",
    "forge disable-auto-merge",
    "forge verdict-labels",
    "forge verdict-reconcile",
    "forge verdict-lock",
    "forge doctor-handback",
    "forge journal-ci-refusal",
    "forge journal-pr-opened",
    "forge parent link",
    "forge merge-queue mode",
    "forge merge-queue preflight",
    "forge merge-queue status",
    "forge merge-queue forecast",
    "forge merge-queue enqueue",
    "forge merge-queue dequeue",
    "forge merge-queue reconcile",
    "forge merge-queue handoff",
    "forge merge-queue step",
    "forge merge-queue revoke",
    "forge merge-queue group-check",
    "forge merge-queue authorize-check",
    "forge token",
    "forge is-fleet",
    "forge trusted-comments",
    "forge promotion-author",
    "forge claim-liveness",
    "forge verdict-stale-notice",
    "forge verdict-body-check",
    "forge workflow-write-all-check",
    "forge workflow-secrets-check",
    "forge verdict-gate",
    "forge may-write",
    "forge calls",
    "forge identities",
    "forge parent body",
    "forge parent split-state",
    "forge dashboard-link",
    "park-record render",
    "park-record parse",
    "park-record apply",
    "park-record released",
    "park-record decision",
    "park-record guide-conflict-route",
    "park-record retract",
    "operator-decision validate",
    "operator-decision apply",
    "operator-decision resolve",
    "lease ensure",
    "lease publish",
    "lease fence",
    "lease co-occupancy",
    "lease release",
    "lease read",
    "lease renewer",
    "lease pr claim",
    "lease pr check",
    "lease pr fence",
    "lease pr release",
    // #14429: top-level reads and config inspection. The write forms inside
    // `labels`, `forge-probe` and `forge-inventory` refuse with exit 64
    // (#14396).
    "labels",
    "pr-queue",
    "premise-check",
    "duplicate-scan",
    "check-points-marker",
    "label-duplicates",
    "forge-probe",
    "forge-inventory",
    "affected-files",
    "check-stale-blocked",
    "skip-labels",
    "roles",
    "guards",
    "install-compat",
    "hooks-home",
    "claim",
    "worktree-lock",
    "worktree-remove",
    "worktree-link",
    "worktree-cleanup",
    "worktree-branch-conflict",
    "worktree-submodules",
    "worktree-closed-pr-branch",
    "worktree-sparse",
    "worktree-base",
    "worktree-check",
    "worktree-existing",
    "worktree-branch-reuse",
    "worktree-open-pr",
    // #14884: the session-mode gateway publisher. Daemon-free; `refresh`
    // gates on mode = session, `status`/`clean` run ungated.
    "gateway refresh",
    "gateway status",
    "gateway clean",
];

/// The identity of the installed-file payload this binary was built against:
/// the contract claims plus the daemon-invoked file list, in one string.
///
/// Two binaries built from the same payload report the same string whatever
/// their own versions are, so the shell side compares it for equality and
/// never orders it. A mismatch means the two disagree about what an installed
/// tree must look like, and nothing here picks a winner.
#[must_use]
pub fn payload_identity() -> String {
    format!(
        "supports_installed={SUPPORTS_INSTALLED};requires_daemon={REQUIRES_DAEMON};invoked_files={}",
        DAEMON_INVOKED_INSTALLED_FILES.join(",")
    )
}

/// This binary's side of the contract as one JSON object. The single source
/// for `loom-daemon install-compat show --json` and `loom-tools capabilities
/// --json`, so the two cannot drift: the wrappers never carry capability
/// rules of their own.
///
/// `installed` and `classification` are `null` unless an installed side was
/// read (`install-compat show --repo`).
#[must_use]
pub fn capabilities_json(
    daemon: &DaemonCompat,
    installed: Option<&InstallMeta>,
) -> serde_json::Value {
    serde_json::json!({
        "schema_version": CAPABILITIES_SCHEMA_VERSION,
        "running": daemon.running.to_string(),
        "supports_installed": SUPPORTS_INSTALLED,
        "requires_daemon": REQUIRES_DAEMON,
        "payload_identity": payload_identity(),
        "invoked_files": DAEMON_INVOKED_INSTALLED_FILES,
        "tools_commands": TOOLS_COMMANDS,
        "installed": installed.map(|m| serde_json::json!({
            "loom_version": m.loom_version,
            "requires_daemon": m.requires_daemon,
        })),
        "classification": installed.map(|m| format!("{:?}", classify(m, daemon))),
    })
}

#[cfg(test)]
mod tests;
