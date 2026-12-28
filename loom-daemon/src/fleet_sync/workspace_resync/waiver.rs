//! The resync waiver (#13096) as one native implementation, and the daemon's
//! landing of its own resync pull request on it (#13487).
//!
//! A `chore(loom): resync installed Loom to vX` PR copies files Loom already
//! reviewed and merged. [`evaluate`] is the mechanical proof that a PR is
//! exactly that: the title shape, an install-set-only file list whose
//! merge-gate paths, if any, are byte-copies of a published release's tag
//! (#13982), the metadata at the head naming the same version, the tag
//! existing, a complete file list, and every kept-set file byte-identical
//! (blob SHA) to its `defaults/` counterpart at the tag — save the repo-owned
//! `.claude/settings.json`, which has no counterpart and is proved instead to
//! be exactly the installer's hook wiring (#16142) as the tag itself declares it
//! in its `hook_wiring.rs`, with verified rendering and update rules (#16951),
//! and the two co-owned files
//! the resync rewrites through a managed block, `.github/labels.yml` and
//! `.gitignore`, proved instead to be exactly that rewrite: the tag's label
//! block between the markers, the daemon's own runtime patterns added
//! (#16325), and the Antigravity hook registration `.agents/hooks.json`,
//! proved instead to be the base with only its `loom-guards` bundle replaced
//! by the one the release generates (#17427). An upstream entry that
//! is a symlink at the tag is compared to its target's blob, not the link's:
//! the installer copies it dereferenced, and the forge reports the link as a
//! file carrying the link's own blob (#16338). A removal the strict proof
//! admits is likewise no byte-copy: it must be exactly the retirement the
//! installer itself makes ([`retired_removal`] for a listed payload path,
//! [`retired_skill_removal`] for a generated skill, [`retired_page_removal`]
//! for a page beside one). Every read that fails, and every surprise, is
//! `NotEligible`: the proof fails closed.
//!
//! Champion's `resync_waiver_eval` calls this through
//! `loom-daemon forge resync-waiver`, so the daemon and Champion hold one
//! copy of the rules and cannot drift.
//!
//! [`land`] is the daemon's use of the proof: eligible, and green checks on
//! the same head, merges through the repo's own `merge-pr.sh` pinned to that
//! head. Anything else is [`Waived::Lane`] and the caller labels the PR
//! `loom:review-requested`, as before.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use crate::agent_skills::{is_generated, MarkerSite};
use crate::init::hook_wiring::Wiring;
use crate::init::payload::surfaces::retired_targets;

/// The kept set (#12528): paths no standing authorization may waive. Mirrors
/// `KEPT_SET_PATTERNS` in `champion-pr-merge.md`; bash `[[ == ]]` globs where
/// only `*` is special and it matches `/` too. A denylist, so it errs broad.
pub const KEPT_SET: &[&str] = &[
    "*champion*",
    "*judge*",
    "*merge-pr.sh",
    "*merge_pr*",
    "*verdict*",
    "*check-review-feedback.sh",
    "*comment_trust*",
    "*trusted_comments*",
    "*claim_reconciliation*",
    "*version_only_diff*",
    "*version-only-diff*",
    "*.loom/config.json",
    "*defaults/config.json",
    "*forge_identity*",
    "*forge_grant_widening*",
    "*forge_revert_safety*",
    "*credential*",
    "*tokens*",
    "*github-app-token*",
    "*token-precedence*",
    "*spawn-claude.sh",
    "*spawn-worker.sh",
    "*guard*",
    "*hook-wiring*",
    ".githooks/*",
    "*.claude/settings.json",
    "*install-loom.sh",
    "*install.sh",
    "*resync-installed.sh",
    "*auto_update*",
    "*daemon_update*",
    "*daemon-update*",
    "*install_binary*",
    "*land-resync*",
    "*worktree*",
    "*loom-clean*",
    "*cleanup-branches*",
    ".github/labels.yml",
    "*/.github/labels.yml",
    "defaults/labels.json",
    "*/defaults/labels.json",
    "*labels_migrate*",
    "*migrations/*",
    "*_migration.py",
    "*deep_clean*",
    "*reaper*",
    "*quarantine*",
    "*account*",
];

/// Merge-gate entries of the kept set (operator ruling on #12945): a resync
/// that changes one keeps the human hold, because the gate cannot vouch for a
/// change to itself. Mirrors `RESYNC_GATE_PATTERNS`.
pub const GATE: &[&str] = &[
    "*champion*",
    "*judge*",
    "*merge-pr.sh",
    "*merge_pr*",
    "*verdict*",
    "*check-review-feedback.sh",
    "*comment_trust*",
    "*trusted_comments*",
    "*claim_reconciliation*",
    "*version_only_diff*",
    "*version-only-diff*",
    "*.loom/config.json",
    "*defaults/config.json",
];

/// Tests that no merge path sources (#13486).
const TESTS_DIR: &str = ".loom/scripts/tests/";

/// The repo-owned hook wiring file (#16142): in the kept set, but with no
/// single `defaults/` counterpart (the template is only composed into it), so
/// a blob compare cannot vouch for it. The Loom proof shows its diff is the
/// installer's own instead ([`settings_wiring`]).
const SETTINGS: &str = ".claude/settings.json";

/// The co-owned files a Loom resync rewrites through a managed block instead
/// of copying (#16325): a consumer keeps its own labels and ignore rules in
/// both, so neither has a `defaults/` counterpart to byte-compare. The Loom
/// proof shows each head is exactly the installer's own rewrite of the base
/// instead ([`labels_block`], [`gitignore_additions`]).
const LABELS: &str = ".github/labels.yml";
/// The tag's labels file, whose block the resync splices in.
const LABELS_DEFAULTS: &str = "defaults/.github/labels.yml";
const GITIGNORE: &str = ".gitignore";

/// The Antigravity hook registration (#17277): rendered by
/// `ensure_agents_hooks_json`, so it has no `defaults/` counterpart to
/// byte-compare, and co-owned (a consumer keeps its own hook bundles beside
/// `loom-guards`). The Loom proof shows the head is exactly that render of
/// the base instead ([`hooks_json_wiring`], #17427), in both proofs.
const HOOKS_JSON: &str = ".agents/hooks.json";

/// The top-level key of [`HOOKS_JSON`] the installer owns.
const LOOM_GUARDS: &str = "loom-guards";

/// The launcher every registration in [`HOOKS_JSON`] routes through, and the
/// file `ensure_agents_hooks_json` writes nothing without. Present, it must be
/// the tag's before the registration it launches is vouched for.
const BRIDGE: &str = ".loom/hooks/guard-agy-bridge.sh";

/// The installer script at the tag: the one place a release declares the
/// bundle it generates, as `ensure_agents_hooks_json`'s `jq -nc` literal.
const RESYNC_INSTALLED: &str = "defaults/scripts/resync-installed.sh";

/// The launcher every project-level Loom hook entry routes through
/// (`hook_wiring::wire`'s command). Present, it must be the tag's before any
/// entry it launches is vouched for.
const LAUNCHER: &str = ".loom/hooks/hook-wiring.sh";

/// The retired payload list (#5981) at the tag: the report-relative paths
/// `resync-installed.sh`'s `remove_retired_files` deletes from an installed
/// repo. One of the two sources that vouch for a removal (#16535); the other
/// is a marker-carrying file under [`SKILLS_UPSTREAM`] — a generated skill's
/// `SKILL.md` whose skill was retired ([#16670]), or a page beside it that the
/// release no longer ships ([#17871]).
const RETIRED_LIST: &str = "defaults/.loom-retired.list";

/// The upstream directory holding generated `.agents/skills/loom-<name>/SKILL.md`
/// mirrors (#8673) and their pages. `retire_agent_skills` (#12507) acts only
/// when this tree exists in the release.
const SKILLS_UPSTREAM: &str = "defaults/.agents/skills";

/// The function through which `retire_agent_skills` makes a removal. Only
/// the installer since #17871 defines it: before that, the pass deleted a
/// `SKILL.md` alone and kept every page beside it.
const PAGE_REMOVAL: &str = "retire_agent_skill_file";

/// The installer's page walk since #17962, over every regular file. The one
/// before it skipped the basename `SKILL.md` at any depth.
const PAGE_WALK: &str = r#"done < <(find "$d" -type f -print0 2>/dev/null | sort -z)"#;

/// The git tree modes of a regular file. The installer removes nothing else:
/// a symlink (`120000`) it skips, keeping the consumer's link.
const REGULAR: &[&str] = &["100644", "100755"];

/// Bash-style glob where `*` matches any run of characters (`/` included)
/// and everything else is literal.
#[must_use]
pub fn glob(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    let (first, rest) = parts.split_first().expect("split yields one part");
    let Some(mut tail) = text.strip_prefix(first) else {
        return false;
    };
    if rest.is_empty() {
        return tail.is_empty();
    }
    let (last, middle) = rest.split_last().expect("rest is not empty");
    for part in middle {
        match tail.find(part) {
            Some(i) => tail = &tail[i + part.len()..],
            None => return false,
        }
    }
    tail.len() >= last.len() && tail.ends_with(last)
}

fn matches_any(patterns: &[&str], path: &str) -> bool {
    patterns.iter().any(|p| glob(p, path))
}

/// The `defaults/` counterpart of an installed path, per the surface map in
/// `resync-installed.sh`. `None` when the path has none. Roles, generated
/// skill copies and the single files are unmapped here (#13313, #16131); the
/// Loom proof maps them through [`strict_upstream_path`] (#13665), strict or
/// not (#13982).
#[must_use]
pub fn upstream_path(installed: &str) -> Option<String> {
    const MAP: &[(&str, &str)] = &[
        (".loom/hooks/", "defaults/hooks/"),
        (".loom/scripts/", "defaults/scripts/"),
        (".loom/docs/", "defaults/docs/"),
        (".loom/runtimes/", "defaults/runtimes/"),
        (".loom/bin/", "defaults/.loom/bin/"),
        (".claude/commands/loom/", "defaults/.claude/commands/loom/"),
        (".claude/agents/", "defaults/.claude/agents/"),
    ];
    MAP.iter().find_map(|(from, to)| {
        installed
            .strip_prefix(from)
            .map(|rest| format!("{to}{rest}"))
    })
}

/// The single-file surfaces `resync-installed.sh` copies with one `sync_one`
/// each (#5264, #6031, #8177, #15718): installed path to its `defaults/`
/// source, matched exactly. Two sources are named unlike their destinations.
/// A parity test holds this table to the script's own copy lines (#16131).
const SINGLE_FILES: &[(&str, &str)] = &[
    (".claude/README.md", "defaults/.claude/README.md"),
    (".github/CONFIGURATION.md", "defaults/.github/CONFIGURATION.md"),
    (".loom/README.md", "defaults/.loom-README.md"),
    (".loom/biome.jsonc", "defaults/.loom/biome.jsonc"),
    (".claude/biome.jsonc", "defaults/.claude/biome.jsonc"),
    (".loom/pricing.json", "defaults/pricing.json"),
];

/// The `.loom` guides. Since #16398 they are installed byte for byte from
/// `defaults/.loom/<name>` (no install date, no link rewrite), so the proof is
/// an exact-copy blob compare. They are not in [`SINGLE_FILES`]: the resync
/// script does not `sync_one` them, and that table is held to its copy lines.
const GUIDES: &[(&str, &str)] = &[
    (".loom/CLAUDE.md", "defaults/.loom/CLAUDE.md"),
    (".loom/AGENTS.md", "defaults/.loom/AGENTS.md"),
];

/// [`upstream_path`] plus the surfaces the install surface map leaves out:
/// roles and the generated skill copies (#13665), and the single files
/// ([`SINGLE_FILES`], #16131). All are committed under `defaults/` in the tag,
/// so a blob compare is equivalent to regenerating. The Loom proof uses it for
/// the daemon's strict landing and Champion's non-strict waiver alike (#13982).
fn strict_upstream_path(installed: &str) -> Option<String> {
    if let Some((_, to)) = SINGLE_FILES
        .iter()
        .chain(GUIDES)
        .find(|(from, _)| *from == installed)
    {
        return Some((*to).to_string());
    }
    upstream_path(installed).or_else(|| {
        installed
            .strip_prefix(".loom/roles/")
            .map(|rest| format!("defaults/roles/{rest}"))
            .or_else(|| {
                installed
                    .strip_prefix(".agents/skills/")
                    .map(|rest| format!("defaults/.agents/skills/{rest}"))
            })
    })
}

/// The Repo Skills reference guides at the tag (`skills/repo/references/*.md`):
/// the source of both installed reference directories.
const REPO_GUIDES: &str = "skills/repo/references/";

/// Whether an upstream path is a Repo Skills reference guide.
fn repo_guide(upstream: &str) -> bool {
    upstream.starts_with(REPO_GUIDES)
}

