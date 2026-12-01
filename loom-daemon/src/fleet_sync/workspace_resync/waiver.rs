//! The resync waiver (#13096) as one native implementation, and the daemon's
//! landing of its own resync pull request on it (#13487).
//!
//! A `chore(loom): resync installed Loom to vX` PR copies files Loom already
//! reviewed and merged. [`evaluate`] is the mechanical proof that a PR is
//! exactly that: the title shape, an install-set-only file list whose
//! merge-gate paths, if any, are byte-copies of a published release's tag
//! (#13982), the metadata at the head naming the same version, the tag
//! existing, a complete file list, and every kept-set file byte-identical
//! (blob SHA) to its `defaults/` counterpart at the tag — save two kinds
//! that have no counterpart to compare: the repo-owned
//! `.claude/settings.json`, proved to be exactly the installer's hook wiring
//! (#16142), and the dated guides `.loom/CLAUDE.md` / `.loom/AGENTS.md`,
//! proved to be exactly the tag's template rendered with the install date the
//! base file records (#16368), which is what the daemon resync writes. Every
//! read that fails, and every surprise, is `NotEligible`: the proof fails
//! closed.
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

/// The launcher every project-level Loom hook entry routes through
/// (`hook_wiring::wire`'s command). Present, it must be the tag's before any
/// entry it launches is vouched for.
const LAUNCHER: &str = ".loom/hooks/hook-wiring.sh";

/// The template of a dated guide under `defaults/`: the same path as the
/// installed file, which is where the resync stages it from
/// (`surfaces::dated_guides` names the guides).
fn guide_template(installed: &str) -> String {
    format!("defaults/{installed}")
}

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

