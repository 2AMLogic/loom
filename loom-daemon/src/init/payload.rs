//! The install payload of the RUNNING release, and the resync that diffs and
//! applies it (#10717, tracker #10698 Phase 3 step 2).
//!
//! # Where the files come from
//!
//! `build.rs` packs the tracked `defaults/` tree into a `.tar.zst` and this
//! module embeds it ([`Payload::embedded`]). A resync therefore installs the
//! files of the binary that is running, never `~/GitHub/loom`: the
//! release-download update path deliberately does not fast-forward that
//! checkout (`daemon_update/sync.rs`), so it can sit at any version. Nothing
//! here calls `resolve_defaults_path`, reads `.loom/loom-source-path`, or
//! consults `LOOM_MACHINE_CHECKOUT` / `LOOM_DAEMON_DEFAULTS_DIR`.
//!
//! # What "the installed files" are
//!
//! Exactly what `init` writes in [`super::install_payload_files`] (the README,
//! the rate card, `.loom/{roles,scripts,hooks,docs,runtimes}/`, the
//! `defaults/.loom/` walk) plus `.claude/commands/loom/`, which `init` copies
//! as part of `.claude/`. [`materialize_payload`] copies those surfaces of a
//! workspace into a staging tree, runs that same installer step over the
//! staging tree, and diffs the result against the workspace. So the ownership
//! rules (#5971: only Loom-owned files are ever removed), the internal skip
//! list and the executable bits are the installer's own.
//!
//! # The surfaces beyond the installer step
//!
//! `resync-installed.sh` refreshes more than the payload step writes. Those
//! surfaces, and the one table that names them, are in [`surfaces`] (#10895):
//! `.agents/skills/` (marker-gated), `.claude/README.md`,
//! `.github/CONFIGURATION.md`, `.claude/biome.jsonc`, the files of an existing
//! `.claude/agents/` directory (#11033), the Loom-managed block
//! of `.gitignore`, the two guides (`.loom/CLAUDE.md`, `.loom/AGENTS.md`,
//! written as their template renders, which depends on nothing per install)
//! and the retired-payload sweep. Each is a step over the same staging tree,
//! so it is diffed and applied like any payload file.
//!
//! Left to the installer and `resync-installed.sh`, deliberately
//! ([`surfaces::INSTALL_TIME_ONLY`]): consumer configuration
//! (`.loom/config.json`), the `package.json` stub's `version` removal, the
//! root `CLAUDE.md` header, the `merge=ours` driver and the forge label drift
//! check. The `.loom/.resync-in-progress` marker has no counterpart either:
//! [`apply`] records an interrupted run in the metadata instead, see below.
//!
//! # What a resync writes
//!
//! [`apply`] writes nothing at all when the diff is empty, and the diff is
//! empty only when nothing is owed: no file to write, no interrupted run to
//! stamp, and a recorded floor that covers the payload's. A non-empty diff
//! with a file writes exactly the added and changed files, deletes the
//! removed ones, and re-stamps `loom_version`, `loom_commit`,
//! `requires_daemon` and `last_resync` in `.loom/install-metadata.json`.
//! It also records the added and changed paths in `installed_files`, drops
//! the removed ones, so a file a resync adds can be retired by a later one,
//! and drops an entry whose file an earlier run already removed and that the
//! payload no longer ships (#16309) -- that prune alone makes a run
//! non-empty, so the manifest is reconciled even with no file to write. The
//! repo's own `.gitignore` is the exception: Loom merges a block into it and
//! never lists it as Loom-owned. Every other key is kept.
//!
//! # The floor travels with the files (#17974)
//!
//! Installed files that already equal the payload need exactly what the
//! payload's do, so `requires_daemon` has to be at least the payload's
//! ([`REQUIRES_DAEMON`]) whoever wrote the stamp: a workspace can be copied
//! together with a stale floor, and a daemon between the recorded floor and
//! the payload's clears the compatibility gate and is dispatched into files
//! it cannot run. When the file diff is empty, nothing is held,
//! and the recorded floor is absent or below the payload's, the diff owes
//! a floor repair ([`PayloadDiff::floor_pending`]). [`apply`] raises it in
//! one metadata rewrite, pruning retired manifest entries if any are left.
//! `loom_version` only moves if an earlier resync still owes its stamp.
//! A floor above the payload's is the repo's own claim and stays, on
//! this path and on the re-stamp.
//!
//! # A failed resync is retried
//!
//! The stamp is written last, so it never claims a release whose files are
//! not all there. Before the first file is touched, [`apply`] records
//! `resync_pending` in the metadata; the final stamp clears it. A run that
//! dies anywhere in between leaves the key behind, and the next
//! [`materialize_with`] reports a non-empty diff for it even if every file
//! already matches, so the stamp is always repaired.
//!
//! # Never a downgrade
//!
//! [`resync_gate`] refuses before anything is written when the workspace is
//! ahead of this daemon: its `requires_daemon` is above the running version
//! (W4), or its `loom_version` is (the repo was resynced by a newer host).
//! `classify` alone is not enough for the second case: a repo at 0.19.900
//! that requires 0.19.772 classifies as `Compatible` against a 0.19.880
//! daemon, and resyncing it from this payload would roll it back. Both
//! refusals are the "repo ahead of daemon" input the claim (#10718) and the
//! dispatch hold (#10719, D1) act on.
//!
//! A recorded version that does not parse (`0.20.0-rc1`) is refused too: it
//! cannot be ordered against this daemon, so it could be newer. Only an
//! absent, empty or `"unknown"` value counts as "not recorded".
//!
//! An interrupted resync is covered too. `loom_version` is stamped last, so a
//! tree a NEWER daemon was part-way through still shows the old version;
//! [`gate_metadata`] reads the `resync_pending` target and refuses when it is
//! above this daemon, so an older host never completes (and so rolls back) a
//! newer host's partial apply.
//!
//! # Only an official release build resyncs
//!
//! `build.rs` packs whatever tree it is run in, so a developer's build or a
//! feature branch's embeds files that are no release, even from a clean
//! checkout. [`Stamp::this_binary`] sets `release_build` only for a binary the
//! release workflow built and whose release tag the forge confirmed
//! ([`crate::release_provenance`]); the gate refuses every other payload.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use tempfile::TempDir;

pub(crate) mod labels_block;
pub(crate) mod linked_roots;
pub mod standalone;
pub(crate) mod surfaces;

use super::file_ops::force_merge_dir_with_report_filtered;
use super::repo_owned::OwnershipBoundary;
use super::scaffolding::{load_internal_skip_list, AGENTS_HOOKS_JSON_REL};
use super::{install_payload_files, is_transient_artifact, InitReport, LOOM_TREE_SCAFFOLDED_FILES};
use crate::fs_util::write_atomic_in_existing_dir;
use crate::install_compat::{
    classify, floor_owed, Compat, DaemonCompat, InstallMeta, Version, INSTALL_METADATA_PATH,
    REQUIRES_DAEMON,
};