/// The `2AMLogic/repo` source path of an installed Repo Skills path, per that
/// installer's own copy lines (#13435). `None` when the path has none: the
/// files it generates ([`repo_skills_generated`]), and any other `.agents/`
/// path. Upstream ships no `.agents/` tree; the installer renders one
/// directory of it, the guides, from the source of its `.claude` twin
/// (#17467), and leaves a legacy `.agents/` mirror of the `.claude/` tree
/// alone.
#[must_use]
pub fn repo_skills_upstream_path(installed: &str) -> Option<String> {
    // Both reference directories are one flat `*.md` loop over the tag's
    // guides; a name with a directory or a leading dot is not one it writes.
    let guide = installed
        .strip_prefix(".claude/skills/repo/references/")
        .or_else(|| installed.strip_prefix(".agents/skills/repo/references/"));
    if let Some(name) = guide {
        return (name.ends_with(".md") && !name.starts_with('.') && !name.contains('/'))
            .then(|| format!("{REPO_GUIDES}{name}"));
    }
    if let Some(rest) = installed.strip_prefix(".claude/skills/repo/hooks/") {
        return Some(format!("hooks/repo/{rest}"));
    }
    if let Some(rest) = installed.strip_prefix(".claude/skills/repo/scripts/") {
        return Some(format!("scripts/repo/{rest}"));
    }
    if installed == ".claude/skills/repo/SKILL.md" {
        return Some("skills/repo/SKILL.md".to_string());
    }
    installed
        .strip_prefix(".claude/commands/repo/")
        .map(|rest| format!("commands/repo/{rest}"))
}

/// The Codex-side destinations the Repo Skills installer generates rather
/// than copies, so no upstream blob can vouch for them: the entry points it
/// renders with its ownership marker (`repo-skills:codex-managed`) — the
/// umbrella `.agents/skills/repo/SKILL.md` and each per-command
/// `.agents/skills/repo-<verb>/SKILL.md` — and that surface's
/// `install-metadata.json` (#17467).
fn repo_skills_generated(installed: &str) -> bool {
    matches!(
        installed,
        ".agents/skills/repo/SKILL.md" | ".agents/skills/repo/install-metadata.json"
    ) || installed
        .strip_prefix(".agents/skills/repo-")
        .and_then(|rest| rest.strip_suffix("/SKILL.md"))
        .is_some_and(|verb| !verb.is_empty() && !verb.contains('/'))
}

/// Which resync the PR claims to be: Loom's own, or the Repo Skills bump
/// (#13435), which runs the same rule against the `2AMLogic/repo` tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Loom,
    RepoSkills,
}

impl Kind {
    /// The repo whose tag and blobs the PR must byte-match. Fixed by the
    /// kind, so nothing the PR itself says — its title, its files, its
    /// install metadata — can name another proof source. Repo Skills is read
    /// from its canonical release repo alone (#17470): an older install may
    /// still point at the previous owner's name, but a rollout's tag and
    /// file evidence come from the one trusted upstream, consistently.
    #[must_use]
    pub fn upstream(self) -> &'static str {
        match self {
            Self::Loom => "2AMLogic/loom",
            Self::RepoSkills => "2AMLogic/repo",
        }
    }

    /// The install metadata file at the PR head.
    #[must_use]
    pub fn meta_path(self) -> &'static str {
        match self {
            Self::Loom => ".loom/install-metadata.json",
            Self::RepoSkills => ".claude/skills/repo/install-metadata.json",
        }
    }

    fn meta_key(self) -> &'static str {
        match self {
            Self::Loom => "loom_version",
            Self::RepoSkills => "version",
        }
    }

    /// Whether `file` is inside this kind's install set (#12945). Loom's is
    /// its three directory roots plus the single files ([`SINGLE_FILES`],
    /// #16131), the two managed-block files ([`LABELS`], [`GITIGNORE`],
    /// #16325) and the rendered hook registration ([`HOOKS_JSON`], #17427),
    /// the last three each proved on their own diff below: under `.github/`,
    /// `CONFIGURATION.md` and `labels.yml` are surfaces. A parity test in
    /// `init/resync_surface_parity_tests.rs` holds this to the installer's
    /// surfaces.
    pub(crate) fn in_install_set(self, file: &str) -> bool {
        match self {
            Self::Loom => {
                file.starts_with(".loom/")
                    || file.starts_with(".claude/")
                    || file.starts_with(".agents/skills/")
                    || SINGLE_FILES.iter().any(|(from, _)| *from == file)
                    || file == LABELS
                    || file == GITIGNORE
                    || file == HOOKS_JSON
            }
            Self::RepoSkills => {
                file.starts_with(".claude/skills/repo/")
                    || file.starts_with(".claude/commands/repo/")
                    || file.starts_with(".agents/skills/repo")
                    || file == ".claude/settings.json"
                    || file == ".gitignore"
                    || file == "CLAUDE.md"
            }
        }
    }

    fn upstream_path(self, installed: &str) -> Option<String> {
        match self {
            Self::Loom => strict_upstream_path(installed),
            Self::RepoSkills => repo_skills_upstream_path(installed),
        }
    }
}

/// A pull request as the proof reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pr {
    pub title: String,
    pub head_sha: String,
    /// The base branch tip; empty when the forge did not report one.
    pub base_sha: String,
    /// The target branch's name.
    pub base_ref: String,
    pub changed_files: usize,
}

/// One changed file of a pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    pub filename: String,
    pub previous_filename: Option<String>,
    /// The blob SHA at the PR head.
    pub sha: String,
    pub status: String,
}

/// Public summaries of incomplete forge reads. These contain only known
/// failure categories and numeric protocol details, never diagnostics from
/// stderr, a gateway header, a decoder's input, or the local environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadFailure {
    Unavailable,
    ReaderShed,
    TimedOut,
    IncompleteResponse,
    MorePages,
    GatewayRefused(u16),
    Http(u16),
    InvalidUtf8,
    InvalidJson { line: usize, column: usize },
    InvalidRef,
    RefValidationFailed,
}

impl std::fmt::Display for ReadFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable => f.write_str("forge read unavailable"),
            Self::ReaderShed => f.write_str("reader unavailable (loom-shed)"),
            Self::TimedOut => f.write_str("forge read timed out"),
            Self::IncompleteResponse => f.write_str("incomplete HTTP response"),
            Self::MorePages => f.write_str("incomplete response (more pages)"),
            Self::GatewayRefused(status) => {
                write!(f, "gateway refused the request (HTTP {status})")
            }
            Self::Http(status) => write!(f, "HTTP {status}"),
            Self::InvalidUtf8 => f.write_str("invalid UTF-8 in HTTP response"),
            Self::InvalidJson { line, column } => {
                write!(f, "invalid JSON at line {line} column {column}")
            }
            Self::InvalidRef => f.write_str("invalid ref in matching refs listing"),
            Self::RefValidationFailed => f.write_str("cannot validate matching ref"),
        }
    }
}

/// Every read the proof makes. `Err` is any failure to read: the proof treats
/// it as `NotEligible`. String errors are public proof summaries too; sources
/// must construct them from known categories and safe details.
pub trait Source {
    /// The PR: title, head SHA, `changed_files`.
    fn pr(&self, number: u32) -> Result<Pr, String>;
    /// Every changed file, all pages.
    fn files(&self, number: u32) -> Result<Vec<File>, String>;
    /// The commit `base_ref` points at now. [`Pr::base_sha`] can lag it.
    fn base_tip(&self, base_ref: &str) -> Result<String, String>;
    /// `kind.meta_path()` at `sha` in the PR's repo.
    fn metadata(&self, kind: Kind, sha: &str) -> Result<String, String>;
    /// Whether `refs/tags/<tag>` exists in `kind.upstream()`. `Ok(false)` is
    /// a confirmed absence: the upstream answered and has no ref of that
    /// exact name. `Err` is a lookup that did not complete — a shed or
    /// refused reader, a transport failure, or an incomplete or malformed
    /// listing — and settles nothing either way (#17470). Its public reason
    /// must be constructed from a sanitized failure category.
    fn tag_exists(&self, kind: Kind, tag: &str) -> Result<bool, ReadFailure>;
    /// Whether `tag` in `kind.upstream()` is a published, non-draft release.
    /// `Ok(false)` is the forge's answer that it is not; `Err` is a lookup
    /// that did not complete and settles nothing either way (#17470).
    fn release_published(&self, kind: Kind, tag: &str) -> Result<bool, ReadFailure>;
    /// The paths pinned in `.loom/resync-ignore` at `sha` in the PR's repo
    /// (empty when the file does not exist). `Err` on any other failure.
    fn resync_ignore(&self, sha: &str) -> Result<Vec<String>, String> {
        let text = self
            .repo_text(crate::resync_pin::IGNORE_FILE, sha)?
            .unwrap_or_default();
        Ok(crate::resync_pin::pin_entries(&text)
            .map(str::to_owned)
            .collect())
    }
    /// The blob SHA of `path` at `tag` in `kind.upstream()`; `None` when it is
    /// not a file there. A symlink's is its own, never its target's: see
    /// [`Source::upstream_symlink`].
    fn upstream_blob(&self, kind: Kind, path: &str, tag: &str) -> Result<Option<String>, String>;
    /// Whether the release tree contains any entry at this path, including a
    /// directory or symlink. An unreadable or incomplete listing is an error.
    fn upstream_exists(&self, kind: Kind, path: &str, tag: &str) -> Result<bool, String>;
    /// The git tree mode of `path` at `tag` in `kind.upstream()` (`100644`,
    /// `100755`, `120000`, ...); `None` when nothing is there.
    fn upstream_mode(&self, kind: Kind, path: &str, tag: &str) -> Result<Option<String>, String>;
    /// The names of the immediate children of directory `dir` at `tag` in
    /// `kind.upstream()`; empty when it is absent. A truncated or unreadable
    /// listing is an error.
    fn upstream_children(&self, kind: Kind, dir: &str, tag: &str) -> Result<Vec<String>, String>;
    /// The text of `path` at `tag` in `kind.upstream()`; `None` when it is not
    /// a file there. `Err` on any other failure.
    fn upstream_text(&self, kind: Kind, path: &str, tag: &str) -> Result<Option<String>, String>;
    /// The target of `path` at `tag` in `kind.upstream()` when it is a
    /// symlink, as committed (the link's own text, unresolved); `None` when
    /// it is not a symlink there. `Err` on any failure to read.
    fn upstream_symlink(&self, kind: Kind, path: &str, tag: &str)
        -> Result<Option<String>, String>;
    /// The text of `path` at `sha` in the PR's repo; `None` when it is not a
    /// file there. `Err` on any other failure.
    fn repo_text(&self, path: &str, sha: &str) -> Result<Option<String>, String>;
    /// The blob SHA of `path` at `sha` in the PR's repo; `None` when it is
    /// not a file there. `Err` on any other failure.
    fn repo_blob(&self, path: &str, sha: &str) -> Result<Option<String>, String>;
    /// The git tree mode of `path` at `sha` in the PR's repo (`100644`,
    /// `100755`, `120000`, `160000`, `040000`); `None` when nothing is at
    /// that path. `Err` on any other failure.
    fn repo_mode(&self, path: &str, sha: &str) -> Result<Option<String>, String>;
    /// [`Source::repo_blob`] for a hook script: parent directory links inside
    /// the commit are followed, the leaf is not (a linked leaf yields the
    /// link's own blob).
    fn hook_blob(&self, path: &str, sha: &str) -> Result<Option<String>, String> {
        self.repo_blob(path, sha)
    }
    /// [`Source::repo_mode`] with parent directory links followed likewise.
    fn hook_mode(&self, path: &str, sha: &str) -> Result<Option<String>, String> {
        self.repo_mode(path, sha)
    }
}

/// What the proof concluded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Eligible {
        tag: String,
        head: String,
        /// The branch and live tip used by the strict proof.
        target: Option<(String, String)>,
        /// One `(path, blob sha)` per kept-set file.
        record: Vec<(String, String)>,
        /// Whether a merge-gate path is among the byte-checked files
        /// (#13665, #13982).
        gate_paths_included: bool,
        /// The kind whose install metadata (`kind.meta_path()`) the strict proof
        /// admitted on the head naming the title's version, not on a blob
        /// compare: it has no upstream counterpart, so it is never in
        /// `record`. `None` when the PR left it alone.
        meta_admitted: Option<Kind>,
        /// The removals the strict proof admitted as retirements the installer
        /// makes ([`retired_removal`], #16535). Never in `record`: a removed
        /// path is byte-identical to nothing. Empty under the non-strict
        /// proof, which admits no removal.
        retired_removed: Vec<String>,
    },
    NotEligible(String),
}

impl Verdict {
    /// The record as the `path: sha` lines Champion's comment renders.
    #[must_use]
    pub fn record_lines(record: &[(String, String)]) -> String {
        record.iter().fold(String::new(), |mut out, (p, s)| {
            let _ = writeln!(out, "{p}: {s}");
            out
        })
    }
}