/// [`upstream_path`] plus the surfaces the install surface map leaves out:
/// roles and the generated skill copies (#13665), and the single files
/// ([`SINGLE_FILES`], #16131). All are committed under `defaults/` in the tag,
/// so a blob compare is equivalent to regenerating. The Loom proof uses it for
/// the daemon's strict landing and Champion's non-strict waiver alike (#13982).
fn strict_upstream_path(installed: &str) -> Option<String> {
    if let Some((_, to)) = SINGLE_FILES.iter().find(|(from, _)| *from == installed) {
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

/// The `rjwalters/repo` source path of an installed Repo Skills path, per that
/// installer's own copy lines (#13435). `None` when the path has none.
#[must_use]
pub fn repo_skills_upstream_path(installed: &str) -> Option<String> {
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

/// Which resync the PR claims to be: Loom's own, or the Repo Skills bump
/// (#13435), which runs the same rule against the `rjwalters/repo` tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Loom,
    RepoSkills,
}

impl Kind {
    /// The repo whose tag and blobs the PR must byte-match.
    #[must_use]
    pub fn upstream(self) -> &'static str {
        match self {
            Self::Loom => "2AMLogic/loom",
            Self::RepoSkills => "rjwalters/repo",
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
    /// #16131): under `.github/` only `CONFIGURATION.md` is a surface.
    fn in_install_set(self, file: &str) -> bool {
        match self {
            Self::Loom => {
                file.starts_with(".loom/")
                    || file.starts_with(".claude/")
                    || file.starts_with(".agents/skills/")
                    || SINGLE_FILES.iter().any(|(from, _)| *from == file)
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

/// Every read the proof makes. `Err` is any failure to read: the proof treats
/// it as `NotEligible`.
pub trait Source {
    /// The PR: title, head SHA, `changed_files`.
    fn pr(&self, number: u32) -> Result<Pr, String>;
    /// Every changed file, all pages.
    fn files(&self, number: u32) -> Result<Vec<File>, String>;
    /// `kind.meta_path()` at `sha` in the PR's repo.
    fn metadata(&self, kind: Kind, sha: &str) -> Result<String, String>;
    /// Whether `refs/tags/<tag>` exists in `kind.upstream()`.
    fn tag_exists(&self, kind: Kind, tag: &str) -> Result<bool, String>;
    /// Whether `tag` in `kind.upstream()` is a published, non-draft release.
    fn release_published(&self, kind: Kind, tag: &str) -> Result<bool, String>;
    /// The paths pinned in `.loom/resync-ignore` at `sha` in the PR's repo
    /// (empty when the file does not exist). `Err` on any other failure.
    fn resync_ignore(&self, sha: &str) -> Result<Vec<String>, String>;
    /// The blob SHA of `path` at `tag` in `kind.upstream()`; `None` when it is
    /// not a file there.
    fn upstream_blob(&self, kind: Kind, path: &str, tag: &str) -> Result<Option<String>, String>;
    /// The text of `path` at `tag` in `kind.upstream()`; `None` when it is not
    /// a file there. `Err` on any other failure.
    fn upstream_text(&self, kind: Kind, path: &str, tag: &str) -> Result<Option<String>, String>;
    /// The text of `path` at `sha` in the PR's repo; `None` when it is not a
    /// file there. `Err` on any other failure.
    fn repo_text(&self, path: &str, sha: &str) -> Result<Option<String>, String>;
    /// The blob SHA of `path` at `sha` in the PR's repo; `None` when it is
    /// not a file there. `Err` on any other failure.
    fn repo_blob(&self, path: &str, sha: &str) -> Result<Option<String>, String>;
}

/// What the proof concluded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Eligible {
        tag: String,
        head: String,
        /// One `(path, blob sha)` per kept-set file.
        record: Vec<(String, String)>,
        /// Whether a merge-gate path is among the byte-checked files
        /// (#13665, #13982).
        gate_paths_included: bool,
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

/// Whether `path` is pinned by a `.loom/resync-ignore` entry. Entries are
/// `.loom/`-relative and matched exactly; a path is also tried relative to
/// `.claude/` and `.agents/`, and a leading `./` or `.loom/` on an entry is
/// tolerated, so the check errs toward refusing.
fn pinned(ignore: &[String], path: &str) -> bool {
    let forms = [
        Some(path),
        path.strip_prefix(".loom/"),
        path.strip_prefix(".claude/"),
        path.strip_prefix(".agents/"),
        path.strip_prefix('.'),
    ];
    ignore.iter().any(|raw| {
        let e = raw.trim().trim_start_matches("./");
        let e = e.strip_prefix(".loom/").unwrap_or(e);
        !e.is_empty()
            && forms
                .iter()
                .flatten()
                .any(|f| f.strip_prefix(".loom/").unwrap_or(f) == e)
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
/// at the head and byte-identical to the tag's `defaults/hooks/` are wired
/// into that expectation, so a resync that wires anything else, or carries
/// any other difference — a repo-owned hook, a changed command, a permission
/// entry, a hand-edited timeout — does not match. No command is matched by
/// shape. An unreadable input or a parse failure is `Err` too: the caller
/// holds the PR.
fn settings_wiring(src: &dyn Source, head: &str, base: &str, tag: &str) -> Result<(), String> {
    use crate::init::hook_wiring::{wire, Wired};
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
        .repo_blob(LAUNCHER, head)
        .map_err(|e| format!("{LAUNCHER} unreadable at head: {e}"))?
    {
        match src.upstream_blob(Kind::Loom, &defaults_hook("hook-wiring.sh"), tag) {
            Ok(Some(up)) if !up.is_empty() && up == sha => {}
            Ok(_) => return Err(format!("{LAUNCHER} differs from {tag}")),
            Err(e) => return Err(format!("{LAUNCHER} unreadable at {tag}: {e}")),
        }
    }
    let verified = verified_scripts(src, head, tag)?;
    let expected = match wire(&base_text, |name| verified.contains(name)) {
        Wired::Unchanged => base_text,
        Wired::Changed(text) => text,
        Wired::Unusable(why) => return Err(format!("{SETTINGS} at base: {why}")),
    };
    let (Some(h), Some(e)) = (parse_object(&head_text), parse_object(&expected)) else {
        return Err(format!("{SETTINGS} at head is not a JSON object"));
    };
    if canonical(&h) == canonical(&e) {
        Ok(())
    } else {
        Err(format!("{SETTINGS} is not the installer's hook wiring"))
    }
}

/// The dated-guide carve-out (#16368). `.loom/CLAUDE.md` and `.loom/AGENTS.md`
/// are each rendered from one committed template, with the install date the
/// installed file records, so no blob compare can vouch for them. The daemon
/// resync re-renders them that way on every pass (`surfaces::stage_guide`);
/// here the head must be exactly that output — `surfaces::rerender_guide`,
/// the function the resync itself calls — for the tag's template over the
/// base file. The date is the base's and the template is the tag's, so a hand
/// edit, a changed date, a template the tag does not carry, or a guide the
/// PR adds (no base to keep the date of) does not match. The render is
/// `resync-installed.sh`'s own too (a parity test holds the two equal). An
/// unreadable template, base or head is `Err` as well: the caller holds the
/// PR.
fn guide_render(
    src: &dyn Source,
    installed: &str,
    head: &str,
    base: &str,
    tag: &str,
) -> Result<(), String> {
    use crate::init::payload::surfaces::{rerender_guide, GuideHold};
    if base.is_empty() {
        return Err(format!("{installed} unreadable at base"));
    }
    let template = guide_template(installed);
    let Some(base_text) = src
        .repo_text(installed, base)
        .map_err(|e| format!("{installed} unreadable at base: {e}"))?
    else {
        return Err(format!(
            "{installed} is absent at base: a guide the PR adds has no install date to keep"
        ));
    };
    let Some(head_text) = src
        .repo_text(installed, head)
        .map_err(|e| format!("{installed} unreadable at head: {e}"))?
    else {
        return Err(format!("{installed} unreadable at head"));
    };
    let Some(tmpl) = src
        .upstream_text(Kind::Loom, &template, tag)
        .map_err(|e| format!("{template} unreadable at {tag}: {e}"))?
    else {
        return Err(format!("{template} is not a file at {tag}"));
    };
    let expected = rerender_guide(&tmpl, &base_text).map_err(|hold| match hold {
        GuideHold::InstallerOnly(needed) => {
            format!("{template} at {tag} needs {needed:?}, which only the installer can fill")
        }
        GuideHold::NoInstallDate => format!("{installed} at base records no install date"),
    })?;
    if expected == head_text {
        Ok(())
    } else {
        Err(format!(
            "{installed} is not {tag}:{template} rendered with the base's install date"
        ))
    }
}

/// The hook scripts present at the head whose blob is the tag's
/// `defaults/hooks/<name>`: the only ones the carve-out vouches for. An
/// unreadable blob is `Err`; an absent one is simply not verified, as the
/// installer never wires an absent script.
fn verified_scripts(
    src: &dyn Source,
    head: &str,
    tag: &str,
) -> Result<BTreeSet<&'static str>, String> {
    use crate::init::hook_wiring::HOOKS;
    let mut verified = BTreeSet::new();
    for (_, _, name, _) in HOOKS.iter().copied() {
        if verified.contains(name) {
            continue;
        }
        let path = format!(".loom/hooks/{name}");
        let Some(sha) = src
            .repo_blob(&path, head)
            .map_err(|e| format!("{path} unreadable at head: {e}"))?
        else {
            continue;
        };
        match src.upstream_blob(Kind::Loom, &defaults_hook(name), tag) {
            Ok(Some(up)) if !up.is_empty() && up == sha => {
                verified.insert(name);
            }
            Ok(_) => {}
            Err(e) => return Err(format!("{} unreadable at {tag}: {e}", defaults_hook(name))),
        }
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
/// mapping fails it.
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
        _ => return no(format!("tag {tag} not found upstream")),
    }
    let Ok(files) = src.files(number) else {
        return no("files unreadable");
    };
    if files.is_empty() || files.len() != pr.changed_files {
        return no("files read incomplete");
    }
    // A pin is the repo's declaration that a path is its own: the daemon never
    // lands a resync that touches one (#13665).
    if strict {
        let Ok(ignore) = src.resync_ignore(&pr.head_sha) else {
            return no(".loom/resync-ignore unreadable");
        };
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
    let mut record = Vec::new();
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
        if !is_test && (matches_any(GATE, &f.filename) || matches_any(GATE, prev)) {
            if !relax_gate {
                return no(format!("{} is a merge-gate path", f.filename));
            }
            gate_paths_included = true;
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
            continue;
        }
        if !strict && !(matches_any(KEPT_SET, &f.filename) || matches_any(KEPT_SET, prev)) {
            continue;
        }
        if f.status != "added" && f.status != "modified" {
            return no(format!("{} is {}", f.filename, f.status));
        }
        // The one kept-set file with no `defaults/` counterpart is proved on
        // its diff instead; the record pins the head blob that proof read.
        if kind == Kind::Loom && f.filename == SETTINGS {
            if let Err(why) = settings_wiring(src, &pr.head_sha, &pr.base_sha, &tag) {
                return no(why);
            }
            record.push((f.filename.clone(), f.sha.clone()));
            continue;
        }
        // A dated guide is proved on its render the same way; the record pins
        // the head blob that proof read.
        if kind == Kind::Loom
            && crate::init::payload::surfaces::dated_guides().any(|g| g == f.filename)
        {
            if let Err(why) = guide_render(src, &f.filename, &pr.head_sha, &pr.base_sha, &tag) {
                return no(why);
            }
            record.push((f.filename.clone(), f.sha.clone()));
            continue;
        }
        let Some(up) = kind.upstream_path(&f.filename) else {
            return no(format!("{} has no upstream counterpart", f.filename));
        };
        match src.upstream_blob(kind, &up, &tag) {
            Ok(Some(sha)) if !sha.is_empty() && sha == f.sha => {
                record.push((f.filename.clone(), f.sha.clone()));
            }
            _ => return no(format!("{} differs from {tag}:{up}", f.filename)),
        }
    }
    if record.is_empty()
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
            _ => {
                return no(format!(
                    "tag {tag} is not a published release upstream; merge-gate files need one"
                ));
            }
        }
    }
    match src.pr(number) {
        Ok(again) if again.head_sha == pr.head_sha => Verdict::Eligible {
            tag,
            head: pr.head_sha,
            record,
            gate_paths_included,
        },
        _ => no("head moved while reading"),
    }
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

/// Every `path` in `paths`, quoted and joined as prose: `` `a` ``, `` `a` and
/// `b` ``, `` `a`, `b` and `c` ``.
fn quoted_list(paths: &[&str]) -> String {
    match paths {
        [] => String::new(),
        [one] => format!("`{one}`"),
        [a, b] => format!("`{a}` and `{b}`"),
        [head @ .., last] => {
            let joined = head
                .iter()
                .map(|p| format!("`{p}`"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{joined} and `{last}`")
        }
    }
}

/// The record posted as the merge comment. Its "byte-identical" claim covers
/// only the paths compared by blob; each carve-out is named apart, with how it
/// was proved instead.
#[must_use]
pub fn record_comment(
    tag: &str,
    head: &str,
    record: &[(String, String)],
    gate_paths_included: bool,
) -> String {
    let settings = record.iter().any(|(p, _)| p == SETTINGS);
    let guides: Vec<&str> = crate::init::payload::surfaces::dated_guides()
        .filter(|g| record.iter().any(|(p, _)| p == g))
        .collect();
    let mut apart: Vec<&str> = Vec::new();
    let mut notes = String::new();
    if settings {
        apart.push(SETTINGS);
        notes.push_str(&format!(
            "`{SETTINGS}` has no `defaults/` counterpart: it was proved by recomputing the \
             installer's hook wiring from the base with the tag's `defaults/hooks/` scripts \
             and comparing the head with it as JSON, not by blob compare. "
        ));
    }
    if !guides.is_empty() {
        apart.extend(guides.iter().copied());
        notes.push_str(&format!(
            "{}: no `defaults/` counterpart is a byte copy, because each is exactly the tag's \
             template rendered with the install date the base file records, as the daemon \
             resync re-renders it, not by blob compare. ",
            quoted_list(&guides)
        ));
    }
    let scope = if apart.is_empty() {
        String::new()
    } else {
        format!("except {} ", quoted_list(&apart))
    };
    format!(
        "**Resync waiver (daemon): ELIGIBLE** against `{tag}` at head `{head}` \
         (gate_paths_included={gate_paths_included}, files={}).\n\n\
         Every changed file {scope}is byte-identical to its `defaults/` counterpart at the tag \
         (blob SHA), and checks are green on this head. {notes}The daemon merges this resync PR \
         itself through `merge-pr.sh`; no Judge or Champion decision applies to a byte-copy of \
         a tag.\n\n\
         ```\n{}```\n",
        record.len(),
        Verdict::record_lines(record)
    )
}

/// Run the strict proof (every changed file, not only the kept set) and, if it
/// holds with green checks on the same head, merge.
/// The caller labels `loom:review-requested` on anything but [`Waived::Landed`].
pub fn land(src: &dyn Source, landing: &dyn Landing, number: u32) -> Waived {
    let (tag, head, record, gate) = match prove(src, number, true) {
        Verdict::Eligible {
            tag,
            head,
            record,
            gate_paths_included,
        } => (tag, head, record, gate_paths_included),
        Verdict::NotEligible(why) => return Waived::Lane(format!("waiver proof failed: {why}")),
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
    match landing.merge(number, &head) {
        Ok(()) => {
            // Record only a merge that happened: a refusal retried every pass
            // must not accumulate "the daemon merges this" comments.
            let _ = landing.comment(number, &record_comment(&tag, &head, &record, gate));
            let files = record.len();
            // The status line (and the caller's log line) carry the telemetry.
            let landed = format!(
                "merged on the waiver proof against {tag} (tag={tag} files={files} \
                 gate_paths_included={gate})"
            );
            log::info!(
                "resync_waiver: PR #{number} landed: tag={tag} head={head} files={files} \
                 gate_paths_included={gate} daemon={}",
                env!("CARGO_PKG_VERSION")
            );
            Waived::Landed(landed)
        }
        Err(e) => {
            if !had_pr {
                // Put the PR back on the ordinary lane's label.
                let _ = landing.relabel(number, &[], &["loom:pr"]);
            }
            Waived::Lane(format!("merge-pr.sh refused: {e}"))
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

    /// `create_loom_agents_md_if_missing` in `resync-installed.sh` renders a
    /// guide with `sed`; the carve-out's render (`guide_render`, through
    /// `surfaces::rerender_guide`) must apply the same substitutions in the
    /// same order, or the proof would refuse the script's own output. The
    /// expressions are read from the script, not restated here (#16368).
    #[test]
    fn guide_render_mirrors_resync_installed_sed() {
        use crate::init::payload::surfaces::rerender_guide;
        let script = include_str!("../../../../defaults/scripts/resync-installed.sh");
        let body = script
            .split("create_loom_agents_md_if_missing() {")
            .nth(1)
            .expect("create_loom_agents_md_if_missing in resync-installed.sh")
            .split("\n}\n")
            .next()
            .expect("function body");
        let date = "2026-02-03";
        // The quoted expression of each `-e`, in order.
        let exprs: Vec<String> = body
            .lines()
            .filter_map(|l| {
                let rest = l.split_once("-e ")?.1.trim_start();
                let quote = rest.chars().next()?;
                if quote != '"' && quote != '\'' {
                    return None;
                }
                let end = rest[1..].find(quote)? + 1;
                Some(rest[1..end].to_string())
            })
            .filter(|e| e.starts_with("s|"))
            .map(|e| e.replace("${install_date}", date))
            .collect();
        assert_eq!(exprs.len(), 3, "{exprs:?}");
        // Each is `s|from|to|g` with a literal dot at most; apply it as one.
        let sed = |text: &str, e: &str| -> String {
            let parts: Vec<&str> = e.splitn(4, '|').collect();
            assert_eq!((parts[0], parts[3]), ("s", "g"), "{e}");
            text.replace(&parts[1].replace("\\.", "."), parts[2])
        };
        let probe = "# Guide\n\n**Installation Date**: {{INSTALL_DATE}}\n\n\
                     See [docs](.loom/docs/x.md), [cfg](.github/CONFIGURATION.md) and \
                     [.loom/CLAUDE.md](.loom/CLAUDE.md).\n\nLast updated: {{INSTALL_DATE}}\n";
        // The date is the one the installed guide records, as both read it.
        let existing = "# Guide\n\n**Installation Date**: 2026-02-03\n\nold\n";
        let by_script = exprs.iter().fold(probe.to_string(), |t, e| sed(&t, e));
        assert_eq!(rerender_guide(probe, existing).expect("rendered"), by_script);
        // The shipped templates, both link shapes among them, render the same.
        for template in [
            include_str!("../../../../defaults/.loom/AGENTS.md"),
            include_str!("../../../../defaults/.loom/CLAUDE.md"),
        ] {
            let by_script = exprs.iter().fold(template.to_string(), |t, e| sed(&t, e));
            assert_eq!(rerender_guide(template, existing).expect("rendered"), by_script);
        }
        // The guides the carve-out names are exactly the resync's dated ones.
        assert_eq!(
            crate::init::payload::surfaces::dated_guides().collect::<Vec<_>>(),
            vec![".loom/CLAUDE.md", ".loom/AGENTS.md"]
        );
        for installed in crate::init::payload::surfaces::dated_guides() {
            // Their template is the same path under defaults/, as staged.
            assert_eq!(guide_template(installed), format!("defaults/{installed}"));
            // And no blob compare maps them: the carve-out is the only way.
            assert_eq!(strict_upstream_path(installed), None, "{installed}");
        }
    }
}

#[cfg(test)]
#[path = "../tests/workspace_resync_waiver.rs"]
mod tests;