/// The packed `defaults/` tree this binary was built from (see `build.rs`).
static EMBEDDED_PAYLOAD: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/install-payload.tar.zst"));

/// The packed `defaults/` tree itself, for [`crate::hooks_home`], which
/// unpacks the hook-runtime part of it for the sessions this daemon spawns.
#[must_use]
pub fn embedded_archive() -> &'static [u8] {
    EMBEDDED_PAYLOAD
}

/// The `.loom/` directories [`super::install_payload_files`] syncs by name.
/// `payload_surface_covers_everything_the_installer_writes` (tests) fails if
/// that step starts writing somewhere [`surface_roots`] does not look.
const MANAGED_DIRS: &[&str] = &["roles", "scripts", "hooks", "docs", "runtimes"];

/// Slash commands: copied by `init` as part of `.claude/`, and the one
/// `.claude/` surface that is pure payload.
const COMMANDS_DIR: &str = ".claude/commands/loom";

/// The pin file. Copied into staging (ownership evidence) but never diffed.
const RESYNC_IGNORE_PATH: &str = ".loom/resync-ignore";

/// The metadata key recording a version stamp held back because a payload
/// tree sits behind a symlink the resync cannot write through (#11426).
const HELD_KEY: &str = "resync_held";

/// The values a resync stamps into `install-metadata.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamp {
    /// The release whose files these are: the running daemon's version.
    pub version: Version,
    /// Full 40-hex source commit, when the build knew it. `None` leaves the
    /// recorded `loom_commit` alone rather than writing `"unknown"` (#9613).
    pub commit: Option<String>,
    /// The oldest daemon these files work with.
    pub requires_daemon: String,
    /// The payload is an official release's: the binary was built by the
    /// release workflow for `v<version>`, and the forge confirmed that tag
    /// names `commit` ([`crate::release_provenance`]). False for every other
    /// build (a developer's, a feature branch's, CI's), and for a release
    /// build whose tag has not been confirmed yet; such a payload is never
    /// applied.
    pub release_build: bool,
}

impl Stamp {
    /// This binary's stamp. `None` only if the crate version is not
    /// `MAJOR.MINOR.PATCH`, which `install_compat`'s tests rule out.
    #[must_use]
    pub fn this_binary() -> Option<Self> {
        let full = crate::self_update::BUILT_COMMIT_FULL;
        let commit = (full.len() == 40 && full.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| full.to_string());
        Some(Self {
            version: Version::parse(env!("CARGO_PKG_VERSION"))?,
            commit,
            requires_daemon: REQUIRES_DAEMON.to_string(),
            release_build: crate::release_provenance::is_verified(),
        })
    }
}

/// An installable `defaults/` tree on disk, and the stamp it installs as.
#[derive(Debug)]
pub struct Payload {
    /// Keeps the unpacked tree alive; `None` for a caller-owned tree.
    _dir: Option<TempDir>,
    defaults: PathBuf,
    stamp: Stamp,
}

impl Payload {
    /// Unpack the payload embedded in this binary into a private temp dir.
    ///
    /// # Errors
    /// The temp dir cannot be created, or the embedded archive does not
    /// unpack (a build defect).
    pub fn embedded() -> Result<Self> {
        let stamp = Stamp::this_binary().ok_or_else(|| anyhow!("crate version is not X.Y.Z"))?;
        let dir = tempfile::Builder::new()
            .prefix("loom-payload-")
            .tempdir()
            .context("create the payload temp dir")?;
        let tar = zstd::decode_all(EMBEDDED_PAYLOAD).context("decompress the embedded payload")?;
        let mut archive = tar::Archive::new(tar.as_slice());
        archive.set_preserve_permissions(true);
        archive.set_preserve_mtime(false);
        archive
            .unpack(dir.path())
            .context("unpack the embedded payload")?;
        let defaults = dir.path().join("defaults");
        anyhow::ensure!(defaults.is_dir(), "the embedded payload has no defaults/ tree");
        Ok(Self {
            _dir: Some(dir),
            defaults,
            stamp,
        })
    }

    /// A payload rooted at an existing `defaults/`-shaped tree. For tests and
    /// for callers that already hold an unpacked payload.
    #[must_use]
    pub fn from_defaults(defaults: PathBuf, stamp: Stamp) -> Self {
        Self {
            _dir: None,
            defaults,
            stamp,
        }
    }

    /// The `defaults/` root of this payload.
    #[must_use]
    pub fn defaults(&self) -> &Path {
        &self.defaults
    }

    /// The stamp this payload installs as.
    #[must_use]
    pub fn stamp(&self) -> &Stamp {
        &self.stamp
    }
}

/// What a resync would change in a workspace. Paths are repo-relative,
/// sorted. Holds the staged files until [`apply`] has copied them.
#[derive(Debug)]
pub struct PayloadDiff {
    /// In the payload, not in the workspace.
    pub added: Vec<String>,
    /// In both, with different bytes or a different executable bit.
    pub changed: Vec<String>,
    /// Loom-owned files in the workspace that the payload no longer ships.
    pub removed: Vec<String>,
    /// `installed_files` entries whose file an earlier run already removed
    /// and for which this resync staged nothing (#16309). No file is touched
    /// for them; the entries are dropped when the metadata is re-stamped.
    pub stale: Vec<String>,
    /// An earlier resync of this workspace did not finish (its metadata still
    /// carries `resync_pending`), so the stamp is owed even with no file left
    /// to write.
    stamp_pending: bool,
    /// The `requires_daemon` the metadata owes (#17974): set when no file
    /// differs and nothing is held, and the recorded floor is absent or
    /// below the payload's.
    floor: Option<Version>,
    stamp: Stamp,
    staging: TempDir,
    /// Installed files the diff found equal to the payload's. [`apply`]
    /// compares them again under the lock before a metadata-only write.
    matched: Vec<String>,
    /// Surfaces left exactly as the workspace has them because their own
    /// file there is unusable. None is in the lists above. The caller that
    /// knows which repo this is reports them
    /// ([`surfaces::log_skipped_once`]).
    pub(crate) skipped_surfaces: Vec<surfaces::Skipped>,
    /// Roots resynced at a real path because a directory above them is a
    /// symlink into the repo (#11426): `(logical, real)`. The lists above
    /// hold the real paths; `installed_files` records the logical ones.
    aliases: Vec<(String, String)>,
    /// Payload trees (`.loom`, `.claude/commands/loom`) skipped because a
    /// directory above them is a symlink out of the repo, or dangles. While
    /// any is held, [`apply`] does not advance the version stamp (#11426).
    held: Vec<String>,
}