/// A pin can use either the installed or report-relative path. Accept its
/// aliases conservatively so the waiver preserves consumer-pinned files.
fn pinned(entries: &[String], path: &str) -> bool {
    let agents_skill = path
        .strip_prefix(".agents/skills/")
        .map(|rest| format!("agents-skills/{rest}"));
    let forms = [
        Some(path),
        path.strip_prefix(".loom/"),
        path.strip_prefix(".claude/"),
        path.strip_prefix(".agents/"),
        agents_skill.as_deref(),
        path.strip_prefix('.'),
    ];
    entries.iter().any(|raw| {
        let e = raw.trim().trim_start_matches("./");
        let e = e.strip_prefix(".loom/").unwrap_or(e);
        !e.is_empty()
            && forms
                .iter()
                .flatten()
                .any(|f| f.strip_prefix(".loom/").unwrap_or(f) == e)
    })
}

/// The installer's exact pin semantics (`is_ignored()` in `resync-installed.sh`),
/// used where a pin *admits* a differing file, over the pin file's `text`:
/// unlike `pinned`, no alias widening, so `loom/hooks/x.sh` does not pin
/// `.loom/hooks/x.sh`, and `.loom/.loom/hooks/x.sh` does not either. Only
/// ASCII whitespace is trimmed: which other spaces the installer trims depends
/// on its release and locale, so an entry padded with one proves nothing.
fn pinned_exact(text: &str, path: &str) -> bool {
    let rel = path.strip_prefix(".loom/").unwrap_or(path);
    text.lines().any(|raw| {
        let entry = raw.split('#').next().unwrap_or("");
        let line = entry.trim_matches(|c| matches!(c, '\t'..='\r' | ' '));
        let dotless = line.strip_prefix("./").unwrap_or(line);
        let normalized = dotless.strip_prefix(".loom/").unwrap_or(dotless);
        !line.is_empty()
            && (line == rel
                || dotless == path
                || (normalized != line && normalized.contains('/') && normalized == rel))
    })
}

fn no(why: impl Into<String>) -> Verdict {
    Verdict::NotEligible(why.into())
}

/// `X.Y.Z` when `v` is exactly three dot-separated digit runs.
fn semver(v: &str) -> Option<&str> {
    let mut parts = v.split('.');
    let ok = (0..3).all(|_| {
        parts
            .next()
            .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    }) && parts.next().is_none();
    ok.then_some(v)
}

/// `chore(loom): resync installed Loom to v<X.Y.Z>` -> `X.Y.Z`.
fn title_version(title: &str) -> Option<&str> {
    semver(title.strip_prefix("chore(loom): resync installed Loom to v")?)
}

/// The Repo Skills bump titles (#13435): `Bump Repo Skills <from> -> <X.Y.Z>`
/// or `chore(repo-skills): ... v<X.Y.Z>` (the `v` optional, a space before it).
fn repo_skills_title_version(title: &str) -> Option<&str> {
    if let Some(rest) = title.strip_prefix("Bump Repo Skills ") {
        let (from, to) = rest.split_once(" -> ")?;
        if from.is_empty() || from.contains(char::is_whitespace) {
            return None;
        }
        return semver(to);
    }
    let rest = title.strip_prefix("chore(repo-skills): ")?;
    let (_, last) = rest.rsplit_once(' ')?;
    semver(last.strip_prefix('v').unwrap_or(last))
}

/// The kind and version a resync PR title claims, if it is one.
fn classify(title: &str) -> Option<(Kind, &str)> {
    title_version(title)
        .map(|v| (Kind::Loom, v))
        .or_else(|| repo_skills_title_version(title).map(|v| (Kind::RepoSkills, v)))
}

/// The `defaults/hooks/` counterpart of a `.loom/hooks/<name>` script.
fn defaults_hook(name: &str) -> String {
    format!("defaults/hooks/{name}")
}

/// The settings.json carve-out (#16142). The file is repo-owned, so no blob
/// compare can vouch for it; instead the head must be exactly what the
/// installer writes into the base. The installer is
/// `ensure_project_hook_wiring`, and `hook_wiring::wire` is its daemon-side
/// copy (a drift test keeps them equal), so the proof recomputes the head
/// from the base with it and compares the two as JSON. Only scripts present
/// at the head and byte-identical to the tag's `defaults/hooks/`, or pinned in
/// `.loom/resync-ignore` (#17157), are wired into that expectation, so a
/// resync that wires anything else, or carries any other difference — an
/// unpinned repo-owned hook, a changed command, a permission entry, a
/// hand-edited timeout — does not match. No command is matched by
/// shape. An unreadable input or a parse failure is `Err` too: the caller
/// holds the PR.
///
/// The daemon that lands a resync is the one the resync updates, so it can
/// be older than the release the PR installs, and a release that changed the
/// launcher writes commands this daemon's copy does not produce (#16951).
/// The proof reads the tag's declaration and checks that its rules for
/// rendering commands and updating existing settings match this reader's
/// implementation byte for byte. It then applies those rules to the base using
/// the tag's table and launchers. Unknown rules, an invalid declaration or an
/// unreadable input holds the PR.
fn settings_wiring(src: &dyn Source, head: &str, base: &str, tag: &str) -> Result<(), String> {
    if base.is_empty() {
        return Err(format!("{SETTINGS} unreadable at base"));
    }
    let at_base = src
        .repo_text(SETTINGS, base)
        .map_err(|e| format!("{SETTINGS} unreadable at base: {e}"))?;
    let at_head = src
        .repo_text(SETTINGS, head)
        .map_err(|e| format!("{SETTINGS} unreadable at head: {e}"))?;
    // A file the PR adds has no base; the installer seeds an empty object.
    let base_text = at_base.unwrap_or_else(|| "{}".to_string());
    let Some(head_text) = at_head else {
        return Err(format!("{SETTINGS} unreadable at head"));
    };
    // Absent, an entry runs its script directly (checked below); present, the
    // launcher every entry routes through must be the tag's.
    if let Some(sha) = src
        .hook_blob(LAUNCHER, head)
        .map_err(|e| format!("{LAUNCHER} unreadable at head: {e}"))?
    {
        match src.upstream_blob(Kind::Loom, &defaults_hook("hook-wiring.sh"), tag) {
            Ok(Some(up)) if !up.is_empty() && up == sha => {}
            Ok(_) => return Err(format!("{LAUNCHER} differs from {tag}")),
            Err(e) => return Err(format!("{LAUNCHER} unreadable at {tag}: {e}")),
        }
    }
    // The named release is authoritative: its own declaration is read first,
    // so a head this daemon would also write still holds when the release's
    // declaration is absent, unreadable or not a declaration (#16951).
    let declared = declared_wiring(src, tag)?;
    let pin_text = |sha: &str, which: &str| {
        src.repo_text(crate::resync_pin::IGNORE_FILE, sha)
            .map(Option::unwrap_or_default)
            .map_err(|e| format!("{} unreadable at {which}: {e}", crate::resync_pin::IGNORE_FILE))
    };
    let pins = pin_text(head, "head")?;
    // A pin admits a differing hook only if the repo already had it: the pin
    // file is outside the kept set, so a pin the PR itself adds or edits would
    // otherwise vouch for its own hook. The installer starting from the base
    // would not have had that pin.
    let base_pins = pin_text(base, "base")?;
    // The installer leaves a pinned settings.json alone, so a change to it is
    // not the installer's, in either waiver mode. A veto matches leniently.
    for text in [&pins, &base_pins] {
        let entries: Vec<String> = crate::resync_pin::pin_entries(text)
            .map(str::to_owned)
            .collect();
        if pinned(&entries, SETTINGS) {
            return Err(format!("{SETTINGS} is pinned in {}", crate::resync_pin::IGNORE_FILE));
        }
    }
    let expected = expectation(src, head, base, tag, &declared, &base_text, (&pins, &base_pins))?;
    if same_wiring(&head_text, &expected)? {
        return Ok(());
    }
    Err(format!("{SETTINGS} is not the installer's hook wiring"))
}

/// What `wiring` (the tag's declaration) writes into `base` for the
/// scripts at the head that the tag vouches for.
fn expectation(
    src: &dyn Source,
    head: &str,
    base_sha: &str,
    tag: &str,
    wiring: &Wiring,
    base: &str,
    (pins, base_pins): (&str, &str),
) -> Result<String, String> {
    use crate::init::hook_wiring::Wired;
    let verified = verified_scripts(src, head, base_sha, tag, wiring, pins, base_pins)?;
    Ok(match wiring.wire(base, |name| verified.contains(name)) {
        Wired::Unchanged => base.to_string(),
        Wired::Changed(text) => text,
        Wired::Unusable(why) => return Err(format!("{SETTINGS} at base: {why}")),
    })
}

/// Whether two `settings.json` texts are the same JSON object.
fn same_wiring(head: &str, expected: &str) -> Result<bool, String> {
    let (Some(h), Some(e)) = (parse_object(head), parse_object(expected)) else {
        return Err(format!("{SETTINGS} at head is not a JSON object"));
    };
    Ok(canonical(&h) == canonical(&e))
}

/// The hook wiring the release at `tag` declares (`hook_wiring::SOURCE`),
/// read as data.
fn declared_wiring(src: &dyn Source, tag: &str) -> Result<Wiring, String> {
    use crate::init::hook_wiring::{KNOWN_RULES, RULES_PATH, SOURCE};

    let not = |why: String| {
        format!("{SETTINGS} cannot be proved against the release's hook wiring: {why}")
    };
    let read = |path: &str| {
        src.upstream_text(Kind::Loom, path, tag)
            .map_err(|e| not(format!("{path} unreadable at {tag}: {e}")))?
            .ok_or_else(|| not(format!("{tag} has no {path}")))
    };
    let declaration = read(SOURCE)?;
    if read(RULES_PATH)? != KNOWN_RULES {
        return Err(not(format!("{tag} has unsupported installer rules in {RULES_PATH}")));
    }
    Wiring::parse(&declaration)
        .map_err(|why| not(format!("{SOURCE} at {tag} does not declare the hook wiring: {why}")))
}

/// The hook scripts of `wiring`'s table present at the head that the
/// carve-out wires into its replay: those whose blob is the tag's
/// `defaults/hooks/<name>`, and those the repo pins in `.loom/resync-ignore`
/// at both the base and the head, as a regular file (#17157). A pin is by
/// construction not the tag's bytes, yet the installer renders an entry from
/// the hook's event and name alone, so the pin cannot change what it writes.
/// An absent script is skipped. For a present script, any read failure or
/// incomplete provenance holds the proof.
fn verified_scripts<'w>(
    src: &dyn Source,
    head: &str,
    base_sha: &str,
    tag: &str,
    wiring: &'w Wiring,
    pins: &str,
    base_pins: &str,
) -> Result<BTreeSet<&'w str>, String> {
    let mut verified = BTreeSet::new();
    for name in wiring.names() {
        if verified.contains(name) {
            continue;
        }
        let path = format!(".loom/hooks/{name}");
        let Some(sha) = src
            .hook_blob(&path, head)
            .map_err(|e| format!("{path} unreadable at head: {e}"))?
        else {
            continue;
        };
        let upstream = defaults_hook(name);
        let upstream_blob = src
            .upstream_blob(Kind::Loom, &upstream, tag)
            .map_err(|e| format!("{upstream} unreadable at {tag}: {e}"))?;
        if !upstream_blob.is_some_and(|up| !up.is_empty() && up == sha) {
            // A pin skips installation, so both commits must already have a
            // regular hook and a pin for it.
            for (rev, which, pins) in [(base_sha, "base", base_pins), (head, "head", pins)] {
                let regular = pinned_exact(pins, &path)
                    && src
                        .hook_mode(&path, rev)
                        .map_err(|e| format!("{path} unreadable at {which}: {e}"))?
                        .is_some_and(|mode| REGULAR.contains(&mode.as_str()));
                if !regular {
                    return Err(format!(
                        "{SETTINGS}: {path} differs from {tag} and lacks a proven regular hook and pin at {which}"
                    ));
                }
            }
        }
        verified.insert(name);
    }
    Ok(verified)
}

/// `v` with every object's keys sorted, so two documents that differ only in
/// key order compare equal; there it is not semantic. Arrays keep their order.
fn canonical(v: &serde_json::Value) -> serde_json::Value {
    match v {
        serde_json::Value::Object(m) => {
            let mut pairs: Vec<(&String, &serde_json::Value)> = m.iter().collect();
            pairs.sort_unstable_by_key(|(k, _)| *k);
            pairs
                .into_iter()
                .map(|(k, v)| (k.clone(), canonical(v)))
                .collect()
        }
        serde_json::Value::Array(a) => a.iter().map(canonical).collect(),
        other => other.clone(),
    }
}