impl PayloadDiff {
    /// Nothing to write: no file would change, no interrupted resync left
    /// the stamp owed, and the recorded floor covers the payload's.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.added.is_empty()
            && self.changed.is_empty()
            && self.removed.is_empty()
            && self.stale.is_empty()
            && !self.stamp_pending
            && self.floor.is_none()
    }

    /// An earlier resync was interrupted and this diff completes it.
    #[must_use]
    pub fn stamp_pending(&self) -> bool {
        self.stamp_pending
    }

    /// The `requires_daemon` the metadata must record but does not
    /// (#17974): the payload's floor, over installed files that already
    /// equal it. Set only when no file differs and no payload tree is held,
    /// so [`apply`] can persist it along with any other metadata repair.
    #[must_use]
    pub fn floor_pending(&self) -> Option<Version> {
        self.floor
    }

    /// The payload can be stamped without writing any installed file.
    fn matches_payload(&self) -> bool {
        self.added.is_empty()
            && self.changed.is_empty()
            && self.removed.is_empty()
            && self.held.is_empty()
    }

    /// The stamp [`apply`] would write.
    #[must_use]
    pub fn stamp(&self) -> &Stamp {
        &self.stamp
    }

    /// Payload trees this resync cannot reach (see [`Self::held`]).
    #[must_use]
    pub fn held_roots(&self) -> &[String] {
        &self.held
    }

    /// The path `installed_files` records for a diff path: the logical one
    /// for a file resynced through an in-repo symlink.
    fn logical_path(&self, rel: &str) -> String {
        for (logical, real) in &self.aliases {
            if let Some(rest) = rel.strip_prefix(real.as_str()) {
                if rest.is_empty() || rest.starts_with('/') {
                    return format!("{logical}{rest}");
                }
            }
        }
        rel.to_string()
    }
}

/// Why a resync refused to touch a workspace. Nothing is written in any case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResyncRefusal {
    /// The workspace has no `.loom/install-metadata.json`: Loom is not
    /// installed there, so there is nothing to resync.
    NotInstalled,
    /// The metadata exists but does not parse.
    UnreadableMetadata(String),
    /// The Loom source checkout installs from its own `defaults/` (dogfood
    /// symlinks); a resync never writes there.
    LoomSourceRepo,
    /// This daemon is not a verified official release build
    /// ([`crate::release_provenance`]), so its embedded payload is not known
    /// to be the files of any release.
    NotAReleaseBuild,
    /// A contract field holds a value that is not `MAJOR.MINOR.PATCH` (for
    /// example `0.20.0-rc1`). It cannot be ordered against this daemon, so it
    /// may be newer; refusing is the only answer that never downgrades.
    UnrecognizedVersion {
        /// `loom_version` or `requires_daemon`.
        field: &'static str,
        /// The recorded value, verbatim.
        value: String,
    },
    /// The installed files declare a `requires_daemon` above this daemon
    /// (W4). The host has to roll forward first.
    NeedsNewerDaemon {
        /// The installed files' `requires_daemon`.
        requires: Version,
        /// This daemon's running version.
        running: Version,
    },
    /// The installed `loom_version` is above this daemon's: a newer host
    /// already resynced it, and this payload would roll it back. Fix-forward
    /// (#10698) never downgrades a repo; the host has to roll forward first
    /// (D1, `repo_ahead_target`).
    RepoAheadOfDaemon {
        /// The installed `loom_version`.
        installed: Version,
        /// This daemon's running version.
        running: Version,
    },
    /// A NEWER daemon started a resync here and did not finish it: the
    /// metadata's `resync_pending` names a version above this daemon's. Some
    /// of that release's files may already be in place while `loom_version`
    /// still shows the old one, so completing the run from this payload would
    /// roll them back (#10718).
    PendingAheadOfDaemon {
        /// The version the interrupted resync was installing.
        pending: Version,
        /// This daemon's running version.
        running: Version,
    },
    /// The workspace is a linked consumer (#16389): its installed files are
    /// the host's own, reached through the symlinks its marker lists, so a
    /// resync of this payload has nothing to write there and must not add a
    /// copy. `problems` names what is wrong with the layout
    /// (`linked_roots::LinkedInstall::drift`): a link that is a
    /// real directory (partially linked), missing, dangling or pointing
    /// outside the channel, or a `layout_version` the host channel no longer
    /// has. Empty when the layout is intact.
    Linked {
        /// The consumer's `layout_version`, when it records a valid one.
        layout: Option<u64>,
        /// What is wrong with the layout, one line each.
        problems: Vec<String>,
    },
}

impl ResyncRefusal {
    /// True for the "repo ahead of daemon" refusals: a resync from this
    /// payload would downgrade the workspace, so none is attempted.
    ///
    /// This is not the dispatch hold's test, and not the roll demand's
    /// ([`crate::workspace_hold::decide_hold`], #10719). Of the three, only
    /// [`Self::NeedsNewerDaemon`] holds dispatch as `daemon-too-old` and asks
    /// for a roll. [`Self::RepoAheadOfDaemon`] is compatible: no hold, no
    /// roll. [`Self::PendingAheadOfDaemon`] holds dispatch and asks for no
    /// roll. [`Self::UnrecognizedVersion`] is not in this set, yet holds,
    /// because it may need a newer daemon; it asks for a roll only when its
    /// `requires_daemon` is above this daemon, or names nothing that parses
    /// ([`crate::workspace_hold::demanded`]).
    #[must_use]
    pub fn repo_ahead_of_daemon(&self) -> bool {
        matches!(
            self,
            Self::NeedsNewerDaemon { .. }
                | Self::RepoAheadOfDaemon { .. }
                | Self::PendingAheadOfDaemon { .. }
        )
    }
}

impl std::fmt::Display for ResyncRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotInstalled => write!(f, "Loom is not installed (no {INSTALL_METADATA_PATH})"),
            Self::UnreadableMetadata(e) => write!(f, "{INSTALL_METADATA_PATH} is unreadable: {e}"),
            Self::LoomSourceRepo => write!(f, "the Loom source checkout is never resynced"),
            Self::NotAReleaseBuild => write!(
                f,
                "this daemon is not a verified official release build; its payload is never \
                 applied"
            ),
            Self::UnrecognizedVersion { field, value } => write!(
                f,
                "installed {field} {value:?} is not MAJOR.MINOR.PATCH; it may be newer than \
                 this daemon"
            ),
            Self::NeedsNewerDaemon { requires, running } => write!(
                f,
                "repo ahead of daemon: installed files require daemon {requires}, running {running}"
            ),
            Self::RepoAheadOfDaemon { installed, running } => write!(
                f,
                "repo ahead of daemon: installed loom_version {installed} is newer than running \
                 {running}; resyncing would downgrade it"
            ),
            Self::PendingAheadOfDaemon { pending, running } => write!(
                f,
                "repo ahead of daemon: a resync to {pending} was interrupted here and this \
                 daemon runs {running}; completing it from this payload would downgrade it"
            ),
            Self::Linked {
                layout: Some(layout),
                problems,
            } if problems.is_empty() => write!(
                f,
                "linked install (layout {layout}): the installed files are the host's, reached \
                 through symlinks, so no resync applies"
            ),
            Self::Linked { problems, .. } => write!(
                f,
                "linked install, which a resync must not overwrite: {}",
                problems.join("; ")
            ),
        }
    }
}