/// `text` parsed, when it is a JSON object.
fn parse_object(text: &str) -> Option<serde_json::Value> {
    serde_json::from_str(text)
        .ok()
        .filter(serde_json::Value::is_object)
}

/// The `.github/labels.yml` carve-out (#16325). The file is co-owned, so no
/// blob compare can vouch for it; instead the head must be exactly what the
/// resync writes into the base: `labels_block::refresh`, the daemon's copy of
/// `refresh_labels_block()` (a drift test keeps the two equal), applied to the
/// base and the tag's `defaults/.github/labels.yml`. Only a base with one
/// well-formed marker pair is proven: to such a file the resync replaces the
/// block and nothing else, so a head passing here has every byte outside the
/// pair unchanged and the tag's block between them. A base with no pair (the
/// resync appends), a malformed one, a file the PR adds, or an unreadable
/// base, head or tag file is `Err`: the caller holds the PR.
fn labels_block(src: &dyn Source, head: &str, base: &str, tag: &str) -> Result<(), String> {
    use crate::init::payload::labels_block::{self, Shape};
    if base.is_empty() {
        return Err(format!("{LABELS} unreadable at base"));
    }
    let at_base = src
        .repo_text(LABELS, base)
        .map_err(|e| format!("{LABELS} unreadable at base: {e}"))?;
    let at_head = src
        .repo_text(LABELS, head)
        .map_err(|e| format!("{LABELS} unreadable at head: {e}"))?;
    let Some(base_text) = at_base else {
        return Err(format!("{LABELS} is absent at base: a first-time label block is not waived"));
    };
    let Some(head_text) = at_head else {
        return Err(format!("{LABELS} unreadable at head"));
    };
    let Some(source) = src
        .upstream_text(Kind::Loom, LABELS_DEFAULTS, tag)
        .map_err(|e| format!("{LABELS_DEFAULTS} unreadable at {tag}: {e}"))?
    else {
        return Err(format!("{LABELS_DEFAULTS} is not a file at {tag}"));
    };
    if !matches!(labels_block::classify(&base_text), Shape::Block { .. }) {
        return Err(format!("{LABELS} at base has no single well-formed LOOM LABELS marker pair"));
    }
    let expected = labels_block::refresh(Some(&base_text), &source)
        .map_err(|why| format!("{LABELS} cannot be refreshed from {tag}: {why}"))?;
    if head_text == expected {
        Ok(())
    } else {
        Err(format!(
            "{LABELS} is not the resync's label block: bytes outside the block changed, or the \
             block is not {tag}'s"
        ))
    }
}

/// The `.gitignore` carve-out (#16325). Also co-owned, so the head must be the
/// base plus added lines, every added line one of the running daemon's own
/// [`EPHEMERAL_PATTERNS`]: what `update_gitignore` adds to the managed block.
/// Every base line must recur in the head, in order; each head line that is
/// not one of them must be a pattern, and one the base does not already carry
/// (#16427): `.gitignore` is last-match-wins, so a base line inserted again
/// after a later `!` rule undoes that negation. A dropped, moved or changed
/// base line, a repeated or any other added line, and an unreadable base or
/// head are `Err`. The patterns are the daemon's, not the tag's: a daemon
/// older than the tag cannot vouch for a pattern it does not know, and says
/// so. Blank lines are never a repeat: the base's final newline is one, and
/// the matching may keep either of two equal lines.
fn gitignore_additions(src: &dyn Source, head: &str, base: &str, tag: &str) -> Result<(), String> {
    use crate::init::EPHEMERAL_PATTERNS;
    if base.is_empty() {
        return Err(format!("{GITIGNORE} unreadable at base"));
    }
    let at_base = src
        .repo_text(GITIGNORE, base)
        .map_err(|e| format!("{GITIGNORE} unreadable at base: {e}"))?;
    let at_head = src
        .repo_text(GITIGNORE, head)
        .map_err(|e| format!("{GITIGNORE} unreadable at head: {e}"))?;
    let Some(head_text) = at_head else {
        return Err(format!("{GITIGNORE} unreadable at head"));
    };
    // A file the PR adds has no base: every line of it must be a pattern.
    let base_text = at_base.unwrap_or_default();
    let base_lines: Vec<&str> = base_text.split('\n').collect();
    let head_lines: Vec<&str> = head_text.split('\n').collect();
    let mut kept = vec![false; head_lines.len()];
    let mut cursor = 0;
    for line in base_lines.iter().copied() {
        match head_lines[cursor..].iter().position(|h| *h == line) {
            Some(i) => {
                kept[cursor + i] = true;
                cursor += i + 1;
            }
            None => {
                return Err(format!("{GITIGNORE} drops or moves a line of the base: {line:?}"));
            }
        }
    }
    for (line, kept) in head_lines.iter().zip(kept) {
        if kept {
            continue;
        }
        if !line.is_empty() && base_lines.contains(line) {
            return Err(format!(
                "{GITIGNORE} adds {line:?} a second time: a base line inserted again can undo a \
                 rule that comes after the first"
            ));
        }
        if !EPHEMERAL_PATTERNS.contains(line) {
            return Err(format!(
                "{GITIGNORE} adds {line:?}, not a pattern of this daemon ({}); it may be older \
                 than {tag}",
                env!("CARGO_PKG_VERSION")
            ));
        }
    }
    Ok(())
}

/// The `.agents/hooks.json` carve-out (#17427), the way `resync_pr_scope`
/// proves the file (#17377). The file is co-owned, so no blob compare can
/// vouch for it; instead the head must be exactly what
/// `ensure_agents_hooks_json` writes into the base: a file the PR adds is the
/// release's `loom-guards` bundle alone, and an existing registration is the
/// base object with only that top-level key replaced, every sibling key and
/// value unchanged. The bundle is the release's, read from the tag's own
/// [`RESYNC_INSTALLED`] ([`release_bundle`]) rather than this daemon's copy:
/// the daemon that lands a resync is the one the resync updates, so it can
/// be older than the release the PR installs (#16951). The bridge every
/// registration launches must be the tag's, as the installer writes nothing
/// without it. A status the base disagrees with, a base or head that is not a
/// JSON object, any other difference, a missing or different bridge, a tag
/// that does not declare its bundle as data, and every read that fails are
/// `Err`: the caller holds the PR.
fn hooks_json_wiring(
    src: &dyn Source,
    head: &str,
    base: &str,
    tag: &str,
    status: &str,
) -> Result<(), String> {
    use serde_json::Value;
    if base.is_empty() {
        return Err(format!("{HOOKS_JSON} unreadable at base"));
    }
    let at_base = src
        .repo_text(HOOKS_JSON, base)
        .map_err(|e| format!("{HOOKS_JSON} unreadable at base: {e}"))?;
    let at_head = src
        .repo_text(HOOKS_JSON, head)
        .map_err(|e| format!("{HOOKS_JSON} unreadable at head: {e}"))?;
    let Some(head_text) = at_head else {
        return Err(format!("{HOOKS_JSON} unreadable at head"));
    };
    let Some(bridge) = src
        .repo_blob(BRIDGE, head)
        .map_err(|e| format!("{BRIDGE} unreadable at head: {e}"))?
    else {
        return Err(format!("{BRIDGE} is absent at head"));
    };
    let at_tag = defaults_hook("guard-agy-bridge.sh");
    match src.upstream_blob(Kind::Loom, &at_tag, tag) {
        Ok(Some(up)) if !up.is_empty() && up == bridge => {}
        Ok(_) => return Err(format!("{BRIDGE} differs from {tag}")),
        Err(e) => return Err(format!("{BRIDGE} unreadable at {tag}: {e}")),
    }
    let bundle = release_bundle(src, tag)?;
    let expected = match (status, at_base) {
        // A file the PR adds: the installer writes the bundle alone.
        ("added", None) => serde_json::json!({ LOOM_GUARDS: bundle }),
        // An existing registration: the installer merges the bundle into it.
        ("modified", Some(text)) => {
            let Some(Value::Object(mut map)) = parse_object(&text) else {
                return Err(format!("{HOOKS_JSON} at base is not a JSON object"));
            };
            map.insert(LOOM_GUARDS.to_string(), bundle);
            Value::Object(map)
        }
        // The installer never adds a file that is there, and never modifies
        // one that is not: the base disagrees with the forge's status.
        ("added", Some(_)) => return Err(format!("{HOOKS_JSON} is added but present at base")),
        _ => return Err(format!("{HOOKS_JSON} is modified but absent at base")),
    };
    match parse_object(&head_text) {
        Some(h) if canonical(&h) == canonical(&expected) => Ok(()),
        Some(_) => Err(format!(
            "{HOOKS_JSON} is not the installer's hook registration: its `loom-guards` is not the \
             bundle {tag} generates, or a sibling key differs from the base"
        )),
        None => Err(format!("{HOOKS_JSON} at head is not a JSON object")),
    }
}

/// The `loom-guards` bundle the release at `tag` generates
/// ([`release_bundle_in`]); `Err` when it cannot be read as data.
fn release_bundle(src: &dyn Source, tag: &str) -> Result<serde_json::Value, String> {
    let not =
        || format!("{RESYNC_INSTALLED} at {tag} does not declare the {LOOM_GUARDS} bundle as data");
    let script = src
        .upstream_text(Kind::Loom, RESYNC_INSTALLED, tag)
        .map_err(|e| format!("{RESYNC_INSTALLED} unreadable at {tag}: {e}"))?
        .ok_or_else(|| format!("{RESYNC_INSTALLED} is not a file at {tag}"))?;
    release_bundle_in(&script).ok_or_else(not)
}

/// The `loom-guards` bundle `ensure_agents_hooks_json` in `script` generates:
/// the object literal of its `jq -nc '<literal>'`, read as JSON. `None` when
/// the function, its literal, or a literal that is plain data is not there.
pub(crate) fn release_bundle_in(script: &str) -> Option<serde_json::Value> {
    const FUNCTION: &str = "ensure_agents_hooks_json() {\n";
    const OPEN: &str = "jq -nc '";
    let body = script.split_once(FUNCTION)?.1;
    let body = body.split_once("\n}\n")?.0;
    let rest = body.split_once(OPEN)?.1;
    let end = rest.find("}'")? + 1;
    jq_object(&rest[..end]).filter(serde_json::Value::is_object)
}

/// The object literal of `jq -nc '<literal>'`, read as JSON. jq spells an
/// object key unquoted (`PreToolUse: [...]`), so a bare identifier is quoted
/// where a key is expected; `true`, `false` and `null` are JSON's own. Any
/// other bare word is an expression jq would evaluate (a function call, a
/// field path), not data: `None`, as is anything else JSON cannot parse
/// (`$x`, an interpolation, a comment).
fn jq_object(literal: &str) -> Option<serde_json::Value> {
    let chars: Vec<char> = literal.chars().collect();
    let mut out = String::with_capacity(literal.len());
    // The open bracket we are inside: an object expects a key next, an array
    // a value.
    let mut open: Vec<char> = Vec::new();
    let mut key_next = false;
    let mut i = 0;
    while let Some(c) = chars.get(i).copied() {
        // A letter right after a digit is a number's exponent (`1e5`).
        let in_number = i > 0 && chars[i - 1].is_ascii_digit();
        i += 1;
        match c {
            '"' => {
                out.push(c);
                let mut escaped = false;
                while let Some(s) = chars.get(i).copied() {
                    i += 1;
                    out.push(s);
                    if escaped {
                        escaped = false;
                    } else if s == '\\' {
                        escaped = true;
                    } else if s == '"' {
                        break;
                    }
                }
                key_next = false;
            }
            '{' => {
                open.push('{');
                out.push(c);
                key_next = true;
            }
            '[' => {
                open.push('[');
                out.push(c);
                key_next = false;
            }
            '}' | ']' => {
                let opener = if c == '}' { '{' } else { '[' };
                if open.pop() != Some(opener) {
                    return None;
                }
                out.push(c);
                key_next = false;
            }
            ',' => {
                out.push(c);
                key_next = open.last() == Some(&'{');
            }
            ':' => {
                out.push(c);
                key_next = false;
            }
            c if c.is_whitespace() => out.push(c),
            c if c.is_ascii_alphabetic() || c == '_' => {
                let ident: String = chars[i - 1..]
                    .iter()
                    .copied()
                    .take_while(|k| k.is_ascii_alphanumeric() || *k == '_')
                    .collect();
                i += ident.chars().count() - 1;
                if in_number {
                    out.push_str(&ident);
                } else if key_next {
                    out.push('"');
                    out.push_str(&ident);
                    out.push('"');
                } else if matches!(ident.as_str(), "true" | "false" | "null") {
                    out.push_str(&ident);
                } else {
                    return None;
                }
                key_next = false;
            }
            // A number, or anything else: JSON decides whether it is data.
            c => {
                out.push(c);
                key_next = false;
            }
        }
    }
    serde_json::from_str(&out).ok()
}