/// The result of [`apply`] / [`resync_workspace_with`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResyncOutcome {
    /// Refused before writing anything.
    Refused(ResyncRefusal),
    /// Nothing is owed: the installed files equal this payload and the
    /// recorded floor covers it. Nothing was written.
    Unchanged,
    /// The installed files already equal this payload and `requires_daemon`
    /// was raised (#17974). The version stamp is unchanged. Any retired
    /// manifest entries were pruned in the same metadata edit.
    FloorRaised {
        /// The floor now recorded: the payload's.
        to: Version,
    },
    /// An earlier resync wrote all the files and only its stamp was owed.
    StampRecovered {
        /// The floor raised while completing the stamp, if it was stale.
        floor: Option<Version>,
    },
    /// The diff was applied. `written` is every repo-relative path touched
    /// (created, overwritten or deleted), metadata last.
    Applied {
        /// Sorted payload paths, then `.loom/install-metadata.json`.
        written: Vec<String>,
    },
}

/// May a payload of version `running` be applied over `installed`? Pure.
///
/// `Ok` carries the classification for the caller's W state. A `loom_version`
/// that is absent, empty or `"unknown"` is the migration case (`ResyncOwed`)
/// and proceeds: there is no recorded version to be ahead of.
///
/// # Errors
/// The refusal, when the workspace is ahead of this daemon, or records a
/// version that cannot be ordered against it.
pub fn resync_gate(
    installed: &InstallMeta,
    daemon: &DaemonCompat,
) -> Result<Compat, ResyncRefusal> {
    for (field, recorded) in [
        ("loom_version", &installed.loom_version),
        ("requires_daemon", &installed.requires_daemon),
    ] {
        let Some(value) = recorded.as_deref() else {
            continue;
        };
        let trimmed = value.trim();
        if !trimmed.is_empty() && trimmed != "unknown" && Version::parse(trimmed).is_none() {
            return Err(ResyncRefusal::UnrecognizedVersion {
                field,
                value: value.to_string(),
            });
        }
    }
    let compat = classify(installed, daemon);
    if compat == Compat::NeedsNewerDaemon {
        // `classify` only returns this for a parsed `requires_daemon`.
        let requires = installed
            .requires_daemon
            .as_deref()
            .and_then(Version::parse)
            .unwrap_or(daemon.running);
        return Err(ResyncRefusal::NeedsNewerDaemon {
            requires,
            running: daemon.running,
        });
    }
    if let Some(v) = installed.loom_version.as_deref().and_then(Version::parse) {
        if v > daemon.running {
            return Err(ResyncRefusal::RepoAheadOfDaemon {
                installed: v,
                running: daemon.running,
            });
        }
    }
    Ok(compat)
}

/// [`resync_gate`] over the raw text of an `install-metadata.json`, plus the
/// one check that needs a key [`InstallMeta`] does not carry: an interrupted
/// resync (`resync_pending`) that a NEWER daemon started is refused, because
/// `loom_version` is stamped last and so still shows the old release while
/// some of the newer files are already in place. A linked consumer (#16389)
/// is refused before any version is ordered: its marker carries none, and
/// its files are the host's ([`ResyncRefusal::Linked`]). The marker alone is
/// read here; the links are a checkout's or a commit's, and the caller that
/// holds one looks at those. Pure.
///
/// # Errors
/// The refusal: unparseable metadata, anything [`resync_gate`] refuses, or a
/// pending resync this daemon cannot be ordered at or above.
pub fn gate_metadata(raw: &str, daemon: &DaemonCompat) -> Result<Compat, ResyncRefusal> {
    let metadata = serde_json::from_str::<Value>(raw)
        .map_err(|e| ResyncRefusal::UnreadableMetadata(e.to_string()))?;
    let installed = InstallMeta::from_value(&metadata)
        .map_err(|e| ResyncRefusal::UnreadableMetadata(e.to_string()))?;
    if let Some(linked) = linked_roots::LinkedInstall::from_metadata(raw) {
        return Err(ResyncRefusal::Linked {
            layout: linked.layout_version,
            problems: linked.metadata_problems(),
        });
    }
    // A newer stamp does not show that the resync behind it finished: the
    // marker is still read, and an interrupted newer one is refused as such.
    let gated = resync_gate(&installed, daemon);
    if !matches!(gated, Ok(_) | Err(ResyncRefusal::RepoAheadOfDaemon { .. })) {
        return gated;
    }
    match pending_resync(&metadata) {
        None => gated,
        Some(Value::String(s)) => match Version::parse(s) {
            Some(v) if v > daemon.running => Err(ResyncRefusal::PendingAheadOfDaemon {
                pending: v,
                running: daemon.running,
            }),
            Some(_) => gated,
            None => Err(ResyncRefusal::UnrecognizedVersion {
                field: PENDING_KEY,
                value: s.clone(),
            }),
        },
        Some(other) => Err(ResyncRefusal::UnrecognizedVersion {
            field: PENDING_KEY,
            value: other.to_string(),
        }),
    }
}

/// Stage this binary's embedded payload against `dest` and report the diff.
/// Writes only to a private temp dir; `dest` is not touched.
///
/// # Errors
/// The payload cannot be unpacked, or staging / reading `dest` fails.
pub fn materialize_payload(dest: &Path) -> Result<PayloadDiff> {
    materialize_with(&Payload::embedded()?, dest)
}