/// The upstream root a Loom symlink's target must stay under.
const DEFAULTS: &str = "defaults/";

/// Where a symlink committed at `link` points, as a repo path. Git stores the
/// link's own text, so the target is taken relative to `link`'s directory
/// (`..` folded, `.` and empty components dropped). `Err` when it is absolute
/// or leaves `defaults/`: the proof names only a target it can read there.
fn symlink_target(link: &str, target: &str) -> Result<String, String> {
    let outside = || format!("{link} is a symlink to {target}, outside {DEFAULTS}");
    if target.is_empty() || target.starts_with('/') {
        return Err(outside());
    }
    let dir = link.rsplit_once('/').map_or("", |(d, _)| d);
    let mut parts: Vec<&str> = dir
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(outside());
                }
            }
            p => parts.push(p),
        }
    }
    let resolved = parts.join("/");
    resolved
        .starts_with(DEFAULTS)
        .then_some(resolved)
        .ok_or_else(outside)
}

/// The blob an installed copy of upstream `path` at `tag` must byte-match,
/// and the `<path>[ -> <target>]` it was read from. A regular file is its own
/// entry's blob, as ever. A symlink is its target's (#16338): the installer
/// copies it dereferenced while the forge reports the link as a file carrying
/// the link's own blob, which can never equal the copy's. The target is
/// resolved once ([`symlink_target`]) and must be a file under `defaults/`;
/// one outside it, absent or itself a symlink is `Err`, as is any read that
/// fails, and the reason names `path`. Loom only: the Repo Skills paths are
/// compared as committed.
fn upstream_file_blob(
    src: &dyn Source,
    kind: Kind,
    path: &str,
    tag: &str,
) -> Result<Option<(String, String)>, String> {
    let own = || {
        Ok(src
            .upstream_blob(kind, path, tag)
            .ok()
            .flatten()
            .map(|sha| (path.to_string(), sha)))
    };
    if kind != Kind::Loom {
        return own();
    }
    let unreadable = |e: String| format!("{path} unreadable at {tag}: {e}");
    let Some(target) = src.upstream_symlink(kind, path, tag).map_err(unreadable)? else {
        return own();
    };
    let resolved = symlink_target(path, &target)?;
    match src
        .upstream_symlink(kind, &resolved, tag)
        .map_err(unreadable)?
    {
        Some(_) => Err(format!("{path} is a symlink to {resolved}, itself a symlink")),
        None => match src
            .upstream_blob(kind, &resolved, tag)
            .map_err(unreadable)?
        {
            Some(sha) if !sha.is_empty() => Ok(Some((format!("{path} -> {resolved}"), sha))),
            Some(_) => Err(format!("{path} is a symlink to {resolved}, not a file at {tag}")),
            None => Err(format!("{path} is a symlink to {resolved}, which is absent at {tag}")),
        },
    }
}

/// The proof, for PR `number`. Fails closed on every read error. Only the
/// kept-set files are byte-checked: Champion's waiver lifts just that hold and
/// leaves the rest to Judge and the other merge-risk axes.
#[must_use]
pub fn evaluate(src: &dyn Source, number: u32) -> Verdict {
    prove(src, number, false)
}

/// The strict proof (what the daemon's `land()` runs), read-only, for
/// `forge resync-waiver --strict` (#13668).
#[must_use]
pub fn evaluate_strict(src: &dyn Source, number: u32) -> Verdict {
    prove(src, number, true)
}

/// The proof the daemon merges on alone (no Judge, no Champion): with `strict`
/// set every changed file must be an added/modified byte-copy of its upstream
/// counterpart at the tag, not only the kept-set files. A file with no upstream
/// mapping fails it, except the paths proved on their diff instead of a blob
/// compare: [`SETTINGS`], [`LABELS`], [`GITIGNORE`] and [`HOOKS_JSON`] (and the
/// install metadata, which is skipped).
fn prove(src: &dyn Source, number: u32, strict: bool) -> Verdict {
    let pr = match src.pr(number) {
        Ok(p) => p,
        Err(_) => return no("PR unreadable"),
    };
    let Some((kind, version)) = classify(&pr.title) else {
        return no("not a resync PR");
    };
    let tag = format!("v{version}");
    if pr.head_sha.is_empty() {
        return no("head unreadable");
    }
    let meta = src.metadata(kind, &pr.head_sha).ok().and_then(|raw| {
        serde_json::from_str::<serde_json::Value>(&raw)
            .ok()?
            .get(kind.meta_key())?
            .as_str()
            .map(str::to_string)
    });
    if meta.as_deref() != Some(version) {
        return no(format!(
            "install-metadata names '{}', title names {version}",
            meta.as_deref().unwrap_or("none")
        ));
    }
    match src.tag_exists(kind, &tag) {
        Ok(true) => {}
        // The upstream answered: it has no ref of that exact name.
        Ok(false) => return no(format!("tag {tag} not found upstream")),
        // Nothing was settled (#17470): a lookup that did not complete is
        // never an absence, and must not read as one in Champion's hold.
        Err(e) => return no(format!("tag {tag} lookup unresolved upstream: {e}")),
    }
    let target = if strict {
        match src.base_tip(&pr.base_ref) {
            Ok(tip) => tip,
            Err(_) => return no("target branch tip unreadable"),
        }
    } else {
        String::new()
    };
    let Ok(files) = src.files(number) else {
        return no("files unreadable");
    };
    if files.is_empty() || files.len() != pr.changed_files {
        return no("files read incomplete");
    }
    // Every record is one line per path; the shell classifier refuses these too.
    if files.iter().any(|f| {
        let prev = f.previous_filename.as_deref().unwrap_or_default();
        f.filename.contains(['\t', '\n', '\r']) || prev.contains(['\t', '\n', '\r'])
    }) {
        return no("a changed path holds a tab or newline");
    }
    // A pin is the repo's declaration that a path is its own: the daemon never
    // lands a resync that touches one (#13665). The target branch can gain a
    // pin while the PR is open, so its live tip is read as well as the head,
    // and the removal proofs below read their evidence from that same commit.
    if strict {
        let mut ignore = Vec::new();
        for sha in [&pr.head_sha, &target] {
            let Ok(entries) = src.resync_ignore(sha) else {
                return no(".loom/resync-ignore unreadable");
            };
            ignore.extend(entries);
        }
        for f in &files {
            let prev = f.previous_filename.as_deref().unwrap_or(&f.filename);
            if pinned(&ignore, &f.filename) || pinned(&ignore, prev) {
                return no(format!("{} is pinned in .loom/resync-ignore", f.filename));
            }
        }
    }
    // Under the Loom proof — the daemon's strict landing and Champion's
    // non-strict waiver alike (#13982) — a gate path is not refused outright:
    // the release tag is the review point (operator rulings r7-q33, #13487,
    // and 2026-11-17, #13982), so a gate file passes only if it is
    // byte-identical to the tag (checked below) and the tag is a published
    // release (checked after the loop). Any other change to a gate file still
    // holds (#12945).
    let relax_gate = kind == Kind::Loom;
    let mut gate_paths_included = false;
    let mut meta_admitted = None;
    let mut record = Vec::new();
    let mut retired_removed = Vec::new();
    // The tag's retired list, read once, and only when a removal has to
    // be proved against it (#16535).
    let mut retired = None;
    let mut release_skills: Option<Result<(), String>> = None;
    let mut retires_pages: Option<Result<bool, String>> = None;
    for f in &files {
        let prev = f.previous_filename.as_deref().unwrap_or(&f.filename);
        if !kind.in_install_set(&f.filename) {
            return no(format!("{} is outside the install set", f.filename));
        }
        // A test under `.loom/scripts/tests/` decides nothing at merge time
        // (#13486): it is compared byte-for-byte below, not refused as a gate
        // path. Both names must be under `tests/`, so a rename from a gate
        // path into `tests/` still hits the gate.
        let is_test = f.filename.starts_with(TESTS_DIR) && prev.starts_with(TESTS_DIR);
        let gate_hit = !is_test && (matches_any(GATE, &f.filename) || matches_any(GATE, prev));
        if gate_hit {
            if !relax_gate {
                return no(format!("{} is a merge-gate path", f.filename));
            }
            gate_paths_included = true;
        }
        // The two co-owned files have no upstream counterpart: each is proved
        // to be the installer's own rewrite of the base, in both proofs. This
        // comes before the kept-set skip below, since `.gitignore` is not
        // kept-set: admitted to the install set alone, the non-strict proof
        // would pass it with no content check at all (#16325). The rendered
        // hook registration is the same, for the same reason (#17427).
        if kind == Kind::Loom && matches!(f.filename.as_str(), LABELS | GITIGNORE | HOOKS_JSON) {
            if f.status != "added" && f.status != "modified" {
                return no(format!("{} is {}", f.filename, f.status));
            }
            let proven = match f.filename.as_str() {
                LABELS => labels_block(src, &pr.head_sha, &pr.base_sha, &tag),
                GITIGNORE => gitignore_additions(src, &pr.head_sha, &pr.base_sha, &tag),
                _ => hooks_json_wiring(src, &pr.head_sha, &pr.base_sha, &tag, &f.status),
            };
            if let Err(why) = proven {
                return no(why);
            }
            if strict || matches_any(KEPT_SET, &f.filename) {
                let head_blob = match head_file_blob(src, f, &pr.head_sha) {
                    Ok(sha) => sha,
                    Err(why) => return no(why),
                };
                record.push((f.filename.clone(), head_blob));
            }
            continue;
        }
        // Every version-bumping resync rewrites the install metadata, which
        // has no `defaults/` counterpart. It is data, not code, and the proof
        // already requires it at the head to name the title's version, so
        // strict mode accepts it when added/modified in place (not renamed).
        if strict
            && f.filename == kind.meta_path()
            && prev == f.filename
            && (f.status == "added" || f.status == "modified")
        {
            meta_admitted = Some(kind);
            continue;
        }
        if !strict && !(matches_any(KEPT_SET, &f.filename) || matches_any(KEPT_SET, prev)) {
            continue;
        }
        // A removal is no byte-copy of anything: it is admitted on being
        // exactly the retirement the installer makes (#16535) — a listed
        // payload path from `defaults/.loom-retired.list`, a marker-carrying
        // generated `.agents/skills/loom-<name>/SKILL.md` mirror whose skill
        // directory is gone at the tag (#12507, #16670), or a marker-carrying
        // page beside one that the tag no longer ships (#17871).
        if strict && kind == Kind::Loom && f.status == "removed" {
            if f.previous_filename.is_some() {
                return no(format!("{} is renamed", f.filename));
            }
            // A gate cannot vouch for its own deletion (#12945).
            if gate_hit {
                return no(format!("{} is a removed merge-gate path", f.filename));
            }
            if let Some(skill_dir) = generated_skill_dir(&f.filename) {
                // The installer removes nothing unless the release ships at
                // least one marker-bearing skill; prove that once per proof.
                if let Err(why) =
                    release_skills.get_or_insert_with(|| release_ships_marked_skill(src, &tag))
                {
                    return no(why.clone());
                }
                if let Err(why) = retired_skill_removal(src, f, &skill_dir, &tag, &target) {
                    return no(why);
                }
                retired_removed.push(f.filename.clone());
                continue;
            }
            if let Some((page, skill_md)) = generated_skill_page(&f.filename) {
                // The same gate, and one of its own: a release whose installer
                // predates #17871 keeps every page, so it retires none.
                if let Err(why) =
                    release_skills.get_or_insert_with(|| release_ships_marked_skill(src, &tag))
                {
                    return no(why.clone());
                }
                match retires_pages.get_or_insert_with(|| release_retires_pages(src, &tag)) {
                    Err(why) => return no(why.clone()),
                    Ok(false) if f.filename.ends_with("/SKILL.md") => {
                        return no(format!(
                            "{} is removed but the walk in {RESYNC_INSTALLED} at {tag} skips a \
                             nested SKILL.md",
                            f.filename
                        ));
                    }
                    Ok(_) => {}
                }
                if let Err(why) = retired_page_removal(src, f, &page, &skill_md, &tag, &target) {
                    return no(why);
                }
                retired_removed.push(f.filename.clone());
                continue;
            }
            let targets = match &retired {
                Some(targets) => targets,
                None => {
                    let raw = match src.upstream_text(kind, RETIRED_LIST, &tag) {
                        Ok(Some(raw)) => raw,
                        Ok(None) => return no(format!("{RETIRED_LIST} is absent at {tag}")),
                        Err(e) => return no(format!("{RETIRED_LIST} unreadable at {tag}: {e}")),
                    };
                    retired.insert(retired_targets(&raw).collect())
                }
            };
            if let Err(why) = retired_removal(src, f, targets, &tag, &target) {
                return no(why);
            }
            retired_removed.push(f.filename.clone());
            continue;
        }
        if f.status != "added" && f.status != "modified" {
            return no(format!("{} is {}", f.filename, f.status));
        }
        let head_blob = match head_file_blob(src, f, &pr.head_sha) {
            Ok(sha) => sha,
            Err(why) => return no(why),
        };
        // The one kept-set file with no `defaults/` counterpart is proved on
        // its diff instead; the record pins the head blob that proof read.
        if kind == Kind::Loom && f.filename == SETTINGS {
            if let Err(why) = settings_wiring(src, &pr.head_sha, &pr.base_sha, &tag) {
                return no(why);
            }
            record.push((f.filename.clone(), head_blob));
            continue;
        }
        // A file the Repo Skills installer generates is no byte copy of
        // anything upstream (#17467): it holds on that ground, not as a
        // missing counterpart.
        if kind == Kind::RepoSkills && repo_skills_generated(&f.filename) {
            return no(format!(
                "{} is generated at install time, not a byte copy of an upstream file",
                f.filename
            ));
        }
        let Some(up) = kind.upstream_path(&f.filename) else {
            return no(format!("{} has no upstream counterpart", f.filename));
        };
        match upstream_file_blob(src, kind, &up, &tag) {
            Ok(Some((at, sha))) if !sha.is_empty() && sha == head_blob => {
                if f.sha.is_empty() {
                    if let Err(why) = mode_only_matches(src, kind, f, &at, &tag, &pr) {
                        return no(why);
                    }
                }
                // A reference guide is compared like any kept-set file, so a
                // differing one holds on its bytes, but a matching one holds
                // too: by the operator ruling on #17479 (2026-12-18) a new
                // reference mapping may be waived only through a merge that
                // enforces the base as well as the head, and none does yet.
                if repo_guide(&up) {
                    return no(format!(
                        "{} is byte-identical to {tag}:{up}, but reference guides keep the \
                         protected review until a merge operation enforces the base as well as \
                         the head",
                        f.filename
                    ));
                }
                record.push((f.filename.clone(), head_blob));
            }
            Ok(Some((at, _))) => return no(format!("{} differs from {tag}:{at}", f.filename)),
            Ok(None) => return no(format!("{} differs from {tag}:{up}", f.filename)),
            Err(why) => return no(why),
        }
    }
    if (record.is_empty() && retired_removed.is_empty())
        || !files.iter().any(|f| {
            let prev = f.previous_filename.as_deref().unwrap_or(&f.filename);
            matches_any(KEPT_SET, &f.filename) || matches_any(KEPT_SET, prev)
        })
    {
        return no("no kept-set file to waive");
    }
    if gate_paths_included {
        match src.release_published(kind, &tag) {
            Ok(true) => {}
            Ok(false) => {
                return no(format!(
                    "tag {tag} is not a published release upstream; merge-gate files need one"
                ));
            }
            Err(e) => {
                return no(format!("tag {tag} release lookup unresolved upstream: {e}"));
            }
        }
    }
    // The changed-file list and the strict proof must describe the same tip.
    if strict && src.base_tip(&pr.base_ref).ok().as_ref() != Some(&target) {
        return no("target branch moved while reading");
    }
    match src.pr(number) {
        // Another destination has pins and ownership evidence nobody read.
        Ok(again) if again.base_ref != pr.base_ref => no("PR retargeted while reading"),
        Ok(again) if again.head_sha == pr.head_sha => Verdict::Eligible {
            tag,
            head: pr.head_sha,
            target: strict.then_some((pr.base_ref, target)),
            record,
            gate_paths_included,
            meta_admitted,
            retired_removed,
        },
        _ => no("head moved while reading"),
    }
}