/// [`materialize_payload`] for an explicit payload.
///
/// # Errors
/// Staging or reading `dest` fails, or the installer step fails.
pub fn materialize_with(payload: &Payload, dest: &Path) -> Result<PayloadDiff> {
    let staging = tempfile::Builder::new()
        .prefix("loom-resync-staging-")
        .tempdir()
        .context("create the resync staging dir")?;
    let stage = staging.path();
    let roots = resync_roots(payload.defaults());

    // Seed staging with the workspace's current surfaces plus the ownership
    // evidence, so the installer's ownership-gated clean sees what it would
    // see in the workspace itself. Symlinks are never copied (a dogfood
    // symlink would make the installer write through it, out of staging) and
    // their paths are left out of the diff.
    let mut excluded: Vec<String> = Vec::new();
    // Roots behind a symlinked directory (#11426): one that resolves inside
    // the repo is staged at its logical path (where the installer writes it)
    // but read from, diffed against and written to its real path; one that
    // cannot be reached is skipped and reported.
    let mut aliases: Vec<(String, String)> = Vec::new();
    let mut skipped_surfaces = Vec::new();
    let mut held: Vec<String> = Vec::new();
    for rel in roots
        .iter()
        .map(String::as_str)
        .chain([INSTALL_METADATA_PATH, RESYNC_IGNORE_PATH])
    {
        let location = linked_roots::locate(dest, rel);
        // Antigravity hook bundles can be local to the checkout. Exclude the
        // entire root before seeding so a skipped copy cannot become a removal.
        if rel == AGENTS_HOOKS_JSON_REL
            && (!matches!(location, linked_roots::RootPath::Direct) || workspace_ignores(dest, rel))
        {
            excluded.push(rel.to_string());
            continue;
        }
        let real = match location {
            linked_roots::RootPath::Direct => rel.to_string(),
            linked_roots::RootPath::InRepo(real)
                if !roots.iter().any(|other| {
                    other != rel
                        && (linked_roots::within(&real, other)
                            || linked_roots::within(other, &real))
                }) =>
            {
                aliases.push((rel.to_string(), real.clone()));
                real
            }
            linked_roots::RootPath::InRepo(real) => {
                let why = format!("resolves onto another resync root ({real})");
                note_unreachable(rel, &why, &mut excluded, &mut held, &mut skipped_surfaces);
                continue;
            }
            linked_roots::RootPath::Unreachable { link, why } => {
                let why = format!("{link} is {why}");
                note_unreachable(rel, &why, &mut excluded, &mut held, &mut skipped_surfaces);
                continue;
            }
        };
        match seed(&dest.join(&real), &stage.join(rel), rel, &mut excluded) {
            Err(e)
                if rel == AGENTS_HOOKS_JSON_REL && e.kind() == io::ErrorKind::PermissionDenied =>
            {
                excluded.push(rel.to_string());
                skipped_surfaces.push(surfaces::Skipped::unusable(rel, &e.to_string()));
            }
            result => result.with_context(|| format!("stage {rel}"))?,
        }
    }

    let mut shipped =
        install_into(payload.defaults(), stage).map_err(|e| anyhow!("stage the payload: {e}"))?;
    surfaces::stage_extras(
        payload.defaults(),
        stage,
        dest,
        &excluded,
        &mut shipped,
        &mut skipped_surfaces,
    )
    .map_err(|e| anyhow!("stage the extra surfaces: {e}"))?;

    let ownership = OwnershipBoundary::load(dest);
    // A surface the repo pinned in `.loom/resync-ignore` is its own to keep,
    // so a step's complaint about it is not ours to report (the script checks
    // the pin first). Otherwise a repo that pins `.github/labels.yml` because
    // its markers are non-standard would fail every run (#11033).
    skipped_surfaces.retain(|skip| {
        !surfaces::pin_names(&skip.path)
            .iter()
            .any(|name| ownership.is_declared_repo_owned(name))
    });
    let metadata = fs::read_to_string(dest.join(INSTALL_METADATA_PATH))
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .unwrap_or_default();
    let mut diff = PayloadDiff {
        added: Vec::new(),
        changed: Vec::new(),
        removed: Vec::new(),
        stale: Vec::new(),
        // A stamp held back for an unreachable payload tree is owed once
        // nothing is held any more, even if no file differs by then.
        stamp_pending: pending_resync(&metadata).is_some()
            || (held.is_empty() && metadata.get(HELD_KEY).is_some()),
        // Set below, once the file diff is known.
        floor: None,
        stamp: payload.stamp().clone(),
        staging,
        matched: Vec::new(),
        skipped_surfaces,
        aliases,
        held,
    };
    let mut staged = BTreeMap::new();
    let mut installed = BTreeMap::new();
    for rel in &roots {
        if excluded.contains(rel) {
            continue;
        }
        let real = diff
            .aliases
            .iter()
            .find(|(logical, _)| logical == rel)
            .map_or(rel.as_str(), |(_, real)| real.as_str());
        collect_files(&diff.staging.path().join(rel), rel, &mut staged)?;
        collect_files(&dest.join(real), rel, &mut installed)?;
    }
    let paths: BTreeSet<&String> = staged.keys().chain(installed.keys()).collect();
    // #17242: a dispatcher the repo keeps (pinned) may still run the retired
    // bash engine, so the engine stays with it.
    let keeps_engine = diff_excludes(surfaces::DISPATCHER, &excluded, &ownership)
        && surfaces::runs_bash_engine(&dest.join(surfaces::DISPATCHER));
    for path in paths {
        if keeps_engine && path == surfaces::BASH_ENGINE
            || diff_excludes(path, &excluded, &ownership)
        {
            continue;
        }
        match (staged.get(path), installed.get(path)) {
            (Some(_), None) => diff.added.push(path.clone()),
            (None, Some(_)) => diff.removed.push(path.clone()),
            // Only a file the installer itself wrote can be "changed". Its
            // `chmod +x` pass also reaches repo-owned `*.sh` in the managed
            // dirs; a resync leaves those exactly as the repo has them.
            (Some(s), Some(i)) if shipped.contains(path) => {
                if same_file(s, i)? {
                    diff.matched.push(path.clone());
                } else {
                    diff.changed.push(path.clone());
                }
            }
            _ => {}
        }
    }
    diff.stale =
        stale_manifest_entries(&metadata, &roots, &staged, &installed, &excluded, &ownership);
    relocate_aliases(&mut diff)?;
    diff.floor = floor_owed_at(&metadata, &diff);
    Ok(diff)
}

/// The floor the metadata owes for a diff with no file to write (#17974):
/// the payload's, when the recorded one does not cover it. `None` when a
/// file differs (the re-stamp raises the floor then), a payload tree is
/// held (the files behind it are not known to match), the metadata does not
/// parse (the gate refuses it), or the stamp's own floor is not a version.
fn floor_owed_at(metadata: &Value, diff: &PayloadDiff) -> Option<Version> {
    if !diff.matches_payload() {
        return None;
    }
    let payload = Version::parse(&diff.stamp.requires_daemon)?;
    let recorded = InstallMeta::from_value(metadata).ok()?.requires_daemon;
    floor_owed(recorded.as_deref(), payload)
}