/// The blob SHA of an added or modified file at `head`. GitHub's
/// `/pulls/{number}/files` endpoint omits `"sha"` (`null`, read as `""`) on a
/// file-mode-only change (`100644 -> 100755`, `changes: 0`), so an empty
/// listing SHA is resolved from `head` after verifying the tree entry is a
/// regular file ([`REGULAR`], never a symlink the contents API would follow).
fn head_file_blob(src: &dyn Source, f: &File, head: &str) -> Result<String, String> {
    if !f.sha.is_empty() {
        return Ok(f.sha.clone());
    }
    match src.repo_mode(&f.filename, head) {
        Ok(Some(mode)) if REGULAR.contains(&mode.as_str()) => {}
        Ok(Some(mode)) => {
            return Err(format!("{} has mode {mode} at head, not a regular file", f.filename));
        }
        Ok(None) => return Err(format!("{} absent at head", f.filename)),
        Err(e) => return Err(format!("{} unreadable at head: {e}", f.filename)),
    }
    match src.repo_blob(&f.filename, head) {
        Ok(Some(sha)) if !sha.is_empty() => Ok(sha),
        Ok(_) => Err(format!("{} unreadable at head", f.filename)),
        Err(e) => Err(format!("{} unreadable at head: {e}", f.filename)),
    }
}

/// A mode-only change carries the same blob under both modes, so the blob
/// compare cannot prove it. The daemon's native resync (`resync_workspace_with`)
/// copies the tag file's mode over the installed one (a `100755` base becomes
/// `100644` when the tag's file is `100644`), then `make_shell_scripts_executable`
/// adds `+x` to every `*.sh` under `.loom/hooks`, `.loom/scripts` and `.loom/bin`
/// (recursively). The result is therefore executable iff the tag's file is
/// `100755` (a symlink is judged by its target, `at` = `path -> target`) or the
/// path is such a shell script. The head must have exactly that executable bit.
fn mode_only_matches(
    src: &dyn Source,
    kind: Kind,
    f: &File,
    at: &str,
    tag: &str,
    pr: &Pr,
) -> Result<(), String> {
    let up = at.rsplit(" -> ").next().unwrap_or(at);
    let exec = |m: &str| m == "100755";
    let tag_mode = src
        .upstream_mode(kind, up, tag)
        .map_err(|e| format!("{up} mode unreadable at {tag}: {e}"))?
        .ok_or_else(|| format!("{up} absent at {tag}"))?;
    let made_executable = f.filename.ends_with(".sh")
        && [".loom/hooks/", ".loom/scripts/", ".loom/bin/"]
            .iter()
            .any(|d| f.filename.starts_with(d));
    let want = exec(&tag_mode) || made_executable;
    match src.repo_mode(&f.filename, &pr.head_sha) {
        Ok(Some(m)) if REGULAR.contains(&m.as_str()) && exec(&m) == want => Ok(()),
        Ok(Some(m)) => Err(format!(
            "{} has mode {m} at head; the installer would produce {}",
            f.filename,
            if want {
                "100755"
            } else {
                "a non-executable file"
            }
        )),
        Ok(None) => Err(format!("{} absent at head", f.filename)),
        Err(e) => Err(format!("{} unreadable at head: {e}", f.filename)),
    }
}

/// `retire_agent_skills` does nothing unless the source set holds at least
/// one readable `loom-*/SKILL.md` proven generated
/// ([`crate::agent_skills::is_generated`]).
fn release_ships_marked_skill(src: &dyn Source, tag: &str) -> Result<(), String> {
    let kids = src
        .upstream_children(Kind::Loom, SKILLS_UPSTREAM, tag)
        .map_err(|e| format!("{SKILLS_UPSTREAM} unreadable at {tag}: {e}"))?;
    for name in kids.iter().filter(|n| n.starts_with("loom-")) {
        let path = format!("{SKILLS_UPSTREAM}/{name}/SKILL.md");
        if let Ok(Some(text)) = src.upstream_text(Kind::Loom, &path, tag) {
            if is_generated(&text, MarkerSite::SkillMd) {
                return Ok(());
            }
        }
    }
    Err(format!(
        "{SKILLS_UPSTREAM} at {tag} ships no {} skill; the installer retires nothing",
        crate::agent_skills::MARKER
    ))
}

/// The strict Loom proof's admission of one removal (#16535): it must be
/// exactly what `resync-installed.sh`'s `remove_retired_files` does, so it
/// is the installer's work and not a hand deletion. `targets` are the exact
/// destinations resolved from [`RETIRED_LIST`] at the tag. The proof requires:
/// - the list names the path (`commands/loom/<f>` for
///   `.claude/commands/loom/<f>`, the form the installer reports in);
/// - the path is a mapped payload path whose `defaults/` counterpart is gone
///   at the tag — the installer deletes no path it cannot have shipped;
/// - the PR base held a regular file there ([`REGULAR`]): the installer
///   skips a symlink (`-L`), keeping a consumer's link, and removes nothing
///   that is absent or of any other mode.
///
/// A pin is checked before this and a merge-gate path never reaches it.
fn retired_removal(
    src: &dyn Source,
    f: &File,
    targets: &BTreeSet<String>,
    tag: &str,
    base: &str,
) -> Result<(), String> {
    let Some(up) = Kind::Loom.upstream_path(&f.filename) else {
        return Err(format!("{} is removed but is not a mapped payload path", f.filename));
    };
    if !targets.contains(&f.filename) {
        return Err(format!("{} is removed but not named in {RETIRED_LIST} at {tag}", f.filename));
    }
    if src
        .upstream_exists(Kind::Loom, &up, tag)
        .map_err(|e| format!("{up} unreadable at {tag}: {e}"))?
    {
        return Err(format!("{} is removed but {up} still exists at {tag}", f.filename));
    }
    base_holds_regular_file(src, &f.filename, base)
}

/// The PR base held a regular file ([`REGULAR`]) at `path`: the installer
/// skips a symlink (`-L`), keeping a consumer's link, and removes nothing
/// that is absent or of any other mode. A git tree reaches a path through
/// tree entries alone, so a regular file there has no symlinked ancestor.
fn base_holds_regular_file(src: &dyn Source, path: &str, base: &str) -> Result<(), String> {
    if base.is_empty() {
        return Err(format!("{path} is removed but the PR base is unreadable"));
    }
    match src.repo_mode(path, base) {
        Ok(Some(mode)) if REGULAR.contains(&mode.as_str()) => Ok(()),
        Ok(Some(mode)) => {
            Err(format!("{path} is removed but the PR base has mode {mode}, not a regular file"))
        }
        Ok(None) => Err(format!("{path} is removed but absent at the PR base")),
        Err(e) => Err(format!("{path} unreadable at the PR base: {e}")),
    }
}

/// The file at `path` in the PR base carries [`crate::agent_skills::MARKER`]
/// where the generator writes it (`site`): Loom generated it, and the consumer
/// never detached it. A file that only quotes the marker is the consumer's,
/// and the installer keeps it (#17962).
fn base_file_is_generated(
    src: &dyn Source,
    path: &str,
    base: &str,
    site: MarkerSite,
) -> Result<(), String> {
    let Some(text) = src
        .repo_text(path, base)
        .map_err(|e| format!("{path} unreadable at the PR base: {e}"))?
    else {
        return Err(format!("{path} is removed but absent at the PR base"));
    };
    if !is_generated(&text, site) {
        return Err(format!(
            "{path} is removed but the PR base copy has no {} line where the generator writes it",
            crate::agent_skills::MARKER
        ));
    }
    Ok(())
}

/// The `loom-<name>` component of a path under `.agents/skills/`, and what
/// follows it: `None` for any other shape, or for a name that is not a
/// skill's (`loom-` and at least one more character, never `.` or `..`).
fn generated_skill_parts(installed: &str) -> Option<(&str, &str)> {
    let rest = installed.strip_prefix(".agents/skills/")?;
    let (name, rest) = rest.split_once('/')?;
    (name.starts_with("loom-")
        && name.len() > "loom-".len()
        && name != "loom-."
        && name != "loom-..")
        .then_some((name, rest))
}

/// The `defaults/.agents/skills/loom-<name>` directory of a generated skill
/// mirror `.agents/skills/loom-<name>/SKILL.md`, or `None` when `installed`
/// does not have that exact shape.
fn generated_skill_dir(installed: &str) -> Option<String> {
    let (name, rest) = generated_skill_parts(installed)?;
    (rest == "SKILL.md").then(|| format!("{SKILLS_UPSTREAM}/{name}"))
}

/// A page beside a generated skill's `SKILL.md` (#17871):
/// `.agents/skills/loom-<name>/<path>`, `<path>` not the skill's own
/// `SKILL.md` and its basename not empty. A nested `SKILL.md` is a page too,
/// though only some installers visit it
/// ([`release_walks_nested_skill_md_in`]). The page's own path under [`SKILLS_UPSTREAM`] at the tag, and the installed path of
/// the skill's `SKILL.md` it sits beside; `None` when `installed` is not that
/// shape.
fn generated_skill_page(installed: &str) -> Option<(String, String)> {
    let (name, rest) = generated_skill_parts(installed)?;
    (rest != "SKILL.md" && rest.rsplit('/').next().is_some_and(|page| !page.is_empty())).then(
        || {
            (
                format!("{SKILLS_UPSTREAM}/{name}/{rest}"),
                format!(".agents/skills/{name}/SKILL.md"),
            )
        },
    )
}