/// `installed_files` entries whose file an earlier run already removed and
/// for which this resync staged nothing (#16309): the over-claim #14012
/// named, on the path that never reaches the shell prune. With no source
/// tree, `resync-installed.sh` hands the whole run to `resync-payload`, and the
/// diff above is read off the filesystem, so a path no run removed today is
/// in none of its lists and its entry would outlive every later resync.
///
/// An entry is stale only when ALL hold, mirroring the shell's
/// `prune_stale_manifest_entries()`:
///   1. it lies under a root this resync diffs, on a surface the prune may
///      touch ([`surfaces::manifest_prune_eligible`]) -- never an install-once
///      file, never a surface the repo co-owns;
///   2. nothing is at that path in the workspace, and the path is not
///      excluded ([`diff_excludes`]): a pinned file, or one behind a symlink
///      this run could not reach, is the repo's to keep;
///   3. this resync staged nothing for it. A listed file gone from disk that
///      the run stages is a copy gap it restores (`added`), not a retirement,
///      and its entry stays. What is staged is asked, not what the release
///      ships, and the two part on the conditional-copy surfaces (#16336): a
///      `Rule::CopyIfPresent` file (`.claude/README.md`,
///      `.github/CONFIGURATION.md`) the workspace removed, or a `.claude/agents/`
///      directory it no longer has, is shipped but neither staged nor
///      recreated, so an entry there is dropped; an agent missing from a
///      directory that is there is staged, and kept. The shell's prune asks
///      the `defaults/` source instead, and keeps such an entry.
///
/// Nothing here follows an entry to the filesystem: the list is repo data,
/// so an entry is only ever compared, as a string, against paths already
/// resolved. A value that is not a string is not an entry, and stays.
fn stale_manifest_entries(
    metadata: &Value,
    roots: &[String],
    staged: &BTreeMap<String, PathBuf>,
    installed: &BTreeMap<String, PathBuf>,
    skipped: &[String],
    ownership: &OwnershipBoundary,
) -> Vec<String> {
    let Some(list) = metadata.get("installed_files").and_then(Value::as_array) else {
        return Vec::new();
    };
    let under_root = |p: &str| {
        roots.iter().any(|r| {
            p == r
                || p.strip_prefix(r.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        })
    };
    let mut stale: Vec<String> = list
        .iter()
        .filter_map(Value::as_str)
        .filter(|p| {
            under_root(p)
                && surfaces::manifest_prune_eligible(p)
                && !installed.contains_key(*p)
                && !staged.contains_key(*p)
                && !diff_excludes(p, skipped, ownership)
        })
        .map(str::to_string)
        .collect();
    stale.sort();
    stale.dedup();
    stale
}

/// Move each aliased root's staged files to its real path and rename the
/// diff's paths to match (#11426), so [`apply`] writes, and the caller
/// stages, only real paths: nothing goes through the symlink, and `git add`
/// never sees a path beyond one.
fn relocate_aliases(diff: &mut PayloadDiff) -> Result<()> {
    for (logical, real) in &diff.aliases {
        let from = diff.staging.path().join(logical);
        if fs::symlink_metadata(&from).is_err() {
            continue;
        }
        let to = diff.staging.path().join(real);
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent).with_context(|| format!("stage {real}"))?;
        }
        fs::rename(&from, &to).with_context(|| format!("stage {logical} at {real}"))?;
    }
    let aliases = diff.aliases.clone();
    let to_real = |path: &mut String| {
        for (logical, real) in &aliases {
            if let Some(rest) = path.strip_prefix(logical.as_str()) {
                if rest.is_empty() || rest.starts_with('/') {
                    *path = format!("{real}{rest}");
                    return;
                }
            }
        }
    };
    for list in [
        &mut diff.added,
        &mut diff.changed,
        &mut diff.removed,
        &mut diff.matched,
    ] {
        list.iter_mut().for_each(&to_real);
        list.sort();
    }
    Ok(())
}

/// Write `diff` into `dest`. An empty diff writes nothing and returns
/// [`ResyncOutcome::Unchanged`]. The downgrade gate is re-checked against the
/// workspace's metadata first, with the diff's own version as the running
/// one, so no caller can apply an older payload over a newer install.
///
/// A floor repair or stamp recovery over matching files takes one atomic
/// rewrite of `.loom/install-metadata.json`, including any manifest prune.
///
/// Otherwise the order is fail safe: `resync_pending` is recorded in the
/// metadata, then the files are written, then the stamp (which clears the
/// record). The stamp is never ahead of the files, and a run that stops
/// part-way leaves the record behind, which makes the next diff non-empty.
///
/// # Errors
/// A file cannot be written or removed, or the metadata cannot be written.
/// Files already written stay written and the stamp is left at its old
/// value; the next resync retries and converges both.
pub fn apply(dest: &Path, diff: &PayloadDiff) -> Result<ResyncOutcome> {
    if diff.is_empty() {
        return Ok(ResyncOutcome::Unchanged);
    }
    // Lock the directory, which survives a metadata rename. All writers
    // must recheck the gate and compare floors while holding the same lock,
    // including across the pending marker and the final stamp.
    let workspace = fs::File::open(dest).context("open workspace for resync lock")?;
    workspace.lock().context("lock workspace for resync")?;
    if let Err(refusal) = gate_workspace(dest, &diff.stamp) {
        log::warn!("resync: {}: refused, nothing written: {refusal}", dest.display());
        return Ok(ResyncOutcome::Refused(refusal));
    }
    // A diff with no file to write stamps the files it compared, without the
    // lock. Another writer may have replaced them since.
    if diff.matches_payload() {
        let staged = diff.staging.path();
        if let Some(rel) = diff
            .matched
            .iter()
            .find(|rel| !same_file(&staged.join(rel), &dest.join(rel)).unwrap_or(false))
        {
            bail!("{rel} changed after the resync was planned; nothing written, run it again");
        }
    }
    if diff.stamp_pending && diff.matches_payload() {
        let floor = restamp_metadata(dest, diff).context("complete the pending install stamp")?;
        return Ok(ResyncOutcome::StampRecovered { floor });
    }
    if let Some(target) = diff.floor {
        let repair = edit_metadata(dest, |obj| {
            let raised = raise_floor(obj, target);
            if !diff.stale.is_empty() {
                record_ownership(obj, diff);
            }
            (raised.is_some() || !diff.stale.is_empty()).then_some(raised)
        })
        .context("repair install metadata over matching files")?;
        return Ok(match repair {
            Some(Some(to)) => ResyncOutcome::FloorRaised { to },
            Some(None) => ResyncOutcome::Applied {
                written: vec![INSTALL_METADATA_PATH.to_string()],
            },
            None => ResyncOutcome::Unchanged,
        });
    }

    // First write of the run. If it fails, nothing has been touched.
    let pending = diff.stamp.version.to_string();
    edit_metadata(dest, |obj| {
        obj.insert(PENDING_KEY.into(), Value::String(pending));
        Some(())
    })
    .context("record the resync as pending")?;

    let mut written: Vec<String> = Vec::new();
    for rel in diff.added.iter().chain(&diff.changed) {
        write_file(&diff.staging.path().join(rel), &dest.join(rel))
            .with_context(|| format!("write {rel}"))?;
        written.push(rel.clone());
    }
    for rel in &diff.removed {
        let path = dest.join(rel);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("remove {rel}")),
        }
        prune_empty_parents(dest, rel);
        written.push(rel.clone());
    }
    written.sort();
    restamp_metadata(dest, diff).context("re-stamp install metadata")?;
    written.push(INSTALL_METADATA_PATH.to_string());

    log::info!(
        "resync: {}: applied payload {} ({} added, {} changed, {} removed, {} stale manifest \
         entries pruned)",
        dest.display(),
        diff.stamp.version,
        diff.added.len(),
        diff.changed.len(),
        diff.removed.len(),
        diff.stale.len()
    );
    Ok(ResyncOutcome::Applied { written })
}

/// Gate, materialize and apply `payload` over `dest`'s working tree. The
/// single entry point for a resync; committing and pushing the result (and
/// the per-workspace claim) are the caller's (#10718).
///
/// # Errors
/// See [`materialize_with`] and [`apply`].
pub fn resync_workspace_with(payload: &Payload, dest: &Path) -> Result<ResyncOutcome> {
    if let Err(refusal) = gate_workspace(dest, payload.stamp()) {
        log::warn!("resync: {}: refused, nothing written: {refusal}", dest.display());
        return Ok(ResyncOutcome::Refused(refusal));
    }
    let diff = materialize_with(payload, dest)?;
    if diff.is_empty() {
        log::info!(
            "resync: {}: installed files already match payload {}; nothing written",
            dest.display(),
            payload.stamp().version
        );
        return Ok(ResyncOutcome::Unchanged);
    }
    apply(dest, &diff)
}

/// What [`resync_workspace_with`] would do to `dest`, without touching it:
/// the gate's refusal, or the diff [`apply`] would write (possibly empty).
/// The dry-run entry point (#8961).
///
/// # Errors
/// See [`materialize_with`].
pub fn plan_workspace_with(
    payload: &Payload,
    dest: &Path,
) -> Result<Result<PayloadDiff, ResyncRefusal>> {
    if let Err(refusal) = gate_workspace(dest, payload.stamp()) {
        return Ok(Err(refusal));
    }
    materialize_with(payload, dest).map(Ok)
}

/// [`resync_gate`] over a workspace's working-tree metadata, for a payload
/// stamped `stamp`. A linked consumer (#16389) is refused with its links
/// looked at in this checkout, which only this gate can see.
fn gate_workspace(dest: &Path, stamp: &Stamp) -> Result<Compat, ResyncRefusal> {
    if !stamp.release_build {
        return Err(ResyncRefusal::NotAReleaseBuild);
    }
    let running = &stamp.version;
    if super::is_loom_source_repo(dest) {
        return Err(ResyncRefusal::LoomSourceRepo);
    }
    let raw = match fs::read_to_string(dest.join(INSTALL_METADATA_PATH)) {
        Ok(raw) => raw,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(ResyncRefusal::NotInstalled),
        Err(e) => return Err(ResyncRefusal::UnreadableMetadata(e.to_string())),
    };
    if let Some(linked) = linked_roots::LinkedInstall::from_metadata(&raw) {
        let seen = linked_roots::seen_on_disk(dest);
        return Err(ResyncRefusal::Linked {
            layout: linked.layout_version,
            problems: linked.drift(&seen),
        });
    }
    let daemon = DaemonCompat {
        running: *running,
        supports_installed: Version::parse(crate::install_compat::SUPPORTS_INSTALLED)
            .unwrap_or(*running),
        floor: None,
    };
    gate_metadata(&raw, &daemon)
}

/// Every repo-relative root a resync diffs: the installer step's, then the
/// extra surfaces of [`surfaces::EXTRA_SURFACES`].
pub(crate) fn resync_roots(defaults: &Path) -> Vec<String> {
    let mut roots = surface_roots(defaults);
    for surface in surfaces::EXTRA_SURFACES {
        if !roots.iter().any(|r| r == surface.path) {
            roots.push(surface.path.to_string());
        }
    }
    roots
}

/// Every repo-relative path the payload step can write, in a stable order.
fn surface_roots(defaults: &Path) -> Vec<String> {
    let mut roots = vec![
        ".loom/README.md".to_string(),
        ".loom/pricing.json".to_string(),
    ];
    roots.extend(MANAGED_DIRS.iter().map(|d| format!(".loom/{d}")));
    if let Ok(entries) = fs::read_dir(defaults.join(".loom")) {
        let mut names: Vec<String> = entries
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| {
                !is_transient_artifact(n) && !LOOM_TREE_SCAFFOLDED_FILES.contains(&n.as_str())
            })
            .collect();
        names.sort();
        roots.extend(names.into_iter().map(|n| format!(".loom/{n}")));
    }
    roots.push(COMMANDS_DIR.to_string());
    roots.dedup();
    roots
}

/// The installer step, run over a staging tree. Returns the repo-relative
/// paths it wrote: the files this payload ships.
fn install_into(defaults: &Path, stage: &Path) -> Result<BTreeSet<String>, String> {
    let loom = stage.join(".loom");
    fs::create_dir_all(&loom).map_err(|e| format!("create {}: {e}", loom.display()))?;
    let mut report = InitReport::default();
    install_payload_files(stage, defaults, &loom, true, &mut report)?;

    let commands_src = defaults.join(COMMANDS_DIR);
    if commands_src.is_dir() {
        let skip = load_internal_skip_list(defaults);
        force_merge_dir_with_report_filtered(
            &commands_src,
            &stage.join(COMMANDS_DIR),
            COMMANDS_DIR,
            &mut report,
            &|rel| skip.contains(rel),
        )
        .map_err(|e| format!("stage {COMMANDS_DIR}: {e}"))?;
    }
    Ok(report.added.into_iter().chain(report.updated).collect())
}

/// Copy `src` (file or directory) to `dst`, recording symlinks instead of
/// copying them. A missing `src` is not an error.
fn seed(src: &Path, dst: &Path, rel: &str, skipped: &mut Vec<String>) -> io::Result<()> {
    let meta = match fs::symlink_metadata(src) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let ft = meta.file_type();
    if ft.is_symlink() {
        skipped.push(rel.to_string());
    } else if ft.is_dir() {
        fs::create_dir_all(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let name = entry.file_name();
            let child_rel = format!("{rel}/{}", name.to_string_lossy());
            seed(&entry.path(), &dst.join(&name), &child_rel, skipped)?;
        }
    } else if ft.is_file() {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(src, dst)?;
    }
    Ok(())
}

/// Match the shell's `git check-ignore -q`. Only a confirmed ignore match
/// excludes the path. Fleet classification also materializes Git archive trees
/// without an index, then filters the diff against the registered checkout.
fn workspace_ignores(workspace: &Path, rel: &str) -> bool {
    std::process::Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["check-ignore", "-q", "--", rel])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Regular files under `root` (a file or a directory), keyed by repo-relative
/// path. Symlinks are not followed and not listed.
fn collect_files(root: &Path, rel: &str, out: &mut BTreeMap<String, PathBuf>) -> io::Result<()> {
    let meta = match fs::symlink_metadata(root) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if meta.file_type().is_dir() {
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let child_rel = format!("{rel}/{}", entry.file_name().to_string_lossy());
            collect_files(&entry.path(), &child_rel, out)?;
        }
    } else if meta.file_type().is_file() {
        out.insert(rel.to_string(), root.to_path_buf());
    }
    Ok(())
}