/// The strict Loom proof's admission of a generated agent-skill removal:
/// `retire_agent_skills` (#12507) derives its retirement set (installed minus
/// shipped, gated on [`crate::agent_skills::MARKER`]), so
/// `defaults/.loom-retired.list` carries no entry for these mirrors (#16670,
/// #17282). The proof checks the installer's own predicate:
/// - [`SKILLS_UPSTREAM`] exists at the tag (an empty or pre-#8673 tree removes
///   nothing), and `skill_dir` (`defaults/.agents/skills/loom-<name>`) does
///   not;
/// - the PR base held a regular file ([`REGULAR`], with no symlinked ancestor
///   directory) at `f.filename`;
/// - that base file carries [`crate::agent_skills::MARKER`] as a whole line
///   where the generator writes it (#17962), proving Loom generated it and the consumer never detached it.
///
/// A pin (including `agents-skills/loom-<name>/SKILL.md`) is checked before
/// this, and a merge-gate path never reaches it.
fn retired_skill_removal(
    src: &dyn Source,
    f: &File,
    skill_dir: &str,
    tag: &str,
    base: &str,
) -> Result<(), String> {
    if !src
        .upstream_exists(Kind::Loom, SKILLS_UPSTREAM, tag)
        .map_err(|e| format!("{SKILLS_UPSTREAM} unreadable at {tag}: {e}"))?
    {
        return Err(format!("{} is removed but {SKILLS_UPSTREAM} is absent at {tag}", f.filename));
    }
    if src
        .upstream_exists(Kind::Loom, skill_dir, tag)
        .map_err(|e| format!("{skill_dir} unreadable at {tag}: {e}"))?
    {
        return Err(format!("{} is removed but {skill_dir} still exists at {tag}", f.filename));
    }
    base_holds_regular_file(src, &f.filename, base)?;
    base_file_is_generated(src, &f.filename, base, MarkerSite::SkillMd)
}

/// A release retires a page only through an installer that makes that
/// removal ([`release_retires_pages_in`]): read once per proof, from the
/// installer script at the tag. `Ok` holds whether that installer also visits
/// a page named `SKILL.md` ([`release_walks_nested_skill_md_in`]).
fn release_retires_pages(src: &dyn Source, tag: &str) -> Result<bool, String> {
    let script = src
        .upstream_text(Kind::Loom, RESYNC_INSTALLED, tag)
        .map_err(|e| format!("{RESYNC_INSTALLED} unreadable at {tag}: {e}"))?
        .ok_or_else(|| format!("{RESYNC_INSTALLED} is not a file at {tag}"))?;
    if !release_retires_pages_in(&script) {
        return Err(format!(
            "{RESYNC_INSTALLED} at {tag} does not define `{PAGE_REMOVAL}()`: that installer \
             retires no skill page"
        ));
    }
    Ok(release_walks_nested_skill_md_in(&script))
}

/// Whether the installer `script` walks every regular file of a skill, so a
/// nested `SKILL.md` is a candidate. Earlier walks add `! -name SKILL.md` and
/// keep it; any line but [`PAGE_WALK`] counts as such a walk.
pub(crate) fn release_walks_nested_skill_md_in(script: &str) -> bool {
    script.lines().any(|line| line.trim_start() == PAGE_WALK)
}

/// Whether the installer `script` defines [`PAGE_REMOVAL`]: a line that is
/// the function's name and nothing but its `() {`.
pub(crate) fn release_retires_pages_in(script: &str) -> bool {
    script
        .lines()
        .any(|line| line.strip_suffix("() {") == Some(PAGE_REMOVAL))
}

/// The strict Loom proof's admission of a removed page beside a generated
/// skill's `SKILL.md` (#17871). `retire_agent_skills` walks every `loom-*`
/// directory for a file it no longer generates at that path, so the skill
/// itself may still ship. The proof checks the installer's own predicate,
/// and is never looser than either installer:
/// - [`SKILLS_UPSTREAM`] exists at the tag, and `page` does not: any entry
///   there, a link or a directory included, is a page the release ships;
/// - the PR base held a regular file at `f.filename` ([`REGULAR`], reached
///   through tree entries alone, so never under a symlinked directory — the
///   one case `find` steps over);
/// - that base file carries [`crate::agent_skills::MARKER`] as a whole line
///   where the generator writes it (#17962), proving Loom generated it and the consumer never detached it;
/// - the skill's own `SKILL.md` (`skill_md`) in the PR base is a regular
///   file or absent. A directory there makes the skill the workspace's in
///   both installers, a symlink in the native one (`not_a_file`); the shell
///   walk's `-f` would follow a link, so on this point the proof is the
///   stricter of the two.
///
/// The release is gated before this: it ships a marker-bearing skill
/// ([`release_ships_marked_skill`]) and its installer makes this removal
/// ([`release_retires_pages`]). A pin (including
/// `agents-skills/loom-<name>/<path>`) is checked before it too, and a
/// merge-gate path never reaches it.
fn retired_page_removal(
    src: &dyn Source,
    f: &File,
    page: &str,
    skill_md: &str,
    tag: &str,
    base: &str,
) -> Result<(), String> {
    if !src
        .upstream_exists(Kind::Loom, SKILLS_UPSTREAM, tag)
        .map_err(|e| format!("{SKILLS_UPSTREAM} unreadable at {tag}: {e}"))?
    {
        return Err(format!("{} is removed but {SKILLS_UPSTREAM} is absent at {tag}", f.filename));
    }
    if src
        .upstream_exists(Kind::Loom, page, tag)
        .map_err(|e| format!("{page} unreadable at {tag}: {e}"))?
    {
        return Err(format!("{} is removed but {page} still exists at {tag}", f.filename));
    }
    if base.is_empty() {
        return Err(format!("{} is removed but the PR base is unreadable", f.filename));
    }
    match src.repo_mode(skill_md, base) {
        Ok(None) => {}
        Ok(Some(mode)) if REGULAR.contains(&mode.as_str()) => {}
        Ok(Some(mode)) => {
            return Err(format!(
                "{} is removed but its skill's {skill_md} has mode {mode} at the PR base, not a \
                 regular file",
                f.filename
            ));
        }
        Err(e) => return Err(format!("{skill_md} unreadable at the PR base: {e}")),
    }
    base_holds_regular_file(src, &f.filename, base)?;
    base_file_is_generated(src, &f.filename, base, MarkerSite::Page)
}

/// How the daemon's attempt to land its own resync PR ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Waived {
    /// Merged (or handed to the repo's merge queue) by the daemon on the
    /// waiver proof. The PR carries `loom:pr`, never `loom:review-requested`.
    Landed(String),
    /// Not provable or not green: the ordinary lane (`loom:review-requested`).
    Lane(String),
    /// A gate says not now (`fleet.autoApply` off, not H0): nothing is done
    /// and the ordinary lane is left to the caller.
    Held(String),
}

impl Waived {
    /// The status word: `landed-by-daemon`, `handed-to-lane` or `held`.
    #[must_use]
    pub fn word(&self) -> &'static str {
        match self {
            Self::Landed(_) => "landed-by-daemon",
            Self::Lane(_) => "handed-to-lane",
            Self::Held(_) => "held",
        }
    }

    /// The reason.
    #[must_use]
    pub fn reason(&self) -> &str {
        match self {
            Self::Landed(r) | Self::Lane(r) | Self::Held(r) => r,
        }
    }
}

/// Checks on one head, as `forge wait-checks` reports them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Checks {
    Green,
    /// Red, pending, none, moved or unreadable: the reason.
    NotGreen(String),
}

/// The writes of a landing.
pub trait Landing {
    /// Checks on exactly `head`.
    fn checks(&self, number: u32, head: &str) -> Checks;
    /// The PR's current label names.
    fn labels(&self, number: u32) -> Result<Vec<String>, String>;
    /// Add and remove labels on the PR.
    fn relabel(&self, number: u32, add: &[&str], remove: &[&str]) -> Result<(), String>;
    /// Post a comment on the PR.
    fn comment(&self, number: u32, body: &str) -> Result<(), String>;
    /// Merge through the repo's `merge-pr.sh`, pinned to `head`.
    fn merge(&self, number: u32, head: &str) -> Result<(), String>;
}