/// Leave out paths under an excluded root or symlink and paths the workspace
/// pinned in `.loom/resync-ignore`.
fn diff_excludes(path: &str, skipped: &[String], ownership: &OwnershipBoundary) -> bool {
    skipped.iter().any(|s| {
        path == s
            || path
                .strip_prefix(s.as_str())
                .is_some_and(|r| r.starts_with('/'))
    }) || surfaces::pin_names(path)
        .iter()
        .any(|name| ownership.is_declared_repo_owned(name))
}

/// Leave `rel` out of the resync because it sits behind a symlinked
/// directory the resync cannot write through (#11426), and say why.
fn note_unreachable(
    rel: &str,
    why: &str,
    skipped: &mut Vec<String>,
    held: &mut Vec<String>,
    unreachable: &mut Vec<surfaces::Skipped>,
) {
    skipped.push(rel.to_string());
    if surfaces::is_payload_tree(rel) {
        held.push(rel.to_string());
    }
    unreachable.push(surfaces::Skipped {
        path: rel.to_string(),
        why: surfaces::SkipReason::BehindSymlink(why.to_string()),
    });
}

fn same_file(a: &Path, b: &Path) -> io::Result<bool> {
    Ok(fs::read(a)? == fs::read(b)? && is_executable(a)? == is_executable(b)?)
}

#[cfg(unix)]
fn is_executable(path: &Path) -> io::Result<bool> {
    use std::os::unix::fs::PermissionsExt;
    Ok(fs::metadata(path)?.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(_path: &Path) -> io::Result<bool> {
    Ok(false)
}

/// Replace `dst` with `src`'s bytes and mode, via a sibling temp file and a
/// rename, so a reader never sees a half-written script.
fn write_file(src: &Path, dst: &Path) -> io::Result<()> {
    let parent = dst
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no parent directory"))?;
    fs::create_dir_all(parent)?;
    let name = dst
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let tmp = parent.join(format!(".{name}.loom-resync.tmp"));
    fs::copy(src, &tmp)?;
    fs::set_permissions(&tmp, fs::metadata(src)?.permissions())?;
    fs::rename(&tmp, dst).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// Remove directories emptied by a removal, up to (not including) the
/// workspace root. `remove_dir` refuses a non-empty directory, which stops it.
fn prune_empty_parents(dest: &Path, rel: &str) {
    let mut current = Path::new(rel).parent();
    while let Some(dir) = current {
        if dir.as_os_str().is_empty() || fs::remove_dir(dest.join(dir)).is_err() {
            break;
        }
        current = dir.parent();
    }
}

/// Metadata key that marks a resync as started and not yet stamped. Its value
/// is the version that resync was installing; [`gate_metadata`] reads it.
pub(crate) const PENDING_KEY: &str = "resync_pending";

/// A missing or null marker means the resync is complete. The gate checks
/// every other value, including malformed ones, before allowing recovery.
pub(crate) fn pending_resync(metadata: &Value) -> Option<&Value> {
    metadata.get(PENDING_KEY).filter(|value| !value.is_null())
}

/// Rewrite the metadata object in place (sibling temp file, then rename),
/// keeping every key `edit` does not touch. An edit returning `None`
/// leaves the file intact.
fn edit_metadata<T>(
    dest: &Path,
    edit: impl FnOnce(&mut serde_json::Map<String, Value>) -> Option<T>,
) -> Result<Option<T>> {
    let path = dest.join(INSTALL_METADATA_PATH);
    let raw = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let mut value: Value = serde_json::from_str(&raw)?;
    let obj = value
        .as_object_mut()
        .ok_or_else(|| anyhow!("{INSTALL_METADATA_PATH} is not a JSON object"))?;
    let Some(result) = edit(obj) else {
        return Ok(None);
    };
    let mut out = serde_json::to_string_pretty(&value)?;
    out.push('\n');
    write_atomic_in_existing_dir(&path, out.as_bytes(), Default::default())?;
    Ok(Some(result))
}

/// Check the floor on the metadata being written. A diff can predate a
/// raise by another writer, and a sufficient floor keeps its original spelling.
fn raise_floor(obj: &mut serde_json::Map<String, Value>, target: Version) -> Option<Version> {
    let recorded = obj.get("requires_daemon").and_then(Value::as_str);
    let to = floor_owed(recorded, target)?;
    obj.insert("requires_daemon".into(), Value::String(to.to_string()));
    Some(to)
}

/// Re-stamp the contract fields, record what this resync now owns, and clear
/// the pending record. Every other key is kept as it was.
fn restamp_metadata(dest: &Path, diff: &PayloadDiff) -> Result<Option<Version>> {
    let stamp = &diff.stamp;
    let raised = edit_metadata(dest, |obj| {
        let mut raised = None;
        if diff.held.is_empty() {
            obj.insert("loom_version".into(), Value::String(stamp.version.to_string()));
            if let Some(commit) = &stamp.commit {
                obj.insert("loom_commit".into(), Value::String(commit.clone()));
            }
            // Never below what was recorded (#17974): a floor above this
            // payload's is the repo's own claim, and these files are its.
            if let Some(target) = Version::parse(&stamp.requires_daemon) {
                raised = raise_floor(obj, target);
            }
            obj.remove(HELD_KEY);
        } else {
            // A payload tree this resync could not reach (#11426) is still at
            // the old release, so the version stamp stays where it was: it is
            // what `loom.prompt.loom_version` reports. The rest of the
            // payload is written; the record names what is held and why.
            obj.insert(
                HELD_KEY.into(),
                serde_json::json!({
                    "version": stamp.version.to_string(),
                    "roots": diff.held,
                }),
            );
        }
        obj.insert(
            "last_resync".into(),
            Value::String(chrono::Utc::now().format("%Y-%m-%d").to_string()),
        );
        record_ownership(obj, diff);
        obj.remove(PENDING_KEY);
        Some(raised)
    })?;
    Ok(raised.flatten())
}

/// Keep `installed_files` true to what this resync wrote: the added and
/// changed paths are Loom's (so a later release can retire them), the removed
/// ones are gone. A file Loom only merges into (`.gitignore`) is never listed:
/// the list is deletion evidence. Existing entries keep their order; a value
/// that is not an array is left alone.
fn record_ownership(obj: &mut serde_json::Map<String, Value>, diff: &PayloadDiff) {
    let entry = obj
        .entry("installed_files")
        .or_insert_with(|| Value::Array(Vec::new()));
    let Some(list) = entry.as_array_mut() else {
        return;
    };
    let removed: BTreeSet<String> = diff
        .removed
        .iter()
        .map(|r| diff.logical_path(r))
        .chain(diff.stale.iter().cloned())
        .collect();
    list.retain(|v| v.as_str().is_none_or(|p| !removed.contains(p)));
    let mut listed: BTreeSet<String> = list
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    let owned = diff.added.iter().chain(&diff.changed);
    for rel in owned
        .map(|rel| diff.logical_path(rel))
        .filter(|rel| surfaces::records_ownership(rel))
    {
        if listed.insert(rel.clone()) {
            list.push(Value::String(rel));
        }
    }
}