/// `a`, `a` and `b`, or `a`, `b` and `c`, each in backticks: the list form
/// the record comment's exception clause reads.
fn backticked(paths: &[&str]) -> String {
    match paths {
        [] => String::new(),
        [one] => format!("`{one}`"),
        [a, b] => format!("`{a}` and `{b}`"),
        [init @ .., last] => format!(
            "{} and `{last}`",
            init.iter()
                .map(|p| format!("`{p}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// The waiver record posted as the merge comment. Each file the proof
/// admitted without a blob compare — the settings, co-owned and rendered
/// files in the record, the install metadata when `meta_admitted` names its
/// kind, and every removal in `retired_removed` — is excepted from the
/// byte-identical claim, and one sentence says what vouched for it instead.
#[must_use]
pub fn record_comment(
    tag: &str,
    head: &str,
    record: &[(String, String)],
    gate_paths_included: bool,
    meta_admitted: Option<Kind>,
    retired_removed: &[String],
) -> String {
    // The paths proved on their diff, not by blob compare (#16202, #16325):
    // each present one is carved out of the byte-identical claim and named
    // with how it was proved.
    let (mut except, mut proved): (Vec<&str>, Vec<String>) = [
        (
            SETTINGS,
            format!(
                "`{SETTINGS}` has no `defaults/` counterpart: it was proved by recomputing the \
                 installer's hook wiring from the base with the head's `.loom/hooks/` scripts that \
                 are the tag's `defaults/hooks/` or are pinned in `.loom/resync-ignore`, and \
                 comparing the head with it as JSON, not by blob compare."
            ),
        ),
        (
            LABELS,
            format!(
                "`{LABELS}` is co-owned with the repo: it was proved by recomputing the \
                 resync's rewrite of the base (only the block between the managed markers \
                 replaced, with the tag's block) and comparing the head with it, not by blob \
                 compare."
            ),
        ),
        (
            GITIGNORE,
            format!(
                "`{GITIGNORE}` is co-owned with the repo: it was proved by checking the head is \
                 the base with only Loom's own ignore patterns added, not by blob compare."
            ),
        ),
        (
            HOOKS_JSON,
            format!(
                "`{HOOKS_JSON}` is co-owned with the repo: it was proved by checking the head is \
                 the base with only its `loom-guards` key replaced by the bundle the tag's \
                 `resync-installed.sh` generates (the bundle alone, for a file the PR adds), not \
                 by blob compare."
            ),
        ),
    ]
    .into_iter()
    .filter(|(path, _)| record.iter().any(|(p, _)| p == path))
    .unzip();
    if let Some(kind) = meta_admitted {
        let (path, key) = (kind.meta_path(), kind.meta_key());
        except.push(path);
        proved.push(format!(
            "`{path}` has no `defaults/` counterpart: it was admitted on the head's `{key}` \
             equalling the title's version, not by blob compare."
        ));
    }
    if !retired_removed.is_empty() {
        let names: Vec<&str> = retired_removed.iter().map(String::as_str).collect();
        except.extend(names.iter().copied());
        let (pages, rest): (Vec<&str>, Vec<&str>) = names
            .into_iter()
            .partition(|p| generated_skill_page(p).is_some());
        let (skills, listed): (Vec<&str>, Vec<&str>) = rest
            .into_iter()
            .partition(|p| generated_skill_dir(p).is_some());
        if !listed.is_empty() {
            proved.push(if listed.len() == 1 {
                format!(
                    "{} is a removal, not a byte-copy: `{RETIRED_LIST}` at the tag names it, it \
                     has no `defaults/` counterpart there, and the PR base held a regular file at \
                     that path, so it is exactly what `resync-installed.sh` removes.",
                    backticked(&listed)
                )
            } else {
                format!(
                    "{} are removals, not byte-copies: `{RETIRED_LIST}` at the tag names each, \
                     none has a `defaults/` counterpart there, and the PR base held a regular \
                     file at each path, so each is exactly what `resync-installed.sh` removes.",
                    backticked(&listed)
                )
            });
        }
        if !skills.is_empty() {
            let marker = crate::agent_skills::MARKER;
            proved.push(if skills.len() == 1 {
                format!(
                    "{} is a removal, not a byte-copy: `{SKILLS_UPSTREAM}` at the tag ships no \
                     counterpart for it, and the PR base held a regular file carrying `{marker}`, \
                     so it is a generated skill mirror `retire_agent_skills` removes.",
                    backticked(&skills)
                )
            } else {
                format!(
                    "{} are removals, not byte-copies: `{SKILLS_UPSTREAM}` at the tag ships no \
                     counterpart for any of them, and the PR base held a regular file carrying \
                     `{marker}` at each path, so each is a generated skill mirror \
                     `retire_agent_skills` removes.",
                    backticked(&skills)
                )
            });
        }
        if !pages.is_empty() {
            let marker = crate::agent_skills::MARKER;
            proved.push(if pages.len() == 1 {
                format!(
                    "{} is a removal, not a byte-copy: `{SKILLS_UPSTREAM}` at the tag ships no \
                     such page, the release's installer defines `{PAGE_REMOVAL}()`, and the PR \
                     base held a regular file carrying `{marker}`, so it is a page of a \
                     generated skill `retire_agent_skills` removes.",
                    backticked(&pages)
                )
            } else {
                format!(
                    "{} are removals, not byte-copies: `{SKILLS_UPSTREAM}` at the tag ships \
                     none of them, the release's installer defines `{PAGE_REMOVAL}()`, and the \
                     PR base held a regular file carrying `{marker}` at each path, so each is a \
                     page of a generated skill `retire_agent_skills` removes.",
                    backticked(&pages)
                )
            });
        }
    }
    let heading = format!(
        "**Resync waiver (daemon): ELIGIBLE** against `{tag}` at head `{head}` \
         (gate_paths_included={gate_paths_included}, files={}).",
        record.len()
    );
    if record.is_empty() {
        return format!(
            "{heading}\n\n{} Checks are green on this head. The daemon merges this resync PR \
             through `merge-pr.sh`.\n",
            proved.join(" ")
        );
    }
    let (scope, wiring) = if except.is_empty() {
        (String::new(), String::new())
    } else {
        (format!("except {} ", backticked(&except)), format!("{} ", proved.join(" ")))
    };
    format!(
        "{heading}\n\n\
         Every changed file {scope}is byte-identical to its `defaults/` counterpart at the tag \
         (blob SHA), and checks are green on this head. {wiring}The daemon merges this resync PR \
         itself through `merge-pr.sh`; no Judge or Champion decision applies to a byte-copy of \
         a tag.\n\n\
         ```\n{}```\n",
        Verdict::record_lines(record)
    )
}

/// Run the strict proof (every changed file, not only the kept set) and, if it
/// holds with green checks on the same head, merge.
/// The caller labels `loom:review-requested` on anything but [`Waived::Landed`].
pub fn land(src: &dyn Source, landing: &dyn Landing, number: u32) -> Waived {
    let (tag, head, target, record, gate, meta_admitted, retired_removed) =
        match prove(src, number, true) {
            Verdict::Eligible {
                tag,
                head,
                target,
                record,
                gate_paths_included,
                meta_admitted,
                retired_removed,
            } => (tag, head, target, record, gate_paths_included, meta_admitted, retired_removed),
            Verdict::NotEligible(why) => {
                return Waived::Lane(format!("waiver proof failed: {why}"))
            }
        };
    if let Checks::NotGreen(why) = landing.checks(number, &head) {
        return Waived::Lane(format!("checks not green on {head}: {why}"));
    }
    // `loom:pr` may already be a Judge's approval: add it only if absent, and
    // take back only what this call added.
    let had_pr = match landing.labels(number) {
        Ok(l) => l.iter().any(|n| n == "loom:pr"),
        Err(e) => return Waived::Lane(format!("could not read labels: {e}")),
    };
    if !had_pr {
        if let Err(e) = landing.relabel(number, &["loom:pr"], &[]) {
            return Waived::Lane(format!("could not label loom:pr: {e}"));
        }
    }
    // The merge helper enforces the head alone. Compare the destination
    // with the proof immediately before calling it.
    let same_destination = target.is_some_and(|(branch, tip)| {
        src.pr(number).is_ok_and(|live| {
            live.head_sha == head
                && live.base_ref == branch
                && src.base_tip(&branch).is_ok_and(|live_tip| live_tip == tip)
        })
    });
    let merged = if same_destination {
        landing
            .merge(number, &head)
            .map_err(|e| format!("merge-pr.sh refused: {e}"))
    } else {
        Err("the PR's head, destination branch or its tip changed".to_string())
    };
    match merged {
        Ok(()) => {
            // Record only a merge that happened: a refusal retried every pass
            // must not accumulate "the daemon merges this" comments.
            let _ = landing.comment(
                number,
                &record_comment(&tag, &head, &record, gate, meta_admitted, &retired_removed),
            );
            let files = record.len();
            // The status line (and the caller's log line) carry the telemetry.
            let landed = format!(
                "merged on the waiver proof against {tag} (tag={tag} files={files} \
                 gate_paths_included={gate})"
            );
            log::info!(
                "resync_waiver: PR #{number} landed: tag={tag} head={head} files={files} \
                 gate_paths_included={gate} retired_removed={} daemon={}",
                retired_removed.len(),
                env!("CARGO_PKG_VERSION")
            );
            Waived::Landed(landed)
        }
        Err(e) => {
            if !had_pr {
                // Put the PR back on the ordinary lane's label.
                let _ = landing.relabel(number, &[], &["loom:pr"]);
            }
            Waived::Lane(e)
        }
    }
}

#[cfg(test)]
mod glob_tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn glob_matches_bash_star_semantics() {
        assert!(glob("*judge*", ".loom/roles/judge.md"));
        assert!(glob("*merge-pr.sh", ".loom/scripts/merge-pr.sh"));
        assert!(!glob("*merge-pr.sh", ".loom/scripts/merge-pr.sh.bak"));
        assert!(glob(".githooks/*", ".githooks/pre-push"));
        assert!(!glob(".githooks/*", "x/.githooks/pre-push"));
        assert!(glob("*a*b*", "xaxbx"));
        assert!(!glob("*ab", "b"));
        assert!(!glob("a*a", "a"));
    }

    #[test]
    fn upstream_map_follows_the_surface_map() {
        assert_eq!(
            upstream_path(".loom/hooks/guard-x.sh").as_deref(),
            Some("defaults/hooks/guard-x.sh")
        );
        assert_eq!(upstream_path(".loom/roles/judge.md"), None);
        assert_eq!(
            strict_upstream_path(".loom/roles/judge.md").as_deref(),
            Some("defaults/roles/judge.md")
        );
        assert_eq!(
            strict_upstream_path(".agents/skills/loom-judge/SKILL.md").as_deref(),
            Some("defaults/.agents/skills/loom-judge/SKILL.md")
        );
        assert_eq!(upstream_path(".claude/settings.json"), None);
        assert_eq!(strict_upstream_path(".claude/settings.json"), None);
        for (installed, up) in [
            (".claude/README.md", "defaults/.claude/README.md"),
            (".github/CONFIGURATION.md", "defaults/.github/CONFIGURATION.md"),
            (".loom/README.md", "defaults/.loom-README.md"),
            (".loom/biome.jsonc", "defaults/.loom/biome.jsonc"),
            (".claude/biome.jsonc", "defaults/.claude/biome.jsonc"),
            (".loom/pricing.json", "defaults/pricing.json"),
        ] {
            assert_eq!(strict_upstream_path(installed).as_deref(), Some(up));
            assert_eq!(upstream_path(installed), None);
        }
        assert_eq!(strict_upstream_path(".claude/README.md.bak"), None);
        assert_eq!(strict_upstream_path(".github/CONFIGURATION.md.bak"), None);
    }

    #[test]
    fn symlink_target_resolves_relative_to_the_link_under_defaults() {
        assert_eq!(
            symlink_target(
                "defaults/roles/judge-ci-red.md",
                "../.claude/commands/loom/judge-ci-red.md"
            )
            .as_deref(),
            Ok("defaults/.claude/commands/loom/judge-ci-red.md")
        );
        assert_eq!(
            symlink_target("defaults/roles/a.md", "./b.md").as_deref(),
            Ok("defaults/roles/b.md")
        );
        for target in [
            "../../etc/passwd",
            "/etc/passwd",
            "..",
            "../roles/../..",
            "",
        ] {
            assert!(symlink_target("defaults/roles/a.md", target).is_err(), "{target}");
        }
    }

    /// Every `sync_one "$DEFAULTS_DIR/<src>" "$WRITE_ROOT/<dst>"` call in
    /// `resync-installed.sh` copies one single-file surface, so [`SINGLE_FILES`]
    /// must name exactly those and nothing else: one growing without the other
    /// fails here (#16131). Same shape as `resync_surface_parity_tests.rs`.
    #[test]
    fn single_file_map_mirrors_resync_installed_copy_lines() {
        let script = include_str!("../../../../defaults/scripts/resync-installed.sh");
        let mut copied = BTreeSet::new();
        for line in script.lines() {
            let Some(rest) = line.trim().strip_prefix("sync_one \"$DEFAULTS_DIR/") else {
                continue;
            };
            let (src, tail) = rest
                .split_once("\" \"$WRITE_ROOT/")
                .unwrap_or_else(|| panic!("unparsable sync_one line: {line}"));
            let dst = tail
                .split_once('"')
                .map_or_else(|| panic!("unparsable sync_one line: {line}"), |(dst, _)| dst);
            copied.insert((dst.to_string(), format!("defaults/{src}")));
        }
        assert!(
            !copied.is_empty(),
            "no single-file sync_one line found in resync-installed.sh: the parser is stale"
        );
        let mapped = SINGLE_FILES
            .iter()
            .map(|(from, to)| ((*from).to_string(), (*to).to_string()))
            .collect::<BTreeSet<_>>();
        assert_eq!(mapped, copied);
    }

    /// The release declares its `loom-guards` bundle as a `jq -nc` object
    /// literal. The proof reads it as data (#17427), so bare keys are quoted
    /// and nothing jq would evaluate gets through.
    #[test]
    fn jq_object_reads_bare_keys_and_refuses_anything_jq_would_evaluate() {
        let data = r#"{PreToolUse: [{matcher: "*", hooks: [{type: "command",
            command: "../.loom/hooks/guard-agy-bridge.sh"}]}], Stop: [{type: "command",
            command: "a\"b"}], on: true, off: false, none: null, n: 1.5e3}"#;
        assert_eq!(
            jq_object(data),
            Some(serde_json::json!({
                "PreToolUse": [{"matcher": "*", "hooks": [{"type": "command",
                    "command": "../.loom/hooks/guard-agy-bridge.sh"}]}],
                "Stop": [{"type": "command", "command": "a\"b"}],
                "on": true, "off": false, "none": null, "n": 1.5e3
            }))
        );
        for refused in [
            "{a: $x}",
            "{a: env.HOME}",
            "{a: .b}",
            "{a: \"x\\(1)y\"}",
            "{a: 1 # comment}",
            "{a: [1, b]}",
            "{a: 1,}",
            "{a: b: 1}",
            "{a: 1",
            "}{",
            "{a: \"unterminated}",
            "{a: 1x}",
            "{a: 1e}",
            "",
        ] {
            assert_eq!(jq_object(refused), None, "{refused}");
        }
        // Only `ensure_agents_hooks_json`'s own literal, inside its function.
        let script = include_str!("../../../../defaults/scripts/resync-installed.sh");
        let bundle = release_bundle_in(script).expect("this release declares its bundle");
        assert_eq!(bundle, crate::init::scaffolding::canonical_agy_loom_guards_bundle());
        assert_eq!(release_bundle_in(""), None);
        assert_eq!(
            release_bundle_in(
                "ensure_agents_hooks_json() {\n  bundle=\"$(jq -nc '{a: 1}' 2>/dev/null)\"\n}\n"
            ),
            Some(serde_json::json!({"a": 1}))
        );
        // A literal outside the function is not the declaration.
        assert_eq!(
            release_bundle_in(
                "bundle=\"$(jq -nc '{a: 1}' 2>/dev/null)\"\nensure_agents_hooks_json() {\n  :\n}\n"
            ),
            None
        );
        // Nor is one the function no longer renders through `jq -nc`.
        assert_eq!(
            release_bundle_in("ensure_agents_hooks_json() {\n  jq -n -c '{a: 1}'\n}\n"),
            None
        );
    }

    /// This release's installer makes the page retirement the proof reads
    /// ([`release_retires_pages_in`], #17871): a function renamed would
    /// silently hand every page removal to the ordinary lane.
    #[test]
    fn this_release_installer_retires_skill_pages() {
        let script = include_str!("../../../../defaults/scripts/resync-installed.sh");
        assert!(
            release_retires_pages_in(script),
            "resync-installed.sh no longer defines `retire_agent_skill_file() {{`"
        );
        // Only the definition, as a whole line.
        for not_a_definition in [
            "# retire_agent_skill_file() {\n",
            "retire_agent_skill_file () {\n",
            "retire_agent_skill_file() { x; }\n",
            "",
        ] {
            assert!(!release_retires_pages_in(not_a_definition), "{not_a_definition:?}");
        }
    }
}

#[cfg(test)]
#[path = "../tests/workspace_resync_waiver.rs"]
mod tests;
