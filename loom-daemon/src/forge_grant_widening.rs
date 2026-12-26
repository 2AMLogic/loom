//! `loom-daemon forge grant-widening <pr>` (#16712) — does PR `<pr>` widen a credential's, App's
//! or token's grant?
//!
//! # Why
//!
//! Operator ruling 2026-12-03 (#16708): kept-set and critical-file merges no longer wait for the
//! operator. Automatic safeguards admit them (two Judge approvals from different runtimes, all
//! required CI green on the head, a post-merge revert watch), and **one** class stays human: a
//! change that widens a grant. The class is defined mechanically, by comparing the effective
//! grants at the PR's merge base with those at its head, never by judgement. This verb is that
//! comparison; Champion's `champion-protected-merge.md` reads its exit code.
//!
//! # What is compared, per changed file
//!
//! - **GitHub Actions workflows** (`.github/workflows/*.yml|yaml`), structurally. Each job's
//!   effective `GITHUB_TOKEN` grant is its own `permissions`, else the workflow's, else the
//!   repository default. That default is not readable here (the settings API needs admin), so the
//!   file is compared under both readings, permissive (`write` everywhere) and restrictive
//!   (`contents`, `packages`, `metadata` read): a widening under both is a widening, none under
//!   both is none, and a difference means the answer depends on the default and is **unreadable**
//!   (exit 3). `write-all` / `read-all` are a level on every scope. A `create-github-app-token`
//!   step is a token of its own: its `permission-*` inputs are its grant, one with none inherits
//!   the whole installation (unreadable when a token that stated its own now inherits), and its
//!   repository target is the current repository, the `repositories` list (case, separators and
//!   order ignored), or, with only an `owner`, every repository of that owner. The file's grant is
//!   the per-scope maximum over its jobs, so renaming or splitting a job changes nothing. Beside
//!   the token: every evaluated `secrets` reference (`${{ secrets.NAME }}`, a bracket lookup, the
//!   bare context, `secrets: inherit`; the built-in `secrets.GITHUB_TOKEN` excepted), each job
//!   `environment`, and the `pull_request_target` / `workflow_run` triggers (which hand a
//!   privileged token to code the PR author controls) are resources; a new one widens.
//! - **JSON / YAML configuration** that names a grant (`permissions`, `default_permissions`,
//!   `repository_selection`, `repositories`, `repository_ids`, `repository_names`, `scopes`,
//!   `oauth_scopes`, `token_scopes`): a `permissions` / `default_permissions` map of
//!   `none`/`read`/`write`/`admin` levels (a GitHub App manifest, a token request body) is a set
//!   of scopes keyed by where it sits in the document; `repository_selection: all` is wider than
//!   `selected`; repository and scope lists are resources. A map whose values are not levels
//!   (Claude Code's `permissions.allow` lists, file modes) is not a grant and is not read.
//! - **AWS IAM policy documents** (#17763), wherever a JSON / YAML file holds one: the file
//!   itself, a CloudFormation or SAM template, a document nested under any key, a statement or
//!   a list of statements with no document around it, or a document written as a JSON string.
//!   A policy is **recognized** whatever the case of its element names and **read** only as AWS
//!   spells them (`Effect` of exactly `Allow` or `Deny`): a name this verb does not read makes
//!   the file unreadable, never empty. A statement is the requests it matches: its principals,
//!   actions and resources (each a list of patterns, or all but one) and its `Condition`. Action
//!   names and condition key names ignore case; everything else is compared as written. The
//!   head widens when an `Allow`
//!   statement matches a request no base `Allow` matched (a new statement, an added action,
//!   resource or principal, a `NotAction` / `NotResource` entry removed, a `Condition` removed
//!   or admitting more), or a base `Deny` matches a request no head `Deny` matches (a removed
//!   `Deny`, an entry added to its `NotAction` / `NotResource`, a tightened `Condition`).
//!   Reordered statements and lists are the same document, as are a `Deny` added, an `Allow`
//!   removed, an action or resource removed, and a `Condition` tightened. **Not evaluated**: the
//!   value an intrinsic function (`!Ref`, `!Sub`, `Fn::GetAtt`), a variable or a template
//!   computes, which is compared only as written; since that value is read from the rest of the
//!   file, any other change to the file is **unreadable** (exit 3). So are a condition operator
//!   this verb does not know or one that orders by a value that changed, a statement that
//!   starts or stops naming a `Principal` or a `Resource` or that switches between naming and
//!   excluding its actions or resources, and a document that does not parse. Statements are
//!   compared one at a time, so an `Allow` only the union of two base statements covers is
//!   reported as widened. Policy text held in a string that is no document (`run:` blocks,
//!   templates) is not evaluated either: adding, editing or removing it is unreadable.
//!   **IAM elsewhere** (HCL, CDK, a template, code) is read line by line from the changed
//!   lines: an added `Effect` of `Allow` where none was removed widens, as does a removed
//!   `Effect` of `Deny` where none was added; any other changed line of a statement is
//!   unreadable. A statement is known by one of its own lines, or, in an HCL file, by the file.
//!   **Not read**: a managed policy attached by name or ARN, and IAM in a test or fixture path.
//! - **Any other text file** (code, scripts, HCL), by diff pattern: an added line that grants a
//!   level of `write` or `admin` on a GitHub permission scope, `write-all`,
//!   `repository_selection: all`, a `gh auth login|refresh` with `--scopes`, or an OAuth/token
//!   scope list widens unless the same line was removed elsewhere in the PR (a move). A removed
//!   line that *restricts* a token (`permissions`, `repositories`, `repository_ids`) widens
//!   unless the same file still adds a line naming that restriction, or the line moved. Markdown
//!   and plain text grant nothing; test and fixture paths run nowhere with a credential. The
//!   forge omits a file's patch when its diff is too large; the hunks are then read from the
//!   complete diff between the merge base and the head (#17429) and compared exactly like an
//!   inline patch, moves included. Recovery requires a unique section for the expected paths,
//!   complete text hunks, and agreement with the forge's addition and deletion counts. A
//!   hunkless section also requires matching Git objects or an empty blob at the pinned commits.
//!
//! Scope comparison is "effective": a named scope at the head is wider only when its level is
//! above the base's named level **and** above the base's `*` level, so trading `write-all` for
//! `contents: write` is a narrowing, and dropping an explicit `permissions` block for the
//! repository default is a widening. A mixed diff with any increase is a widening.
//!
//! # Exit codes (a caller treats anything but 0 as "keep the hold")
//!
//! - `0`, `GRANT_WIDENING=0`: every changed file was read and no grant widened (narrowing or
//!   equivalent).
//! - `1`, `GRANT_WIDENING=1` and one `GRANT_WIDENING_REASON=<file>: <what>` line per finding: a
//!   grant widened. Human-approved class.
//! - `3`, `GRANT_WIDENING=unknown` and `GRANT_WIDENING_REASON=<why>`: the evidence could not be
//!   read (a forge error, a truncated list, an unparseable workflow, a patch neither the file
//!   list nor the complete diff carries, an incomplete or binary diff, a head or base that
//!   moved). The decision is deferred, never taken as "no widening".
//! - clap's `2` (a daemon predating the verb) and `126`/`127` (no binary) are also "defer".

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::path::Path;
use std::sync::OnceLock;

use anyhow::Result;
use regex::Regex;
use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;

use crate::forge_pr_diff::{self, FileEntry, ListError, RepoError};

/// The `forge_call_stats` operation label of this verb's forge reads.
const OP: &str = "forge.grant_widening";

/// Largest file parsed structurally (the contents API serves at most 1 MiB inline anyway).
const MAX_BYTES: usize = 1024 * 1024;

/// Exit status for "the evidence could not be read": distinct from clap's usage error (2).
pub const EX_UNREADABLE: i32 = 3;

// ---------------------------------------------------------------- grant model

/// A grant level, ordered from narrowest to widest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// No access.
    None,
    /// Read access.
    Read,
    /// Write access.
    Write,
    /// Administrative access.
    Admin,
}

impl Level {
    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "none" => Some(Self::None),
            "read" => Some(Self::Read),
            "write" => Some(Self::Write),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Read => "read",
            Self::Write => "write",
            Self::Admin => "admin",
        }
    }
}

/// The effective grants one file declares. A scope key is `<context>:<name>`; the name `*` is
/// the level every scope of that context gets (`write-all`, the repository default).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Grants {
    scopes: BTreeMap<String, Level>,
    resources: BTreeSet<String>,
    /// Each workflow job's own token grants, by job id (a job holds its own `GITHUB_TOKEN`).
    jobs: BTreeMap<String, Grants>,
    /// Restriction keys a structural config declares (`repositories`, a `permissions` map):
    /// path -> the path of the map holding it. Absence of the key means "no restriction".
    restrictions: BTreeMap<String, String>,
    /// Every map path of a structural config, so a removed restriction is only read as one when
    /// the map that held it still exists.
    containers: BTreeSet<String>,
    /// A separate credential for each mint step. Stable step IDs survive reordering.
    mints: BTreeMap<(String, String), Mint>,
    /// App or token repository selection by enclosing configuration object.
    config_repos: BTreeMap<String, ConfigRepos>,
    /// AWS IAM policy documents by location in a structural file (#17763).
    iam: BTreeMap<String, IamPolicy>,
    /// IAM policy text held in a string no document was read from, and how often: unchanged
    /// text grants nothing, a change to it is unreadable.
    iam_text: BTreeMap<String, usize>,
    /// A document's value is read from the rest of the file (an intrinsic function, a variable,
    /// or a YAML tag the reader does not keep), which is then compared as `skeleton`.
    iam_dependent: bool,
    /// The file with its policy documents blanked, once it holds one.
    skeleton: Option<String>,
    /// Set when a grant-keyword-free config did not parse. Harmless when the other side declares
    /// nothing, but it cannot show that a restriction the other side declared survived.
    unparsed: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RepoTargets {
    All,
    Selected(BTreeSet<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ConfigRepos {
    owner: Option<String>,
    targets: RepoTargets,
    /// An explicit all-repository selection declares a grant even without a permission map.
    explicit_all: bool,
    /// `selected` without a list refers to an installation setting outside this file.
    installation_selected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Mint {
    owner: String,
    app: Option<String>,
    repos: RepoTargets,
    /// No inputs means the installation's (unreadable) full permissions.
    permissions: Option<BTreeMap<String, Level>>,
}

impl Grants {
    /// Whether the text declared any grant, restriction or resource.
    fn is_grant_bearing(&self) -> bool {
        !self.scopes.is_empty()
            || !self.resources.is_empty()
            || !self.restrictions.is_empty()
            || !self.config_repos.is_empty()
            || !self.iam.is_empty()
            || !self.iam_text.is_empty()
    }

    fn raise(&mut self, scope: String, level: Level) {
        let entry = self.scopes.entry(scope).or_insert(Level::None);
        if level > *entry {
            *entry = level;
        }
    }

    /// The level `scope` effectively has: its own, or its context's `*`, whichever is wider.
    fn effective(&self, scope: &str) -> Level {
        let own = self.scopes.get(scope).copied().unwrap_or(Level::None);
        let wild = scope
            .rsplit_once(':')
            .and_then(|(ctx, _)| self.scopes.get(&format!("{ctx}:*")).copied())
            .unwrap_or(Level::None);
        own.max(wild)
    }
}

/// Every way `head` grants more than `base`, one human-readable line each.
#[must_use]
pub fn widenings(base: &Grants, head: &Grants) -> Vec<String> {
    let mut out = Vec::new();
    for (scope, &level) in &head.scopes {
        let before = base.effective(scope);
        if level > before {
            out.push(format!("{scope}: {} -> {}", before.name(), level.name()));
        }
    }
    // A job present on both sides is compared against its own base grants: the per-file maximum
    // above would hide `lint` gaining write while `deploy` already had it.
    for (id, head_job) in &head.jobs {
        let Some(base_job) = base.jobs.get(id) else {
            continue; // renamed or split: covered by the per-file maximum
        };
        for (scope, &level) in &head_job.scopes {
            let before = base_job.effective(scope);
            let already = head
                .scopes
                .get(scope)
                .is_some_and(|&l| l > base.effective(scope));
            if level > before && !already {
                let line = format!("job {id}: {scope}: {} -> {}", before.name(), level.name());
                out.push(line);
            }
        }
    }
    for resource in head.resources.difference(&base.resources) {
        if scope_list_resource_implied(resource, &base.resources) {
            continue;
        }
        out.push(format!("new {resource}"));
    }
    config_repo_widenings(base, head, &mut out);
    mint_widenings(base, head, &mut out);
    for (path, parent) in &base.restrictions {
        if !head.restrictions.contains_key(path) && head.containers.contains(parent) {
            out.push(format!("removed restriction {path}"));
        }
    }
    out
}

fn config_repo_widenings(base: &Grants, head: &Grants, out: &mut Vec<String>) {
    for (path, repos) in &head.config_repos {
        let previous = base.config_repos.get(path);
        if previous.map(|old| &old.owner) != Some(&repos.owner)
            && (previous.is_some() || repos.owner.is_some())
        {
            out.push(format!(
                "new repository owner at {path}/: {}",
                repos.owner.as_deref().unwrap_or("@current")
            ));
        }
        match (previous.map(|old| &old.targets), &repos.targets) {
            (Some(RepoTargets::All), _) => {}
            (Some(RepoTargets::Selected(_)), RepoTargets::All) => {
                out.push(format!("repository access at {path}/ widens to all repositories"));
            }
            (_, RepoTargets::Selected(_)) if previous.is_some_and(|p| p.installation_selected) => {}
            (_, RepoTargets::Selected(names)) => {
                for name in names {
                    if !matches!(previous.map(|p| &p.targets), Some(RepoTargets::Selected(old)) if old.contains(name))
                    {
                        out.push(format!("new cfg{path}/{name}"));
                    }
                }
            }
            (None, RepoTargets::All) if repos.explicit_all => {
                out.push(format!("new all-repository selection at {path}/"));
            }
            (None, RepoTargets::All) => {}
        }
    }
    for (path, previous) in &base.config_repos {
        if matches!(previous.targets, RepoTargets::Selected(_))
            && head.containers.contains(path)
            && !head.config_repos.contains_key(path)
        {
            out.push(format!("removed repository restriction at {path}/"));
        }
    }
}

fn mint_widenings(base: &Grants, head: &Grants, out: &mut Vec<String>) {
    let mut removed: Vec<_> = base
        .mints
        .iter()
        .filter(|(key, _)| !head.mints.contains_key(*key))
        .map(|(_, token)| token)
        .collect();
    for (key, token) in &head.mints {
        let previous = base.mints.get(key);
        if previous.is_none() {
            if let Some(i) = removed.iter().position(|old| *old == token) {
                removed.swap_remove(i);
                continue;
            }
        }
        if previous.is_some_and(|old| old.owner != token.owner)
            || (previous.is_none() && !token.owner.is_empty())
        {
            out.push(format!(
                "new mint-owner:{}",
                if token.owner.is_empty() {
                    "@current"
                } else {
                    &token.owner
                }
            ));
        }
        let old_repos = previous.map(|old| &old.repos);
        match (old_repos, &token.repos) {
            (Some(RepoTargets::All), _) if previous.is_some_and(|old| old.owner == token.owner) => {
            }
            (_, RepoTargets::All) => {
                out.push(format!("new mint-repository:@all-of:{}", token.owner))
            }
            (_, RepoTargets::Selected(names)) => {
                for name in names {
                    if !matches!(old_repos, Some(RepoTargets::Selected(old)) if old.contains(name))
                    {
                        out.push(format!("new mint-repository:{name}"));
                    }
                }
            }
        }
        if let Some(levels) = &token.permissions {
            if previous.is_some_and(|old| old.permissions.is_none()) {
                continue;
            }
            for (scope, level) in levels {
                let before = previous
                    .and_then(|old| old.permissions.as_ref())
                    .and_then(|p| p.get(scope))
                    .copied()
                    .unwrap_or(Level::None);
                if *level > before {
                    out.push(format!("mint:{scope}: {} -> {}", before.name(), level.name()));
                }
            }
        } else if previous.is_none() {
            out.push("new App token inheriting the installation's permissions".into());
        }
    }
}

/// The result of comparing two files' grants across every unavailable default.
#[derive(Debug, PartialEq, Eq)]
enum Cmp {
    Widens(Vec<String>),
    Same,
    /// The answer depends on something this verb cannot read.
    Unknown(String),
}

/// Compare a file's grants under each reading of the repository's default workflow permissions
/// (`[permissive, restrictive]`). A widening under both is a widening; none under both is none;
/// a difference between them means the answer depends on a setting the verb cannot read.
fn compare(base: &[Grants; 2], head: &[Grants; 2]) -> Cmp {
    if let Some(why) = &head[0].unparsed {
        if base[0].is_grant_bearing() {
            return Cmp::Unknown(format!(
                "the head does not parse ({why}) and the base declared grants"
            ));
        }
    }
    let permissive = widenings(&base[0], &head[0]);
    let restrictive = widenings(&base[1], &head[1]);
    if !permissive.is_empty() && !restrictive.is_empty() {
        return Cmp::Widens(permissive);
    }
    if permissive.is_empty() != restrictive.is_empty() {
        let shown = |v: &[String]| {
            if v.is_empty() {
                "no widening".to_string()
            } else {
                v.join("; ")
            }
        };
        return Cmp::Unknown(format!(
            "the answer depends on the repository's default workflow permissions, which are \
             unavailable (permissive default: {}; restrictive default: {})",
            shown(&permissive),
            shown(&restrictive)
        ));
    }
    for (path, repos) in &head[0].config_repos {
        if let Some(old) = base[0].config_repos.get(path) {
            if matches!(
                (&old.targets, &repos.targets),
                (RepoTargets::Selected(_), RepoTargets::Selected(_))
            ) && old.installation_selected != repos.installation_selected
            {
                return Cmp::Unknown(format!(
                    "the selected repositories of the installation at {path}/ are unavailable"
                ));
            }
        }
    }
    // An App token that stopped stating its permissions inherits the installation's, which may
    // exceed what the base stated.
    if head[0].mints.iter().any(|(key, token)| {
        base[0].mints.get(key).is_some_and(|old| {
            old.app != token.app || (token.permissions.is_none() && old.permissions.is_some())
        })
    }) {
        return Cmp::Unknown(
            "a minted App token changed installation or now inherits its permissions, which are \
             unavailable"
                .into(),
        );
    }
    iam_cmp(&base[0], &head[0])
}

// ---------------------------------------------------------------- YAML

/// Any YAML node. Booleans are kept apart because GitHub's `on:` key parses as `true` in YAML 1.1.
#[derive(Debug)]
enum Y {
    Str(String),
    Bool(bool),
    Other,
    Seq(Vec<Y>),
    Map(Vec<(Y, Y)>),
}

impl<'de> Deserialize<'de> for Y {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct AnyNode;
        impl<'de> Visitor<'de> for AnyNode {
            type Value = Y;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any YAML node")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(Y::Str(v.to_owned()))
            }
            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(Y::Str(v))
            }
            fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
                Ok(Y::Bool(v))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(Y::Str(v.to_string()))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(Y::Str(v.to_string()))
            }
            // Integers outside the 64-bit range arrive through these two, and read as their
            // decimal text like any other integer.
            fn visit_i128<E: de::Error>(self, v: i128) -> Result<Self::Value, E> {
                Ok(Y::Str(v.to_string()))
            }
            fn visit_u128<E: de::Error>(self, v: u128) -> Result<Self::Value, E> {
                Ok(Y::Str(v.to_string()))
            }
            fn visit_f64<E: de::Error>(self, _v: f64) -> Result<Self::Value, E> {
                Ok(Y::Other)
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(Y::Other)
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(Y::Other)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element::<Y>()? {
                    items.push(item);
                }
                Ok(Y::Seq(items))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut pairs: Vec<(Y, Y)> = Vec::new();
                let mut seen = HashSet::new();
                while let Some((key, value)) = map.next_entry::<Y, Y>()? {
                    // A repeated key could hide a second `permissions:` behind the first.
                    if let Y::Str(k) = &key {
                        if !seen.insert(k.clone()) {
                            return Err(de::Error::custom("duplicate mapping key"));
                        }
                    }
                    pairs.push((key, value));
                }
                Ok(Y::Map(pairs))
            }
        }
        deserializer.deserialize_any(AnyNode)
    }
}

impl Y {
    fn get(&self, key: &str) -> Option<&Y> {
        match self {
            Y::Map(pairs) => pairs
                .iter()
                .find(|(k, _)| matches!(k, Y::Str(s) if s == key))
                .map(|(_, v)| v),
            _ => None,
        }
    }
}

fn parse_yaml(text: &str) -> Result<Y, String> {
    if text.len() > MAX_BYTES {
        return Err("file exceeds the size limit".into());
    }
    let options = serde_saphyr::options! {
        with_snippet: false,
        reject_unsupported_tags: true,
        // An uppercase radix prefix (`0X10`) does not make a number: the scalar keeps its text,
        // so a name spelled that way is not read as the integer it happens to spell.
        lowercase_radix_prefixes_only: true,
        budget: serde_saphyr::budget! {
            max_reader_input_bytes: Some(MAX_BYTES),
            max_documents: 1,
        },
    };
    let root: Option<Y> = serde_saphyr::from_str_with_options(text, options)
        .map_err(|_| "unparseable YAML/JSON".to_string())?;
    root.ok_or_else(|| "empty document".to_string())
}

/// [`parse_yaml`] keeping a tagged node (`!Ref`, `!Sub`) as the value under the tag, so a
/// CloudFormation template's IAM is read where it is written. The value an intrinsic function
/// computes is not: a statement holding one is compared only as written (see [`IamStatement`]).
fn parse_tagged_yaml(text: &str) -> Result<Y, String> {
    if text.len() > MAX_BYTES {
        return Err("file exceeds the size limit".into());
    }
    let options = serde_saphyr::options! {
        with_snippet: false,
        reject_unsupported_tags: false,
        lowercase_radix_prefixes_only: true,
        budget: serde_saphyr::budget! {
            max_reader_input_bytes: Some(MAX_BYTES),
            max_documents: 1,
        },
    };
    let root: Option<Y> = serde_saphyr::from_str_with_options(text, options)
        .map_err(|_| "unparseable YAML/JSON".to_string())?;
    root.ok_or_else(|| "empty document".to_string())
}

// ---------------------------------------------------------------- workflows

enum Perm {
    Unspecified,
    All(Level),
    Scopes(Vec<(String, Level)>),
}

fn parse_perm(node: Option<&Y>) -> Result<Perm, String> {
    match node {
        None => Ok(Perm::Unspecified),
        Some(Y::Str(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "write-all" => Ok(Perm::All(Level::Write)),
            "read-all" => Ok(Perm::All(Level::Read)),
            _ => Err(format!("unrecognized permissions value `{s}`")),
        },
        Some(Y::Map(pairs)) => {
            let mut scopes = Vec::new();
            for (k, v) in pairs {
                let (Y::Str(name), Y::Str(value)) = (k, v) else {
                    return Err("unrecognized permissions entry".into());
                };
                let level = Level::parse(value)
                    .ok_or_else(|| format!("unrecognized permission level `{value}`"))?;
                scopes.push((name.trim().to_ascii_lowercase(), level));
            }
            Ok(Perm::Scopes(scopes))
        }
        Some(_) => Err("unrecognized permissions value".into()),
    }
}

/// One reading of the repository's default `GITHUB_TOKEN` permissions, a setting the verb cannot
/// read (the settings API needs admin).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoDefault {
    /// Write on every scope.
    Permissive,
    /// `contents`, `packages` and `metadata` read; every other scope none.
    Restrictive,
}

const RESTRICTIVE_DEFAULT_SCOPES: &[&str] = &["contents", "metadata", "packages"];

fn apply_perm(perm: &Perm, default: RepoDefault, grants: &mut Grants) {
    match perm {
        Perm::Unspecified => match default {
            RepoDefault::Permissive => grants.raise("token:*".into(), Level::Write),
            RepoDefault::Restrictive => {
                for name in RESTRICTIVE_DEFAULT_SCOPES {
                    grants.raise(format!("token:{name}"), Level::Read);
                }
            }
        },
        Perm::All(level) => grants.raise("token:*".into(), *level),
        Perm::Scopes(scopes) => {
            for (name, level) in scopes {
                grants.raise(format!("token:{name}"), *level);
            }
        }
    }
}

const PRIVILEGED_TRIGGERS: &[&str] = &["pull_request_target", "workflow_run"];

fn collect_triggers(on: &Y, grants: &mut Grants) {
    let mut add = |name: &str| {
        if PRIVILEGED_TRIGGERS.contains(&name) {
            grants.resources.insert(format!("trigger:{name}"));
        }
    };
    match on {
        Y::Str(s) => add(s.trim()),
        Y::Seq(items) => {
            for item in items {
                if let Y::Str(s) = item {
                    add(s.trim());
                }
            }
        }
        Y::Map(pairs) => {
            for (k, _) in pairs {
                if let Y::Str(s) = k {
                    add(s.trim());
                }
            }
        }
        _ => {}
    }
}

/// The effective grants of one workflow file.
///
/// # Errors
///
/// A one-line reason when the workflow cannot be read as a workflow (unparseable YAML, no `jobs`
/// map, an unrecognized `permissions` value).
pub fn workflow_grants(text: &str) -> Result<Grants, String> {
    workflow_grants_under(text, RepoDefault::Permissive)
}

/// [`workflow_grants`] under one reading of the repository's default token permissions.
///
/// # Errors
///
/// As [`workflow_grants`].
pub fn workflow_grants_under(text: &str, default: RepoDefault) -> Result<Grants, String> {
    let root = parse_yaml(text)?;
    let Y::Map(pairs) = &root else {
        return Err("workflow is not a mapping".into());
    };
    let mut grants = Grants::default();
    let top = parse_perm(root.get("permissions"))?;
    let Some(Y::Map(jobs)) = root.get("jobs") else {
        return Err("workflow has no jobs mapping".into());
    };
    for (job_key, job) in jobs {
        if !matches!(job, Y::Map(_)) {
            return Err("a job is not a mapping".into());
        }
        let own = parse_perm(job.get("permissions"))?;
        let effective = if matches!(own, Perm::Unspecified) {
            &top
        } else {
            &own
        };
        apply_perm(effective, default, &mut grants);
        let mut job_grants = Grants::default();
        apply_perm(effective, default, &mut job_grants);
        grants
            .jobs
            .insert(scalar(job_key).unwrap_or_else(|| "?".into()), job_grants);
        collect_token_minting(job, &scalar(job_key).ok_or("invalid job ID")?, &mut grants)?;
        match job.get("environment") {
            None => {}
            Some(Y::Str(name)) => {
                grants
                    .resources
                    .insert(format!("environment:{}", name.trim()));
            }
            Some(env) => {
                let name = match env.get("name") {
                    Some(Y::Str(n)) => n.trim().to_string(),
                    _ => "*".to_string(),
                };
                grants.resources.insert(format!("environment:{name}"));
            }
        }
    }
    for (k, v) in pairs {
        if matches!(k, Y::Str(s) if s == "on") || matches!(k, Y::Bool(true)) {
            collect_triggers(v, &mut grants);
        }
    }
    collect_secret_refs(&root, &mut grants.resources);
    // The IAM policy a workflow holds: a document under any key, or policy text in a `run:`
    // block.
    walk_at(&root, "", &mut grants, EMBEDDED)?;
    finish_iam(&root, text, &mut grants);
    Ok(grants)
}

/// A step that mints a GitHub App installation token states that token's grant in its `with:`
/// inputs: `permission-<scope>` levels, and the `repositories` / `owner` it spans. A token that
/// loses `repositories` spans every repository of the installation.
fn collect_token_minting(job: &Y, job_id: &str, grants: &mut Grants) -> Result<(), String> {
    let Some(Y::Seq(steps)) = job.get("steps") else {
        return Ok(());
    };
    let mut unnamed = 0;
    for step in steps {
        let Some(Y::Str(uses)) = step.get("uses") else {
            continue;
        };
        let uses = uses.to_ascii_lowercase();
        if !(uses.contains("app-token") || uses.contains("github-app")) {
            continue;
        }
        let id = step.get("id").and_then(scalar).unwrap_or_else(|| {
            unnamed += 1;
            format!("#{unnamed}")
        });
        let mut permissions = BTreeMap::new();
        let mut names = BTreeSet::new();
        let mut owner = String::new();
        let mut app = None;
        if let Some(with) = step.get("with") {
            let Y::Map(inputs) = with else {
                return Err("invalid App-token inputs".into());
            };
            for (k, v) in inputs {
                let key = scalar(k)
                    .ok_or("invalid App-token input name")?
                    .to_ascii_lowercase()
                    .replace('_', "-");
                let value = scalar(v).ok_or("invalid App-token input value")?;
                if let Some(name) = key.strip_prefix("permission-") {
                    permissions.insert(
                        name.to_string(),
                        Level::parse(&value).ok_or("unknown App-token permission")?,
                    );
                } else if matches!(key.as_str(), "repositories" | "repository") {
                    names.extend(
                        collapse_expressions(&value)
                            .split(|c: char| c.is_whitespace() || c == ',')
                            .filter(|r| !r.is_empty())
                            .map(mint_repository_name),
                    );
                } else if key == "owner" {
                    owner = collapse_expressions(&value).to_ascii_lowercase();
                } else if matches!(key.as_str(), "app-id" | "client-id") {
                    app = Some(value);
                }
            }
        }
        let repos = if names.is_empty() && !owner.is_empty() {
            RepoTargets::All
        } else {
            if names.is_empty() {
                names.insert(CURRENT_REPOSITORY.into());
            }
            RepoTargets::Selected(names)
        };
        // The workflow owner expression denotes the default owner. Its presence above
        // still distinguishes an all-repository request from a current-repository request.
        if owner == "${{github.repository_owner}}" {
            owner.clear();
        }
        let mint = Mint {
            owner,
            app,
            repos,
            permissions: (!permissions.is_empty()).then_some(permissions),
        };
        if grants
            .mints
            .insert((job_id.to_string(), id), mint)
            .is_some()
        {
            return Err("ambiguous App-token step identity".into());
        }
    }
    Ok(())
}

/// `text` with the whitespace inside each `${{ … }}` removed, so a list split on whitespace keeps
/// an expression whole.
fn collapse_expressions(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("${{") {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let end = tail.find("}}").map_or(tail.len(), |e| e + 2);
        out.extend(tail[..end].chars().filter(|c| !c.is_whitespace()));
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// The normalized name of the repository the workflow runs in.
const CURRENT_REPOSITORY: &str = "@current";

/// One `repositories` entry in a canonical form: case-folded, and the expressions that evaluate
/// to the current repository's name are that repository.
fn mint_repository_name(raw: &str) -> String {
    let compact: String = raw
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    if matches!(compact.as_str(), "${{github.event.repository.name}}") {
        CURRENT_REPOSITORY.to_string()
    } else {
        compact
    }
}

// ---------------------------------------------------------------- secrets

fn collect_secret_refs(node: &Y, out: &mut BTreeSet<String>) {
    match node {
        Y::Str(text) => expression_secret_refs(text, out),
        Y::Seq(items) => items.iter().for_each(|i| collect_secret_refs(i, out)),
        Y::Map(pairs) => {
            for (k, v) in pairs {
                if matches!(k, Y::Str(s) if s.eq_ignore_ascii_case("secrets"))
                    && matches!(v, Y::Str(s) if s.trim().eq_ignore_ascii_case("inherit"))
                {
                    out.insert("secret:*inherit".into());
                }
                collect_secret_refs(k, out);
                collect_secret_refs(v, out);
            }
        }
        Y::Bool(_) | Y::Other => {}
    }
}

/// The secret names referenced inside `${{ … }}` expressions of `text` (an unterminated `${{`
/// tail counts, as in `forge workflow-secrets-check`).
fn expression_secret_refs(text: &str, out: &mut BTreeSet<String>) {
    let mut rest = text;
    while let Some(start) = rest.find("${{") {
        let body = &rest[start + 3..];
        if let Some(end) = body.find("}}") {
            body_secret_refs(&body[..end], out);
            rest = &body[end + 2..];
        } else {
            body_secret_refs(body, out);
            return;
        }
    }
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn split_identifier(text: &str) -> (&str, &str) {
    let end = text
        .char_indices()
        .find(|(_, c)| !is_word_char(*c))
        .map_or(text.len(), |(i, _)| i);
    text.split_at(end)
}

fn body_secret_refs(body: &str, out: &mut BTreeSet<String>) {
    let lower = body.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut from = 0;
    while let Some(offset) = lower[from..].find("secrets") {
        let start = from + offset;
        let after = start + "secrets".len();
        from = after;
        if start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_') {
            continue;
        }
        let tail = &body[after..];
        if tail.starts_with(is_word_char) {
            continue;
        }
        let name = if let Some(rest) = tail.strip_prefix('.') {
            let (name, next) = split_identifier(rest);
            if name == "GITHUB_TOKEN" && !next.starts_with(is_word_char) {
                continue;
            }
            name.to_ascii_uppercase()
        } else if let Some(rest) = tail.strip_prefix('[') {
            let rest = rest.trim_start();
            match rest.chars().next() {
                Some(q @ ('"' | '\'')) => match rest[1..].find(q) {
                    Some(end) if rest[1..1 + end] == *"GITHUB_TOKEN" => continue,
                    Some(end) => rest[1..1 + end].to_ascii_uppercase(),
                    None => "*".into(),
                },
                _ => "*".into(),
            }
        } else {
            "*".into()
        };
        let name = if name.is_empty() { "*".into() } else { name };
        out.insert(format!("secret:{name}"));
    }
}

// ---------------------------------------------------------------- config files

const CONFIG_KEYWORDS: &[&str] = &[
    "permissions",
    "repository_selection",
    "repositories",
    "repository_ids",
    "repository_names",
    "scopes",
];

/// The grants a JSON/YAML configuration file names (see the module docs). A file that mentions
/// none of the grant keys is not parsed and grants nothing.
///
/// # Errors
///
/// A one-line reason when a file that mentions a grant key or an IAM element cannot be parsed,
/// or holds an IAM policy this verb does not read.
pub fn config_grants(text: &str) -> Result<Grants, String> {
    let mut grants = Grants::default();
    let (iam, keywords) =
        (iam_key().is_match(text), CONFIG_KEYWORDS.iter().any(|k| text.contains(k)));
    if !iam && !keywords {
        // No grant key, so nothing to grant, but the maps still exist: a removed restriction is
        // only read as one when its enclosing map survives, which parsing (not the keyword gate)
        // decides. An unparseable keyword-free file declares nothing, but the failure is
        // recorded: `compare` needs it when the other side declared a restriction.
        match parse_yaml(text) {
            Ok(root) => walk_config(&root, "", &mut grants)?,
            Err(why) => grants.unparsed = Some(why),
        }
        return Ok(grants);
    }
    let root = match parse_yaml(text) {
        Ok(root) => root,
        Err(why) => {
            // A CloudFormation template states its IAM in YAML that carries intrinsic tags. A
            // file without an IAM key is read as strictly as before.
            let tagged = if iam && short_tag().is_match(text) {
                parse_tagged_yaml(text)
            } else {
                Err(why.clone())
            };
            match tagged {
                Ok(root) => root,
                // Too large to read is the same for an IAM file as for any other.
                Err(_) if iam && !keywords && text.len() > MAX_BYTES => {
                    grants.unparsed = Some(why);
                    return Ok(grants);
                }
                Err(why) => return Err(why),
            }
        }
    };
    walk_config(&root, "", &mut grants)?;
    finish_iam(&root, text, &mut grants);
    Ok(grants)
}

fn scalar(node: &Y) -> Option<String> {
    match node {
        Y::Str(s) => Some(s.trim().to_string()),
        Y::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// A stable id for a list element: its `id`, `name`, `slug` or `app_id`, else its index.
fn element_id(node: &Y, index: usize) -> String {
    for key in ["id", "name", "slug", "app_id"] {
        if let Some(v) = node.get(key).and_then(scalar) {
            return format!("{key}={v}");
        }
    }
    index.to_string()
}

fn walk_config(node: &Y, path: &str, grants: &mut Grants) -> Result<(), String> {
    walk_at(node, path, grants, CONFIG)
}

/// The grants a node names, and those of the nodes below it, each under `walk`: the GitHub
/// grant keys only when `walk.github`, the IAM ones always.
fn walk_at(node: &Y, path: &str, grants: &mut Grants, walk: Walk) -> Result<(), String> {
    let mut inside = walk;
    if !walk.statement {
        let document = match node {
            Y::Map(_) => iam_policy(node, path)?,
            Y::Seq(items) => statement_list(items, path)?,
            _ => None,
        };
        if let Some(document) = document {
            grants.iam_dependent |= walk.intrinsic || depends_on_file(&document);
            grants.iam.insert(path.to_string(), document);
            inside.statement = true;
        }
    }
    match node {
        Y::Map(pairs) => {
            if walk.github {
                grants.containers.insert(path.to_string());
            }
            let mut repo_names = BTreeSet::new();
            let mut has_repo_list = false;
            let mut selection = None;
            let mut has_permissions = false;
            for (k, v) in pairs {
                let key = scalar(k).unwrap_or_else(|| "?".into());
                let here = format!("{path}/{key}");
                if walk.github {
                    match key.to_ascii_lowercase().as_str() {
                        "permissions" | "default_permissions" => {
                            let before = grants.scopes.len();
                            grant_map(v, &here, grants);
                            if grants.scopes.len() > before
                                || matches!(v, Y::Map(entries) if entries.is_empty())
                            {
                                has_permissions = true;
                                grants.restrictions.insert(here.clone(), path.to_string());
                            }
                        }
                        "repository_selection" => {
                            let value = scalar(v)
                                .ok_or("invalid repository_selection")?
                                .to_ascii_lowercase();
                            if !matches!(value.as_str(), "all" | "selected" | "none") {
                                return Err(format!("unknown repository_selection at {here}"));
                            }
                            selection = Some(value);
                        }
                        "repositories" | "repository_ids" | "repository_names" => {
                            has_repo_list = true;
                            let canonical = if key.eq_ignore_ascii_case("repository_ids") {
                                "repository_ids"
                            } else {
                                "repositories"
                            };
                            if !matches!(v, Y::Str(_) | Y::Seq(_))
                                || matches!(v, Y::Seq(items) if items.iter().any(|i| scalar(i).is_none()))
                            {
                                return Err(format!("unreadable repository list at {here}"));
                            }
                            for value in list_values(v) {
                                repo_names
                                    .insert(format!("{canonical}:{}", value.to_ascii_lowercase()));
                            }
                        }
                        "scopes" | "oauth_scopes" | "token_scopes" => {
                            list_resources(v, &here, grants);
                            grants.restrictions.insert(here.clone(), path.to_string());
                        }
                        _ => {}
                    }
                }
                let mut child = inside;
                child.intrinsic |= matches!(k, Y::Str(s) if s.starts_with("Fn::"));
                walk_at(v, &here, grants, child)?;
            }
            if walk.github && (has_permissions || has_repo_list || selection.is_some()) {
                let all =
                    selection.as_deref() == Some("all") || (!has_repo_list && selection.is_none());
                let owner = node
                    .get("owner")
                    .map(|v| {
                        scalar(v)
                            .map(|s| s.to_ascii_lowercase())
                            .ok_or_else(|| format!("unreadable repository owner at {path}/owner"))
                    })
                    .transpose()?;
                grants.config_repos.insert(
                    path.into(),
                    ConfigRepos {
                        owner,
                        explicit_all: selection.as_deref() == Some("all"),
                        installation_selected: !has_repo_list
                            && selection.as_deref() == Some("selected"),
                        targets: if all {
                            RepoTargets::All
                        } else {
                            RepoTargets::Selected(repo_names)
                        },
                    },
                );
            }
        }
        Y::Seq(items) => {
            for (i, item) in items.iter().enumerate() {
                walk_at(item, &format!("{path}[{}]", element_id(item, i)), grants, inside)?;
            }
        }
        Y::Str(text) if !walk.statement => string_iam(text, path, grants)?,
        _ => {}
    }
    Ok(())
}

fn grant_map(node: &Y, path: &str, grants: &mut Grants) {
    match node {
        Y::Str(s) => match s.trim().to_ascii_lowercase().as_str() {
            "write-all" => grants.raise(format!("cfg{path}:*"), Level::Write),
            "read-all" => grants.raise(format!("cfg{path}:*"), Level::Read),
            _ => {}
        },
        Y::Map(pairs) if !pairs.is_empty() => {
            let levels: Option<Vec<(String, Level)>> = pairs
                .iter()
                .map(|(k, v)| match (k, v) {
                    (Y::Str(name), Y::Str(value)) => {
                        Level::parse(value).map(|l| (name.trim().to_ascii_lowercase(), l))
                    }
                    _ => None,
                })
                .collect();
            // Not every value is a level: not a grant map (e.g. `permissions.allow` lists).
            for (name, level) in levels.unwrap_or_default() {
                grants.raise(format!("cfg{path}:{name}"), level);
            }
        }
        _ => {}
    }
}

fn list_values(node: &Y) -> Vec<String> {
    match node {
        Y::Seq(items) => items.iter().filter_map(scalar).collect(),
        Y::Str(s) => s
            .split(|c: char| c.is_whitespace() || c == ',')
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

/// GitHub's normalized OAuth scopes: each scope on the left already includes those on the right.
const IMPLIED_SCOPES: &[(&str, &[&str])] = &[
    ("user", &["read:user", "user:email", "user:follow"]),
    (
        "repo",
        &[
            "repo:status",
            "repo_deployment",
            "public_repo",
            "repo:invite",
            "security_events",
        ],
    ),
    ("admin:org", &["write:org", "read:org"]),
    ("write:org", &["read:org"]),
    ("admin:public_key", &["write:public_key", "read:public_key"]),
    ("write:public_key", &["read:public_key"]),
    ("admin:repo_hook", &["write:repo_hook", "read:repo_hook"]),
    ("write:repo_hook", &["read:repo_hook"]),
    ("admin:gpg_key", &["write:gpg_key", "read:gpg_key"]),
    ("write:gpg_key", &["read:gpg_key"]),
    ("write:discussion", &["read:discussion"]),
    ("write:packages", &["read:packages"]),
    ("project", &["read:project"]),
    ("admin:enterprise", &["manage_billing:enterprise", "read:enterprise"]),
];

fn scope_implies(have: &str, want: &str) -> bool {
    have == want
        || IMPLIED_SCOPES
            .iter()
            .any(|(scope, included)| *scope == have && included.contains(&want))
}

/// A `scopes` / `oauth_scopes` / `token_scopes` list entry (`cfg<path>/<key>:<value>`) that the
/// same list already granted under GitHub's scope normalization (`user` includes `user:email`),
/// so it adds no effective grant. Any other resource, or an unrecognized shape, is not implied.
fn scope_list_resource_implied(resource: &str, base: &BTreeSet<String>) -> bool {
    let Some(slash) = resource.rfind('/') else {
        return false;
    };
    let (prefix, tail) = resource.split_at(slash + 1);
    let Some((key, value)) = tail.split_once(':') else {
        return false;
    };
    match key {
        "scopes" | "oauth_scopes" | "token_scopes" => {}
        _ => return false,
    }
    let want = value.to_ascii_lowercase();
    let head_of_list = format!("{prefix}{key}:");
    base.iter().any(|b| {
        b.strip_prefix(&head_of_list)
            .is_some_and(|have| scope_implies(&have.to_ascii_lowercase(), &want))
    })
}

fn list_resources(node: &Y, path: &str, grants: &mut Grants) {
    for value in list_values(node) {
        grants.resources.insert(format!("cfg{path}:{value}"));
    }
}

// ---------------------------------------------------------------- IAM policies

/// The sign of an AWS IAM statement: `Allow` grants, `Deny` restricts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IamEffect {
    Allow,
    Deny,
}

impl IamEffect {
    fn name(self) -> &'static str {
        match self {
            Self::Allow => "Allow",
            Self::Deny => "Deny",
        }
    }
}

/// A `Condition` block: operator -> condition key -> values.
type IamCondition = BTreeMap<String, BTreeMap<String, BTreeSet<String>>>;

/// One IAM statement's request set (#17763). A policy grants every request its `Allow`
/// statements match and no `Deny` does, so a head statement widens when it matches a request no
/// base `Allow` matched, and a base `Deny` widens when it matches a request no head `Deny`
/// matches.
#[derive(Debug, Clone, PartialEq, Eq)]
struct IamStatement {
    effect: IamEffect,
    /// `None`: an identity policy, which names no principal.
    principal: Option<BTreeSet<String>>,
    not_principal: Option<BTreeSet<String>>,
    /// Exactly one of `action` / `not_action` is set.
    action: Option<BTreeSet<String>>,
    not_action: Option<BTreeSet<String>>,
    /// Neither: a trust policy, whose resource is the role itself.
    resource: Option<BTreeSet<String>>,
    not_resource: Option<BTreeSet<String>>,
    condition: Option<IamCondition>,
    /// A value this verb cannot read as written: an intrinsic function's mapping, a list where
    /// a string was expected. Beside one, only an identical statement is proven to cover.
    opaque: BTreeSet<String>,
    /// A value written with a variable or a template (`arn:aws:s3:::${Bucket}/*`): what it
    /// evaluates to is read from the rest of the file.
    templated: bool,
}

/// The statements of one policy document, in document order (which the comparison ignores).
#[derive(Debug, Clone, PartialEq, Eq)]
struct IamPolicy {
    statements: Vec<IamStatement>,
}

/// The element names of an IAM statement, as AWS spells them.
const IAM_ELEMENTS: &[&str] = &[
    "Sid",
    "Effect",
    "Principal",
    "NotPrincipal",
    "Action",
    "NotAction",
    "Resource",
    "NotResource",
    "Condition",
];

/// The kinds of principal a `Principal` element names.
const PRINCIPAL_KINDS: &[&str] = &["AWS", "Service", "Federated", "CanonicalUser"];

/// A scalar as written: a string, or a boolean (`"Bool": {"aws:SecureTransport": true}`).
fn value(node: &Y) -> Option<String> {
    match node {
        Y::Str(s) => Some(s.clone()),
        Y::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Whether a mapping key is the element `name`, wherever the case of its letters falls.
fn is_key(key: &Y, name: &str) -> bool {
    matches!(key, Y::Str(s) if s.trim().eq_ignore_ascii_case(name))
}

/// Whether the mapping names element `name`, wherever the case of its letters falls.
fn names(node: &Y, name: &str) -> bool {
    matches!(node, Y::Map(pairs) if pairs.iter().any(|(k, _)| is_key(k, name)))
}

/// The value of the element AWS spells `name` in a statement.
fn element<'a>(node: &'a Y, name: &str) -> Option<&'a Y> {
    match node {
        Y::Map(pairs) => pairs
            .iter()
            .find(|(k, _)| matches!(k, Y::Str(s) if s == name))
            .map(|(_, v)| v),
        _ => None,
    }
}

/// Whether a mapping is a statement by shape: an `Effect` beside an element naming what the
/// statement is about. A policy is recognized by this whatever the case of its names, and read
/// only as AWS spells them, so a name this verb does not read makes the file unreadable, never
/// empty.
fn is_statement(node: &Y) -> bool {
    names(node, "Effect")
        && [
            "Action",
            "NotAction",
            "Resource",
            "NotResource",
            "Principal",
            "NotPrincipal",
        ]
        .iter()
        .any(|element| names(node, element))
}

/// A stable text for a node this verb cannot read as a value.
fn render(node: &Y) -> String {
    match node {
        Y::Str(s) => s.clone(),
        Y::Bool(b) => b.to_string(),
        Y::Other => "null".to_string(),
        Y::Seq(items) => format!("[{}]", items.iter().map(render).collect::<Vec<_>>().join(",")),
        Y::Map(pairs) => {
            let mut parts: Vec<String> = pairs
                .iter()
                .map(|(k, v)| format!("{}={}", render(k), render(v)))
                .collect();
            parts.sort();
            format!("{{{}}}", parts.join(","))
        }
    }
}

/// Whether a value is written with a variable or a template rather than as itself.
fn is_templated(text: &str) -> bool {
    ["${", "{{", "<%"].iter().any(|mark| text.contains(mark))
}

/// The strings of a list element (`Action`, `Resource`, a principal list): the element itself
/// when it is a scalar, else each of its items. Anything else in its place is opaque.
fn pattern_set(node: &Y, fold_case: bool, st: &mut IamStatement) -> BTreeSet<String> {
    let items: Vec<&Y> = match node {
        Y::Seq(items) => items.iter().collect(),
        other => vec![other],
    };
    let mut out = BTreeSet::new();
    for item in items {
        match value(item) {
            Some(s) => {
                st.templated |= is_templated(&s);
                out.insert(if fold_case { s.to_ascii_lowercase() } else { s });
            }
            None => {
                st.opaque.insert(render(item));
            }
        }
    }
    out
}

/// `Principal` / `NotPrincipal`: `*`, a list, or a map of principal kinds to their principals,
/// kept apart as `<kind>:<principal>`: `*` covers every kind, a kind's `*` does not cover the
/// other kinds.
fn principal_set(node: &Y, path: &str, st: &mut IamStatement) -> Result<BTreeSet<String>, String> {
    let Y::Map(pairs) = node else {
        return Ok(pattern_set(node, false, st));
    };
    let mut out = BTreeSet::new();
    for (kind, principals) in pairs {
        let Some(kind) = (match kind {
            Y::Str(s) if PRINCIPAL_KINDS.contains(&s.as_str()) => Some(s.as_str()),
            _ => None,
        }) else {
            return Err(format!(
                "IAM statement {path} names a kind of principal this verb does not read"
            ));
        };
        out.extend(
            pattern_set(principals, false, st)
                .into_iter()
                .map(|principal| format!("{kind}:{principal}")),
        );
    }
    Ok(out)
}

/// `Condition`: operator -> condition key -> value(s). Operator names are kept as written; key
/// names ignore case.
fn condition_map(node: &Y, path: &str, st: &mut IamStatement) -> Result<IamCondition, String> {
    let Y::Map(operators) = node else {
        return Err(format!("IAM statement {path} has a `Condition` that is not a mapping"));
    };
    let mut out = IamCondition::new();
    for (operator, keys) in operators {
        let operator = match operator {
            Y::Str(s) => s.as_str(),
            _ => {
                return Err(format!(
                    "IAM statement {path} has a `Condition` operator that is not a name"
                ))
            }
        };
        let Y::Map(pairs) = keys else {
            return Err(format!(
                "IAM statement {path} has a `Condition` operator that is not a mapping of keys"
            ));
        };
        let entry = out.entry(operator.to_string()).or_default();
        for (key, values) in pairs {
            let key = match key {
                Y::Str(s) => s.to_ascii_lowercase(),
                _ => {
                    return Err(format!(
                        "IAM statement {path} has a `Condition` key that is not a name"
                    ))
                }
            };
            entry.insert(key, pattern_set(values, false, st));
        }
    }
    Ok(out)
}

/// One statement, read only as AWS spells its elements. An element this verb does not know, a
/// missing or misspelled `Effect`, or a statement that names neither its actions nor its
/// resources is unreadable: a policy AWS would reject grants nothing, which this verb cannot
/// weigh.
fn iam_statement(node: &Y, path: &str) -> Result<IamStatement, String> {
    let Y::Map(pairs) = node else {
        return Err(format!("IAM statement {path} is not a mapping"));
    };
    if let Some(written) = pairs.iter().find_map(|(k, _)| match k {
        Y::Str(s) if !IAM_ELEMENTS.contains(&s.as_str()) => Some(s.as_str()),
        _ => None,
    }) {
        return Err(format!(
            "IAM statement {path} has an element `{written}` this verb does not read"
        ));
    }
    let effect = match element(node, "Effect") {
        Some(Y::Str(s)) if s == "Allow" => IamEffect::Allow,
        Some(Y::Str(s)) if s == "Deny" => IamEffect::Deny,
        _ => return Err(format!("IAM statement {path} has no `Effect` of `Allow` or `Deny`")),
    };
    let mut st = IamStatement {
        effect,
        principal: None,
        not_principal: None,
        action: None,
        not_action: None,
        resource: None,
        not_resource: None,
        condition: None,
        opaque: BTreeSet::new(),
        templated: false,
    };
    for (k, v) in pairs {
        let Y::Str(k) = k else {
            continue;
        };
        match k.as_str() {
            "Principal" => st.principal = Some(principal_set(v, path, &mut st)?),
            "NotPrincipal" => st.not_principal = Some(principal_set(v, path, &mut st)?),
            // Action names ignore case; resources and principals keep theirs.
            "Action" => st.action = Some(pattern_set(v, true, &mut st)),
            "NotAction" => st.not_action = Some(pattern_set(v, true, &mut st)),
            "Resource" => st.resource = Some(pattern_set(v, false, &mut st)),
            "NotResource" => st.not_resource = Some(pattern_set(v, false, &mut st)),
            "Condition" => st.condition = Some(condition_map(v, path, &mut st)?),
            _ => {}
        }
    }
    if st.action.is_some() == st.not_action.is_some() {
        return Err(format!(
            "IAM statement {path} names neither `Action` nor `NotAction`, or both"
        ));
    }
    for (named, excluded, a, b) in [
        (&st.resource, &st.not_resource, "Resource", "NotResource"),
        (&st.principal, &st.not_principal, "Principal", "NotPrincipal"),
    ] {
        if named.is_some() && excluded.is_some() {
            return Err(format!("IAM statement {path} names both `{a}` and `{b}`"));
        }
    }
    Ok(st)
}

fn read_statements(statements: &[&Y], path: &str) -> Result<IamPolicy, String> {
    let statements = statements
        .iter()
        .enumerate()
        .map(|(i, s)| iam_statement(s, &format!("{path}[{i}]")))
        .collect::<Result<_, _>>()?;
    Ok(IamPolicy { statements })
}

/// The policy document at `node`: a mapping with a `Statement` element (a statement, or a list
/// holding at least one), or a statement on its own. Every element of the list is then read as
/// a statement. A `Statement` that is text, or a list of names, is not IAM and is not read.
fn iam_policy(node: &Y, path: &str) -> Result<Option<IamPolicy>, String> {
    let Y::Map(pairs) = node else {
        return Ok(None);
    };
    let stated = pairs
        .iter()
        .find(|(k, _)| is_key(k, "Statement"))
        .map(|(_, v)| v);
    let statements = match stated {
        Some(single @ Y::Map(_)) if is_statement(single) => vec![single],
        Some(Y::Seq(items)) if items.iter().any(|item| is_statement(item)) => {
            items.iter().collect()
        }
        _ if is_statement(node) => vec![node],
        _ => return Ok(None),
    };
    read_statements(&statements, path).map(Some)
}

/// A list whose every element is a statement (a role's statement list with no document around
/// it): one document, so reordered statements compare equal.
fn statement_list(items: &[Y], path: &str) -> Result<Option<IamPolicy>, String> {
    if items.is_empty() || !items.iter().all(is_statement) {
        return Ok(None);
    }
    let items: Vec<&Y> = items.iter().collect();
    read_statements(&items, path).map(Some)
}

/// Whether a statement's value is read from the rest of the file: an intrinsic function, a
/// variable or a template.
fn depends_on_file(policy: &IamPolicy) -> bool {
    policy
        .statements
        .iter()
        .any(|s| !s.opaque.is_empty() || s.templated)
}

/// Where a node sits in its file.
#[derive(Clone, Copy)]
struct Walk {
    /// Read the GitHub grant keys; a workflow reads its own grants by other rules.
    github: bool,
    /// Inside a policy document already read, so its statements are not read twice.
    statement: bool,
    /// Inside an intrinsic function (`Fn::If`): a document there takes its shape from the rest
    /// of the file.
    intrinsic: bool,
}

const CONFIG: Walk = Walk {
    github: true,
    statement: false,
    intrinsic: false,
};

const EMBEDDED: Walk = Walk {
    github: false,
    statement: false,
    intrinsic: false,
};

/// A string that holds a JSON policy document is read like the document it holds. Any other
/// string that holds IAM policy text (a `run:` block, a template) is recorded as it stands: this
/// verb cannot place the text, so a change to it is unreadable.
fn string_iam(text: &str, path: &str, grants: &mut Grants) -> Result<(), String> {
    if text.trim_start().starts_with('{') && iam_key().is_match(text) {
        // JSON only: the same text read as YAML would turn a template's braces into a mapping.
        let root: Y = serde_json::from_str(text)
            .map_err(|_| format!("the JSON document held as a string at {path} does not parse"))?;
        return walk_at(&root, &format!("{path}/#json"), grants, EMBEDDED);
    }
    if text.lines().any(iam_text) {
        *grants.iam_text.entry(text.to_string()).or_insert(0) += 1;
    }
    Ok(())
}

/// The file with its policy documents blanked: what else it holds is where their intrinsic
/// functions and variables are read from.
fn skeleton(node: &Y, path: &str, documents: &BTreeMap<String, IamPolicy>) -> String {
    if documents.contains_key(&format!("{path}/#json")) || documents.contains_key(path) {
        return "#policy".into();
    }
    match node {
        Y::Seq(items) => format!(
            "[{}]",
            items
                .iter()
                .enumerate()
                .map(|(i, item)| {
                    skeleton(item, &format!("{path}[{}]", element_id(item, i)), documents)
                })
                .collect::<Vec<_>>()
                .join(",")
        ),
        Y::Map(pairs) => {
            let mut parts: Vec<String> = pairs
                .iter()
                .map(|(k, v)| {
                    let key = scalar(k).unwrap_or_else(|| "?".into());
                    format!("{}={}", render(k), skeleton(v, &format!("{path}/{key}"), documents))
                })
                .collect();
            parts.sort();
            format!("{{{}}}", parts.join(","))
        }
        other => render(other),
    }
}

/// Record what a file's IAM documents are read from. YAML tags are not kept by the reader, so
/// in a file that carries an intrinsic tag (`!Ref`, `!Sub`) a document may hold one unseen.
fn finish_iam(root: &Y, text: &str, grants: &mut Grants) {
    if grants.iam.is_empty() {
        return;
    }
    grants.iam_dependent |= short_tag().is_match(text);
    grants.skeleton = Some(skeleton(root, "", &grants.iam));
}

/// How the values of a condition operator combine. A request satisfies a positive operator
/// when it matches any value, a negative one when it matches none, and an ordering one by its
/// place relative to a single value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpKind {
    Positive,
    Negative,
    Ordering,
}

/// How `operator` compares its values: its kind, and whether the values are patterns (`*`, `?`)
/// rather than exact text.
fn operator(operator: &str) -> Option<(OpKind, bool)> {
    let patterns = matches!(
        operator,
        "StringLike" | "StringNotLike" | "ArnLike" | "ArnEquals" | "ArnNotLike" | "ArnNotEquals"
    );
    let kind = match operator.strip_suffix("IfExists").unwrap_or(operator) {
        "StringEquals"
        | "StringEqualsIgnoreCase"
        | "StringLike"
        | "NumericEquals"
        | "DateEquals"
        | "Bool"
        | "BinaryEquals"
        | "IpAddress"
        | "ArnEquals"
        | "ArnLike"
        | "Null" => OpKind::Positive,
        "StringNotEquals"
        | "StringNotEqualsIgnoreCase"
        | "StringNotLike"
        | "NumericNotEquals"
        | "DateNotEquals"
        | "NotIpAddress"
        | "ArnNotEquals"
        | "ArnNotLike" => OpKind::Negative,
        "NumericLessThan"
        | "NumericLessThanEquals"
        | "NumericGreaterThan"
        | "NumericGreaterThanEquals"
        | "DateLessThan"
        | "DateLessThanEquals"
        | "DateGreaterThan"
        | "DateGreaterThanEquals" => OpKind::Ordering,
        _ => return None,
    };
    Some((kind, patterns))
}

/// Whether pattern `hay` covers pattern `needle`: the same text, `*`, or a prefix pattern
/// (`s3:Get*`, `arn:aws:s3:::b-*`) over a pattern that starts with that prefix. Anything else is
/// not proven, which reads as a widening.
fn pattern_covers(hay: &str, needle: &str) -> bool {
    if hay == needle || hay == "*" {
        return true;
    }
    let Some(prefix) = hay.strip_suffix('*') else {
        return false;
    };
    !hay.contains('?')
        && !needle.contains('?')
        && !prefix.contains('*')
        && needle.starts_with(prefix)
}

/// The first pattern of `needles` that no value of `hay` covers. Values that are not patterns
/// cover only the same text.
fn uncovered<'a>(
    needles: &'a BTreeSet<String>,
    hay: &BTreeSet<String>,
    patterns: bool,
) -> Option<&'a str> {
    needles
        .iter()
        .find(|n| {
            !hay.iter().any(|h| {
                if patterns {
                    pattern_covers(h, n)
                } else {
                    h == *n
                }
            })
        })
        .map(String::as_str)
}

/// Why `a` does not cover `b`, said of `b`: the head statement of an `Allow`, or the base
/// statement of a `Deny` (whose place the head statement took).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Gap {
    Principal(String),
    /// One statement names principals and the other does not.
    PrincipalKind,
    /// `b` names a pattern `a` does not (`Action`, `Resource`).
    Named {
        element: &'static str,
        pattern: String,
    },
    /// `b` excludes less (`NotPrincipal`, `NotAction`, `NotResource`).
    Excludes {
        element: &'static str,
        pattern: String,
    },
    /// `b` has no exclusion element `a` has.
    ExclusionRemoved(&'static str),
    /// One statement names what the other excludes.
    Switched {
        named: &'static str,
        excluded: &'static str,
    },
    /// One statement names its resources and the other does not.
    ResourceKind,
    ConditionRemoved,
    /// `b` lacks the constraint `operator key`.
    ConditionLost(String),
    /// A positive operator: `b` admits a value `a` does not.
    ConditionAdmits {
        at: String,
        value: String,
    },
    /// A negative operator: `b` excludes a value `a` does not.
    ConditionExcludes {
        at: String,
        value: String,
    },
    /// An ordering operator whose value differs: which is wider is not known.
    ConditionOrdering(String),
    ConditionOperator(String),
    /// A value this verb cannot read as written differs.
    Opaque,
}

/// Whether every request `b` matches, `a` matches too.
#[derive(Debug, PartialEq, Eq)]
enum Cover {
    Yes,
    No(Gap),
    Unknown(Gap),
}

impl Cover {
    fn is_yes(&self) -> bool {
        matches!(self, Self::Yes)
    }
}

impl Gap {
    /// The difference as a sentence about the head, for an `Allow` (where `b` is the head
    /// statement) or a `Deny` (where `b` is the base one).
    fn explain(&self, effect: IamEffect) -> String {
        let (subject, other) = match effect {
            IamEffect::Allow => ("the head", "the base"),
            IamEffect::Deny => ("the base", "the head"),
        };
        match self {
            Self::Principal(p) => format!("{subject} names principal `{p}` {other} does not"),
            Self::PrincipalKind => format!(
                "one side names a `Principal` and the other does not ({subject} versus {other})"
            ),
            Self::Named { element, pattern } => {
                format!("{subject} names `{element}` `{pattern}` {other} does not")
            }
            Self::Excludes { element, pattern } => {
                format!("{subject} does not exclude `{pattern}` under `{element}`, {other} does")
            }
            Self::ExclusionRemoved(element) => {
                format!("{subject} has no `{element}`, {other} does")
            }
            Self::Switched { named, excluded } => {
                format!("one side names `{named}` where the other excludes `{excluded}`")
            }
            Self::ResourceKind => "one side names a `Resource` and the other does not".to_string(),
            Self::ConditionRemoved => format!("{subject} has no `Condition`, {other} does"),
            Self::ConditionLost(at) => {
                format!("{subject}'s `Condition` lacks `{at}`, which {other} has")
            }
            Self::ConditionAdmits { at, value } => {
                format!("{subject}'s `Condition` `{at}` admits `{value}`, {other}'s does not")
            }
            Self::ConditionExcludes { at, value } => {
                format!("{other}'s `Condition` `{at}` excludes `{value}`, {subject}'s does not")
            }
            Self::ConditionOrdering(at) => format!(
                "the value of `Condition` `{at}` changed, and which value is wider is not read"
            ),
            Self::ConditionOperator(op) => format!("condition operator `{op}` is not evaluated"),
            Self::Opaque => "a value this verb cannot read as written differs".to_string(),
        }
    }
}

fn condition_covers(a: &IamCondition, b: &IamCondition) -> Cover {
    for (op, keys) in a {
        let Some((kind, patterns)) = operator(op) else {
            return Cover::Unknown(Gap::ConditionOperator(op.clone()));
        };
        for (key, values) in keys {
            let at = format!("{op} {key}");
            let Some(theirs) = b.get(op).and_then(|k| k.get(key)) else {
                return Cover::No(Gap::ConditionLost(at));
            };
            match kind {
                OpKind::Positive => {
                    if let Some(v) = uncovered(theirs, values, patterns) {
                        return Cover::No(Gap::ConditionAdmits {
                            at,
                            value: v.to_owned(),
                        });
                    }
                }
                OpKind::Negative => {
                    if let Some(v) = uncovered(values, theirs, patterns) {
                        return Cover::No(Gap::ConditionExcludes {
                            at,
                            value: v.to_owned(),
                        });
                    }
                }
                OpKind::Ordering if theirs != values => {
                    return Cover::Unknown(Gap::ConditionOrdering(at));
                }
                OpKind::Ordering => {}
            }
        }
    }
    Cover::Yes
}

/// An element naming what is excluded (`NotPrincipal`, `NotAction`, `NotResource`): `b` is
/// within `a` when it excludes at least all `a` excludes.
fn exclusions(
    a: Option<&BTreeSet<String>>,
    b: Option<&BTreeSet<String>>,
    element: &'static str,
) -> Option<Cover> {
    match (a, b) {
        (None, _) => None,
        (Some(_), None) => Some(Cover::No(Gap::ExclusionRemoved(element))),
        (Some(wide), Some(narrow)) => uncovered(wide, narrow, true).map(|p| {
            Cover::No(Gap::Excludes {
                element,
                pattern: p.to_owned(),
            })
        }),
    }
}

/// A pair of `Action` / `NotAction` or `Resource` / `NotResource`: what a statement names
/// (`pos`) or all but what it names (`neg`). `b` is within `a` when both name, or both exclude;
/// a statement that starts or stops naming its resources is neither proven nor excluded.
fn targets(
    a_pos: Option<&BTreeSet<String>>,
    a_neg: Option<&BTreeSet<String>>,
    b_pos: Option<&BTreeSet<String>>,
    b_neg: Option<&BTreeSet<String>>,
    pos: &'static str,
    neg: &'static str,
) -> Option<Cover> {
    Some(match (a_pos, a_neg, b_pos, b_neg) {
        (Some(wide), _, Some(narrow), _) => uncovered(narrow, wide, true)
            .map(|p| {
                Cover::No(Gap::Named {
                    element: pos,
                    pattern: p.to_owned(),
                })
            })
            .unwrap_or(Cover::Yes),
        (_, Some(wide), _, Some(narrow)) => uncovered(wide, narrow, true)
            .map(|p| {
                Cover::No(Gap::Excludes {
                    element: neg,
                    pattern: p.to_owned(),
                })
            })
            .unwrap_or(Cover::Yes),
        // What `a` names covers all but `b_neg` only when `a` names everything.
        (Some(wide), _, _, Some(_)) => {
            if wide.contains("*") {
                Cover::Yes
            } else {
                Cover::Unknown(Gap::Switched {
                    named: pos,
                    excluded: neg,
                })
            }
        }
        (_, Some(_), Some(_), _) => Cover::Unknown(Gap::Switched {
            named: pos,
            excluded: neg,
        }),
        (None, None, None, None) => Cover::Yes,
        _ => Cover::Unknown(Gap::ResourceKind),
    })
}

/// Whether `a` covers `b`: every request `b` matches, `a` matches too, so replacing `a` by `b`
/// grants nothing new and forbids nothing less. Both have the same `Effect`.
fn statement_covers(a: &IamStatement, b: &IamStatement) -> Cover {
    if a == b {
        return Cover::Yes;
    }
    if !a.opaque.is_empty() || !b.opaque.is_empty() {
        return Cover::Unknown(Gap::Opaque);
    }
    match (&a.principal, &b.principal) {
        (None, None) => {}
        (Some(wide), Some(narrow)) => {
            if let Some(p) = uncovered(narrow, wide, true) {
                return Cover::No(Gap::Principal(p.to_owned()));
            }
        }
        _ => return Cover::Unknown(Gap::PrincipalKind),
    }
    // Each element is checked on its own: one that covers says nothing about the others.
    for gap in [
        exclusions(a.not_principal.as_ref(), b.not_principal.as_ref(), "NotPrincipal"),
        targets(
            a.action.as_ref(),
            a.not_action.as_ref(),
            b.action.as_ref(),
            b.not_action.as_ref(),
            "Action",
            "NotAction",
        ),
        targets(
            a.resource.as_ref(),
            a.not_resource.as_ref(),
            b.resource.as_ref(),
            b.not_resource.as_ref(),
            "Resource",
            "NotResource",
        ),
    ]
    .into_iter()
    .flatten()
    {
        if !gap.is_yes() {
            return gap;
        }
    }
    match (&a.condition, &b.condition) {
        (None, _) => {}
        (Some(_), None) => return Cover::No(Gap::ConditionRemoved),
        (Some(wide), Some(narrow)) => match condition_covers(wide, narrow) {
            Cover::Yes => {}
            other => return other,
        },
    }
    Cover::Yes
}

fn listed(set: &BTreeSet<String>) -> String {
    let mut it = set.iter();
    match (it.next(), it.next()) {
        (None, _) => "nothing".to_string(),
        (Some(first), None) => format!("`{first}`"),
        (Some(first), Some(_)) => format!("`{first}` and {} more", set.len() - 1),
    }
}

impl IamStatement {
    /// What the statement covers, shortly, for a reason line.
    fn describe(&self) -> String {
        let actions = match (&self.action, &self.not_action) {
            (Some(a), _) => listed(a),
            (None, Some(n)) => format!("all actions but {}", listed(n)),
            (None, None) => "no action".to_string(),
        };
        let resources = match (&self.resource, &self.not_resource) {
            (Some(r), _) => listed(r),
            (None, Some(n)) => format!("all resources but {}", listed(n)),
            (None, None) => "its own resource".to_string(),
        };
        let principal = self
            .principal
            .as_ref()
            .map(|p| format!(" for {}", listed(p)))
            .unwrap_or_default();
        format!("{} {actions} on {resources}{principal}", self.effect.name())
    }
}

/// A finding on one statement: a widening, or a difference this verb cannot place.
enum Finding {
    Widens(String),
    Unknown(String),
}

/// Whether `target` is covered by some statement of `candidates`; else the finding it makes.
/// With no candidate at all, the statement is new (an `Allow`) or has no successor (a `Deny`).
fn judge(
    candidates: &[&IamStatement],
    target: &IamStatement,
    effect: IamEffect,
    alone: String,
) -> Result<(), Finding> {
    if candidates.is_empty() {
        return Err(Finding::Widens(alone));
    }
    let (mut proven, mut unknown) = (None, None);
    for candidate in candidates {
        match statement_covers(candidate, target) {
            Cover::Yes => return Ok(()),
            Cover::No(gap) => {
                proven.get_or_insert(gap);
            }
            Cover::Unknown(gap) => {
                unknown.get_or_insert(gap);
            }
        }
    }
    Err(match (unknown, proven) {
        (Some(gap), _) => Finding::Unknown(gap.explain(effect)),
        (None, Some(gap)) => Finding::Widens(gap.explain(effect)),
        (None, None) => Finding::Widens(alone),
    })
}

/// The statements of one sign, which only ever cover statements of that sign.
fn statements_of(policy: &IamPolicy, effect: IamEffect) -> Vec<&IamStatement> {
    policy
        .statements
        .iter()
        .filter(|s| s.effect == effect)
        .collect()
}

/// Every way the statements of one sign at the head grant more than at the base.
fn compare_statements(
    before: &[&IamStatement],
    after: &[&IamStatement],
    effect: IamEffect,
    path: &str,
    found: &mut Vec<String>,
    unknown: &mut Option<String>,
) {
    // A head `Allow` must be within a base one; a base `Deny` within a head one.
    let (checked, others) = match effect {
        IamEffect::Allow => (after, before),
        IamEffect::Deny => (before, after),
    };
    let (verb, alone) = match effect {
        IamEffect::Allow => ("widened", "a new statement"),
        IamEffect::Deny => ("narrowed", "no head statement covers"),
    };
    let name = effect.name();
    for statement in checked {
        let alone = format!("{alone} ({})", statement.describe());
        match judge(others, statement, effect, alone) {
            Ok(()) => {}
            Err(Finding::Widens(why)) => {
                found.push(format!("IAM {name} statement at {path} {verb}: {why}"));
            }
            Err(Finding::Unknown(why)) => {
                unknown.get_or_insert_with(|| {
                    format!("an IAM {name} statement at {path} cannot be compared: {why}")
                });
            }
        }
    }
}

fn policy_widenings(
    before: &IamPolicy,
    after: &IamPolicy,
    path: &str,
    found: &mut Vec<String>,
    unknown: &mut Option<String>,
) {
    // The file's own document sits at the root path.
    let path = if path.is_empty() { "/" } else { path };
    for effect in [IamEffect::Allow, IamEffect::Deny] {
        compare_statements(
            &statements_of(before, effect),
            &statements_of(after, effect),
            effect,
            path,
            found,
            unknown,
        );
    }
}

/// The IAM policy documents of `base` and `head`, each by its location in the file. A document
/// that left a location and one that arrived at another are paired in path order, so a renamed
/// container reads as the same document; what is left was removed or added.
fn iam_cmp(base: &Grants, head: &Grants) -> Cmp {
    let mut found = Vec::new();
    let mut unknown = None;
    let (mut left, mut arrived) = (Vec::new(), Vec::new());
    for (path, before) in &base.iam {
        match head.iam.get(path) {
            Some(after) => policy_widenings(before, after, path, &mut found, &mut unknown),
            None => left.push(before),
        }
    }
    arrived.extend(
        head.iam
            .iter()
            .filter(|(path, _)| !base.iam.contains_key(*path))
            .map(|(_, after)| after),
    );
    let paired = left.len().min(arrived.len());
    for (before, after) in left[..paired].iter().zip(&arrived[..paired]) {
        policy_widenings(before, after, "a moved document", &mut found, &mut unknown);
    }
    for before in &left[paired..] {
        found.extend(
            statements_of(before, IamEffect::Deny)
                .into_iter()
                .map(|s| format!("IAM Deny statement removed ({})", s.describe())),
        );
    }
    for after in &arrived[paired..] {
        found.extend(
            statements_of(after, IamEffect::Allow)
                .into_iter()
                .map(|s| format!("new IAM Allow statement ({})", s.describe())),
        );
    }
    if found.is_empty() && unknown.is_none() {
        // The value of an intrinsic function or a variable is read from the rest of the file.
        // A side that holds no document is judged by the statements added or removed.
        if let (Some(before), Some(after)) = (&base.skeleton, &head.skeleton) {
            if (base.iam_dependent || head.iam_dependent) && before != after {
                return Cmp::Unknown(
                    "an IAM statement names an intrinsic function or a variable whose value is \
                     read from the rest of the file, which changed"
                        .into(),
                );
            }
        }
        // Both directions: a removed text may have held a `Deny`.
        let more = |a: &'_ Grants, b: &Grants| {
            a.iam_text
                .iter()
                .find(|(text, n)| **n > b.iam_text.get(*text).copied().unwrap_or(0))
                .map(|(text, _)| text.clone())
        };
        if let Some(text) = more(head, base).or_else(|| more(base, head)) {
            return Cmp::Unknown(format!(
                "IAM policy text this verb does not evaluate changed: {}",
                short(&text)
            ));
        }
    }
    if !found.is_empty() {
        Cmp::Widens(found)
    } else if let Some(why) = unknown {
        Cmp::Unknown(why)
    } else {
        Cmp::Same
    }
}

// ---------------------------------------------------------------- diff lines

const SCOPE_NAMES: &str = "actions|administration|attestations|checks|codespaces[a-z_-]*|contents|\
custom[_-]properties|dependabot[_-]secrets|deployments|discussions|environments|id[_-]token|\
issues|members|merge[_-]queues|metadata|models|organization[a-z_-]*|packages|pages|\
pull[_-]requests|repository[_-](?:advisories|hooks|projects)|secret[_-]scanning[_-]alerts|\
secrets|security[_-]events|single[_-]file|statuses|team[_-]discussions|variables|\
vulnerability[_-]alerts|workflows";

/// Added lines that grant.
fn grant_patterns() -> &'static [Regex] {
    static RE: OnceLock<Vec<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        [
            format!(r#"(?i)\b(?:{SCOPE_NAMES})["']?\s*[:=]>?\s*["']?(?:write|admin)\b"#),
            r"(?i)\bwrite-all\b".to_string(),
            r#"(?i)\brepository_selection["']?\s*[:=]\s*["']?all\b"#.to_string(),
            r"(?i)\bgh\s+auth\s+(?:login|refresh)\b.*\s(?:-s|--scopes)\b".to_string(),
            r#"(?i)\b(?:oauth|token)[_-]scopes\b|x-oauth-scopes|["']scopes["']\s*:"#.to_string(),
        ]
        .iter()
        .filter_map(|p| Regex::new(p).ok())
        .collect()
    })
}

/// Removed lines that restrict a token; the capture is the restriction's key.
fn restrict_patterns() -> &'static [Regex] {
    static RE: OnceLock<Vec<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        [
            r#"(?i)\b(permissions)["']?\s*[:=]"#,
            r#"(?i)\b(repositor(?:y_ids|y_names|ies))["']?\s*[:=]"#,
        ]
        .iter()
        .filter_map(|p| Regex::new(p).ok())
        .collect()
    })
}

/// AWS service prefixes whose action names (`<service>:<Action>`) are recognized on a line.
const IAM_SERVICES: &str = "s3|ec2|iam|sts|sqs|sns|kms|lambda|dynamodb|logs|cloudwatch|events|\
states|stepfunctions|ecs|eks|ecr|elasticloadbalancing|rds|glue|athena|redshift|kinesis|\
firehose|cloudfront|route53|apigateway|execute-api|es|opensearchservice|ses|secretsmanager|\
ssm|cloudformation|codebuild|codecommit|codepipeline|codedeploy|batch|emr|emr-serverless|efs|\
elasticfilesystem|elasticache|mq|iot|cognito-idp|cognito-identity|organizations|\
servicequotas|ebs|backup|lakeformation|timestream|qldb|amplify|appsync|cloudtrail|guardduty|\
securityhub|wafv2|shield|sagemaker|bedrock|elasticbeanstalk|workspaces|rolesanywhere|\
verifiedaccess|vpc-lattice|apprunner|s3control|kendra|memorydb|neptune|imagebuilder";

/// The `Effect` element of an IAM statement on a line: the sign of a statement written where
/// this verb cannot read structure (HCL, CDK, a template).
fn iam_effect(line: &str) -> Option<IamEffect> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r#"(?i)\beffect[\\"']*\s*(?:[:=]>?|\.)\s*[\\"']*\s*(?:[a-z_]\w*\.)*(allow|deny)\b"#,
        )
        .expect("valid IAM Effect pattern")
    });
    let effect = re.captures(line)?.get(1)?;
    Some(if effect.as_str().eq_ignore_ascii_case("allow") {
        IamEffect::Allow
    } else {
        IamEffect::Deny
    })
}

/// An IAM element key as text (`"Statement":`, `- Effect:`, `{"Effect":`), wherever the case
/// of its letters falls: a JSON / YAML file or string that may hold a policy document. A key is
/// the start of a line or follows a flow bracket, so a name that merely ends in `effect` is not.
fn iam_key() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?im)^[\s-]*["']?(?:statement|effect)["']?\s*:|[,{\[]\s*[\\"']*(?:statement|effect)[\\"']*\s*:"#,
        )
        .expect("valid IAM key pattern")
    })
}

/// A CloudFormation intrinsic function in its short form (`!Ref Name`, `!Sub "…"`).
fn short_tag() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"![A-Z][A-Za-z0-9]*(?:\s|\[|$)").expect("valid intrinsic tag pattern")
    })
}

/// The lines that open an IAM statement or policy document where this verb cannot read
/// structure: a `Statement` element, a policy document, an exclusion element, or a condition's
/// operator.
fn iam_structure(line: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r#"(?i)\bstatement[\\"']*\s*[:=]>?\s*(?:[\[{|]|$)|\bpolicy_?document\b[\\"']*\s*[:=(]|\bpolicy_?statement\b|\bassume_?role_?policy\b|\bnot_?(?:action|resource|principal)s?[\\"']*\s*[:=]>?\s*(?:["'{\[]|$)|\btest\s*=\s*["'](?:string|numeric|date|bool|binary|ipaddress|arn|null)[a-z]*["']"#,
        )
        .expect("valid IAM element pattern")
    });
    iam_effect(line).is_some() || re.is_match(line)
}

/// The action of a known AWS service (a wildcard, or a name of two words or more, as
/// `s3:GetObject`: `logs: Log` names a type), or a principal's ARN, on a line: policy text that
/// also appears where the statement around it did not change.
fn iam_value(line: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(&format!(
            r#"\b(?:{IAM_SERVICES}):(?:[A-Z][A-Za-z0-9.*-]*\*|(?:[A-Z]+[a-z0-9]*){{2,}}[A-Za-z0-9.*-]*|\*)|\barn:aws(?:-[a-z]+)?:(?:iam|sts)::\d*:(?:role|user|group|policy|assumed-role|root)\b"#
        ))
        .expect("valid IAM value pattern")
    });
    re.is_match(line)
}

/// IAM policy text on a line.
fn iam_text(line: &str) -> bool {
    iam_structure(line) || iam_value(line)
}

/// A line that states a statement's actions, resources, principals or condition without naming
/// IAM (`resources = [`). In an HCL file, whether it is IAM's is read from the file.
fn iam_weak(line: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r#"(?i)^\s*(?:(?:not_)?(?:actions|resources|principals)\b\s*[={\[]|condition\s*[={]|(?:test|variable|values)\s*=)|["'](?:not)?(?:action|resource|principal|condition)["']\s*:"#,
        )
        .expect("valid HCL element pattern")
    });
    re.is_match(line)
}

/// A whole-line comment. `--` and `*` count only as a comment marker followed by a space (SQL,
/// a block-comment body), so a shell flag such as `--data` or a glob is still code.
fn is_comment(line: &str) -> bool {
    ["#", "//", "/*", "<!--", "-- ", "* "]
        .iter()
        .any(|p| line.starts_with(p))
        || line == "--"
        || line == "*"
}

fn short(line: &str) -> String {
    let mut s: String = line.chars().take(120).collect();
    if s.len() < line.len() {
        s.push('…');
    }
    s
}

/// Only an unambiguous line can prove the other side of a move. Keep the bytes
/// even when we cannot interpret the edit as a grant or restriction.
#[derive(Clone, Copy)]
enum EditLine<'a> {
    Text(&'a str),
    Rendered(&'a str),
    NonUtf8(&'a [u8]),
}

impl<'a> EditLine<'a> {
    fn read(raw: &'a [u8], inline: bool) -> Option<Self> {
        let text = String::from_utf8_lossy(raw);
        let trimmed = text.trim();
        if trimmed.is_empty() || is_comment(trimmed) {
            return None;
        }
        Some(match text {
            Cow::Borrowed(text) => {
                let line = text.trim();
                if inline
                    && (line.contains(CARET_ESCAPE) || line.contains(char::REPLACEMENT_CHARACTER))
                {
                    Self::Rendered(line)
                } else {
                    Self::Text(line)
                }
            }
            // Trim like the text branch so a CRLF/LF change compares equal.
            Cow::Owned(_) => Self::NonUtf8(raw.trim_ascii()),
        })
    }

    fn readable(self) -> Option<&'a str> {
        match self {
            Self::Text(line) => Some(line),
            // Rendering ESC as caret notation preserves the grant patterns.
            Self::Rendered(line) if !line.contains(char::REPLACEMENT_CHARACTER) => Some(line),
            _ => None,
        }
    }

    /// The lossy text of a non-UTF-8 line: only matches that avoid every
    /// replacement character are evidence.
    fn lossy(self) -> Option<String> {
        match self {
            Self::NonUtf8(raw) => Some(String::from_utf8_lossy(raw).into_owned()),
            _ => None,
        }
    }

    /// A grant (`removal == false`) or removed restriction the intact ASCII
    /// portion of a non-UTF-8 line proves by itself, e.g. before a Latin-1 comment.
    fn proven_in_lossy(self, removal: bool, added: &[EditLine<'_>]) -> Option<String> {
        let text = self.lossy()?;
        let clean = |m: &str| !m.contains(char::REPLACEMENT_CHARACTER);
        if !removal {
            let t = text.trim();
            let hit = grant_patterns()
                .iter()
                .any(|re| re.find(grant_text(t)).is_some_and(|m| clean(m.as_str())));
            return (hit && !is_pattern_definition(t)).then(|| t.to_owned());
        }
        for re in restrict_patterns() {
            let Some(key) = re.captures(&text).and_then(|c| c.get(1)) else {
                continue;
            };
            if !clean(key.as_str()) {
                continue;
            }
            let key = key.as_str().to_ascii_lowercase();
            if !added.iter().any(|a| {
                String::from_utf8_lossy(a.bytes())
                    .to_ascii_lowercase()
                    .contains(&key)
            }) {
                return Some(text.trim().to_owned());
            }
        }
        None
    }

    fn bytes(self) -> &'a [u8] {
        match self {
            Self::Text(s) | Self::Rendered(s) => s.as_bytes(),
            Self::NonUtf8(raw) => raw,
        }
    }
}

#[derive(Default)]
struct EditLines<'a> {
    added: Vec<EditLine<'a>>,
    removed: Vec<EditLine<'a>>,
}

impl<'a> EditLines<'a> {
    fn read(patch: &'a [u8], inline: bool) -> Self {
        let mut edits = Self::default();
        for line in patch.split(|&byte| byte == b'\n') {
            let Some((&sign @ (b'+' | b'-'), raw)) = line.split_first() else {
                continue;
            };
            if let Some(line) = EditLine::read(raw, inline) {
                if sign == b'+' {
                    edits.added.push(line);
                } else {
                    edits.removed.push(line);
                }
            }
        }
        edits
    }
}

/// The part of a line that can issue a grant. A Rust match arm (`"write-all" => body`) only
/// *interprets* the quoted value on its left, so only its body is searched; the key it matches
/// is not a grant. Any other line is searched whole.
fn grant_text(line: &str) -> &str {
    if line.starts_with('"') {
        if let Some((pattern, body)) = line.split_once("=>") {
            let alternatives = pattern
                .split('|')
                .map(str::trim)
                .map(|p| p.trim_end_matches(','))
                .all(|p| p.len() >= 2 && p.starts_with('"') && p.ends_with('"'));
            if alternatives {
                return body;
            }
        }
    }
    line
}

/// A line that defines a detection regex (a Rust raw-string literal opening `(?i)`) rather than
/// requesting anything: it names grants to find them. A literal that also runs `gh auth` is not
/// excused.
fn is_pattern_definition(line: &str) -> bool {
    let literal = ["r\"(?i)", "r#\"(?i)", "format!(r\"(?i)", "format!(r#\"(?i)"];
    literal.iter().any(|p| line.starts_with(p)) && !line.contains("gh auth ")
}

enum Candidate<'a> {
    Addition(EditLine<'a>),
    Removal(EditLine<'a>),
    /// A changed line of IAM policy text this verb reads only line by line, and whether it was
    /// added.
    Iam(EditLine<'a>, bool),
}

/// An unreadable edit also needs a move check: identical bytes on the other
/// side settle it without interpreting either line.
fn candidate_removal(change: &str) -> bool {
    change == "removed restriction"
}

/// The lines that may grant or restrict. `iam_file`: an HCL file that holds an IAM statement,
/// whose every changed line may then be one of the statement's.
fn line_candidates<'a>(edits: &EditLines<'a>, iam_file: bool) -> Vec<Candidate<'a>> {
    let mut out = Vec::new();
    for &line in &edits.added {
        if line.readable().is_none_or(|s| {
            grant_patterns().iter().any(|re| re.is_match(grant_text(s)))
                && !is_pattern_definition(s)
        }) {
            out.push(Candidate::Addition(line));
        }
    }
    for &line in &edits.removed {
        let Some(s) = line.readable() else {
            out.push(Candidate::Removal(line));
            continue;
        };
        for re in restrict_patterns() {
            let Some(key) = re.captures(s).and_then(|c| c.get(1)) else {
                continue;
            };
            let key = key.as_str().to_ascii_lowercase();
            if !edits.added.iter().any(|a| {
                String::from_utf8_lossy(a.bytes())
                    .to_ascii_lowercase()
                    .contains(&key)
            }) {
                out.push(Candidate::Removal(line));
            }
        }
    }
    // IAM policy text is read line by line. A statement's own lines mark the file: once one
    // changes, every other changed line of it may be the statement's actions, resources or
    // condition. The lines that are IAM text themselves come first, to name the reason.
    let structured = iam_file
        || edits
            .added
            .iter()
            .chain(&edits.removed)
            .any(|line| line.readable().is_some_and(iam_structure));
    let mut later = Vec::new();
    for (lines, added) in [(&edits.added, true), (&edits.removed, false)] {
        for &line in lines {
            match line.readable() {
                Some(text) if iam_text(text) => out.push(Candidate::Iam(line, added)),
                Some(_) if structured => later.push(Candidate::Iam(line, added)),
                None if structured => later.push(Candidate::Iam(line, added)),
                _ => {}
            }
        }
    }
    out.extend(later);
    out
}

// ---------------------------------------------------------------- per-file kinds

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Workflow,
    Config,
    Lines,
    Skip,
}

fn extension(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default()
}

fn is_test_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    path.split('/').any(|seg| {
        matches!(seg, "tests" | "test" | "fixtures" | "__tests__" | "testdata" | "__fixtures__")
    }) || name.ends_with("_tests.rs")
        || name.ends_with("_test.rs")
        || name.ends_with("_test.go")
        || name.starts_with("test-")
        || name.starts_with("test_")
        || [".test.ts", ".test.js", ".spec.ts", ".spec.js", ".test.tsx"]
            .iter()
            .any(|s| name.ends_with(s))
}

const BINARY_EXTS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "ico", "pdf", "woff", "woff2", "ttf", "otf", "zip", "gz", "gds",
    "oas", "webp", "svgz", "bin", "wasm",
];

fn kind(path: &str) -> Kind {
    let ext = extension(path);
    if path.contains(".github/workflows/") && (ext == "yml" || ext == "yaml") {
        return Kind::Workflow;
    }
    if is_test_path(path)
        || matches!(ext.as_str(), "md" | "markdown" | "txt" | "rst" | "adoc")
        || BINARY_EXTS.contains(&ext.as_str())
    {
        return Kind::Skip;
    }
    if matches!(ext.as_str(), "json" | "yml" | "yaml") {
        return Kind::Config;
    }
    Kind::Lines
}

/// A file's grants under `[permissive, restrictive]` readings of the repository default.
fn grants_of(kind: Kind, text: &str) -> Result<[Grants; 2], String> {
    match kind {
        Kind::Workflow => Ok([
            workflow_grants_under(text, RepoDefault::Permissive)?,
            workflow_grants_under(text, RepoDefault::Restrictive)?,
        ]),
        Kind::Config => config_grants(text).map(|g| [g.clone(), g]),
        Kind::Lines | Kind::Skip => Ok([Grants::default(), Grants::default()]),
    }
}

fn structural(kind: Kind) -> bool {
    matches!(kind, Kind::Workflow | Kind::Config)
}

// ---------------------------------------------------------------- decision

/// The verb's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Every file read; no grant widened.
    NoWidening,
    /// At least one grant widened: `<file>: <what>` lines.
    Widening(Vec<String>),
    /// The evidence could not be read; the decision is deferred.
    Unreadable(String),
}

/// The path a file had at the merge base: its own, or the one it was renamed from.
fn base_path(e: &FileEntry) -> &str {
    e.previous_filename.as_deref().unwrap_or(&e.filename)
}

const CARET_ESCAPE: &str = "^[";

fn render_escape(line: &str) -> Cow<'_, str> {
    if line.contains('\x1b') {
        Cow::Owned(line.replace('\x1b', CARET_ESCAPE))
    } else {
        Cow::Borrowed(line)
    }
}

/// Exact keys prove moves. Display keys only identify pairs that need the pinned diff.
#[derive(Default)]
struct MoveLines<'a> {
    exact: HashSet<&'a [u8]>,
    ambiguous: HashSet<Cow<'a, str>>,
    rendered: HashSet<String>,
    /// A non-UTF-8 line on this side might be the other side's moved line.
    non_utf8: bool,
}

impl<'a> MoveLines<'a> {
    fn insert(&mut self, line: EditLine<'a>) {
        match line {
            EditLine::Rendered(text) => {
                self.non_utf8 = true;
                self.ambiguous.insert(render_escape(text));
            }
            EditLine::Text(text) => {
                if self.exact.insert(text.as_bytes()) && text.contains('\x1b') {
                    self.rendered.insert(text.replace('\x1b', CARET_ESCAPE));
                }
            }
            EditLine::NonUtf8(raw) => {
                self.non_utf8 = true;
                self.exact.insert(raw);
            }
        }
    }

    fn contains_exact(&self, line: EditLine<'_>) -> bool {
        !matches!(line, EditLine::Rendered(_)) && self.exact.contains(line.bytes())
    }

    fn possibly_contains(&self, line: EditLine<'_>, rendered: &str) -> bool {
        self.ambiguous.contains(rendered)
            || (matches!(line, EditLine::Rendered(_))
                && (self.exact.contains(rendered.as_bytes()) || self.rendered.contains(rendered)))
    }

    /// Ambiguous and exact lines that render identically might be the same line.
    fn distinct_lower_bound(&self) -> usize {
        self.exact.len()
            + self
                .ambiguous
                .iter()
                .filter(|line| {
                    !self.exact.contains(line.as_bytes()) && !self.rendered.contains(line.as_ref())
                })
                .count()
    }
}

/// How many distinct, otherwise unmatched lines could still be moves in one direction.
#[derive(Default)]
struct MissingCounterparts<'a> {
    max_lines: usize,
    first_error: Option<String>,
    candidates: MoveLines<'a>,
    files: BTreeSet<&'a str>,
}

impl<'a> MissingCounterparts<'a> {
    fn include_patch(&mut self, count: Option<usize>, file: &str, why: &str) {
        if count != Some(0) {
            // Without a file-list count there is no upper bound on this side of the patch.
            self.max_lines = self.max_lines.saturating_add(count.unwrap_or(usize::MAX));
            self.first_error
                .get_or_insert_with(|| format!("{file}: {why}"));
        }
    }

    /// Retain the candidate and the reason to defer if a missing patch could explain it.
    fn possible_move(&mut self, line: EditLine<'a>, file: &'a str) -> Option<&str> {
        let why = self.first_error.as_deref()?;
        self.candidates.insert(line);
        self.files.insert(file);
        Some(why)
    }

    fn proven_excess(&self, change: &str) -> Option<String> {
        let distinct = self.candidates.distinct_lower_bound();
        (distinct > self.max_lines).then(|| {
            // We can prove a widening across these files, but cannot name which line moved.
            let files = self.files.iter().copied().collect::<Vec<_>>().join(", ");
            let excess = distinct - self.max_lines;
            format!("{files}: at least {excess} of {distinct} distinct {change} lines cannot be explained by moves")
        })
    }
}

enum Patch<'a> {
    Inline(&'a str),
    Recovered(Vec<u8>),
    Missing(String),
}

struct ExaminedFile<'a> {
    entry: &'a FileEntry,
    base_kind: Kind,
    head_kind: Kind,
    patch: Patch<'a>,
    /// An HCL file that holds an IAM statement, so each of its changed lines may be one of the
    /// statement's even when none of the statement's own lines changed.
    iam_file: bool,
}

impl ExaminedFile<'_> {
    fn structural(&self) -> bool {
        structural(self.base_kind) || structural(self.head_kind)
    }
}

#[derive(Default)]
struct LineScan {
    found: Vec<String>,
    unreadable: Option<String>,
    ambiguous_moves: HashSet<String>,
}

fn scan_lines(files: &[ExaminedFile<'_>]) -> LineScan {
    let (mut added_all, mut removed_all) = (MoveLines::default(), MoveLines::default());
    let (mut missing_additions, mut missing_removals) =
        (MissingCounterparts::default(), MissingCounterparts::default());
    let mut edits = Vec::with_capacity(files.len());
    for file in files {
        let e = file.entry;
        let lines = match &file.patch {
            Patch::Inline(text) => EditLines::read(text.as_bytes(), true),
            Patch::Recovered(bytes) => EditLines::read(bytes, false),
            Patch::Missing(why) => {
                // File-list status and totals bound what an unavailable patch could match.
                let additions = if e.status == "removed" {
                    Some(0)
                } else {
                    e.additions
                };
                let deletions = if e.status == "added" {
                    Some(0)
                } else {
                    e.deletions
                };
                missing_additions.include_patch(additions, &e.filename, why);
                missing_removals.include_patch(deletions, &e.filename, why);
                edits.push(None);
                continue;
            }
        };
        for &line in &lines.added {
            added_all.insert(line);
        }
        for &line in &lines.removed {
            removed_all.insert(line);
        }
        edits.push(Some(lines));
    }

    let mut scan = LineScan::default();
    for (file, edits) in files.iter().zip(edits) {
        if file.structural() {
            continue;
        }
        let path = &file.entry.filename;
        if let Patch::Missing(why) = &file.patch {
            scan.unreadable
                .get_or_insert_with(|| format!("{path}: {why}"));
        }
        let Some(edits) = edits else {
            continue;
        };
        for candidate in line_candidates(&edits, file.iam_file) {
            if let Candidate::Iam(line, added) = candidate {
                let counterparts = if added { &removed_all } else { &added_all };
                if counterparts.contains_exact(line) {
                    continue; // the line moved
                }
                let Some(text) = line.readable() else {
                    scan.unreadable.get_or_insert_with(|| {
                        format!("{path}: IAM policy text contains non-UTF-8 changed lines")
                    });
                    continue;
                };
                let effect = iam_effect(text);
                // An `Effect` line that left too may be the same statement written again.
                let opposite = if added { &edits.removed } else { &edits.added };
                let rewritten = effect.is_some()
                    && opposite
                        .iter()
                        .any(|other| other.readable().and_then(iam_effect) == effect);
                match (added, effect, rewritten) {
                    (true, Some(IamEffect::Allow), false) => {
                        scan.found
                            .push(format!("{path}: added IAM Allow statement ({})", short(text)));
                    }
                    (false, Some(IamEffect::Deny), false) => {
                        scan.found
                            .push(format!("{path}: removed IAM Deny statement ({})", short(text)));
                    }
                    _ => {
                        scan.unreadable.get_or_insert_with(|| {
                            format!(
                                "{path}: IAM policy text is not evaluated here: {}",
                                short(text)
                            )
                        });
                    }
                }
                continue;
            }
            let (line, change, counterparts, missing) = match candidate {
                Candidate::Addition(line) => {
                    (line, "added grant", &removed_all, &mut missing_removals)
                }
                Candidate::Removal(line) => {
                    (line, "removed restriction", &added_all, &mut missing_additions)
                }
                Candidate::Iam(..) => continue,
            };
            if counterparts.contains_exact(line) {
                continue;
            }
            let Some(text) = line.readable() else {
                if let Some(why) = (!counterparts.non_utf8)
                    .then(|| line.proven_in_lossy(candidate_removal(change), &edits.added))
                    .flatten()
                {
                    scan.found
                        .push(format!("{path}: {change}: {}", short(&why)));
                    continue;
                }
                scan.unreadable.get_or_insert_with(|| match line {
                    EditLine::Rendered(_) => format!("{path}: the inline patch may contain replacement characters for non-UTF-8 bytes"),
                    _ => format!("{path}: contains non-UTF-8 changed lines"),
                });
                continue;
            };
            let rendered = render_escape(text);
            if counterparts.possibly_contains(line, &rendered) {
                scan.ambiguous_moves.insert(rendered.into_owned());
                scan.unreadable.get_or_insert_with(|| {
                    format!("{path}: the original bytes of a GitHub-rendered edit are needed")
                });
            } else if let Some(why) = missing.possible_move(line, path) {
                scan.unreadable.get_or_insert_with(|| why.to_owned());
            } else {
                scan.found
                    .push(format!("{path}: {change}: {}", short(text)));
            }
        }
    }
    scan.found
        .extend(missing_removals.proven_excess("added grant"));
    scan.found
        .extend(missing_additions.proven_excess("removed restriction"));
    scan
}

/// Decide over the whole file list. `read_base` / `read_head` return a file's text at the merge
/// base / the PR head. The line scan and its PR-wide move comparison use `read_patch` for
/// missing inline patches and to resolve ambiguous matches between lines.
pub(crate) fn decide_files<B, H, R>(
    entries: &[FileEntry],
    mut read_base: B,
    mut read_head: H,
    mut read_patch: R,
) -> Verdict
where
    B: FnMut(&str) -> Result<String, String>,
    H: FnMut(&str) -> Result<String, String>,
    R: FnMut(&FileEntry) -> Result<Vec<u8>, String>,
{
    // A line only "moved" when it left one file and entered another that is itself examined:
    // deleting a grant from prose or a test must not excuse adding it to a script.
    let examined: Vec<_> = entries
        .iter()
        .map(|e| (e, kind(base_path(e)), kind(&e.filename)))
        .filter(|(_, base, head)| *base != Kind::Skip || *head != Kind::Skip)
        .collect();
    let has_line_scan = examined
        .iter()
        .any(|(_, base, head)| !structural(*base) && !structural(*head));
    let mut evidence: Vec<_> = examined
        .into_iter()
        .map(|(entry, base_kind, head_kind)| ExaminedFile {
            entry,
            base_kind,
            head_kind,
            iam_file: false,
            patch: match entry.patch.as_deref() {
                Some(patch) => Patch::Inline(patch),
                None if has_line_scan => match read_patch(entry) {
                    Ok(bytes) => Patch::Recovered(bytes),
                    Err(why) => Patch::Missing(why),
                },
                None => Patch::Inline(""),
            },
        })
        .collect();
    // An HCL file states a statement's actions, resources and condition on lines that name them
    // alone, so whether they are IAM's is read from the file. Only a diff that touches such a
    // line reads it.
    let mut iam_read_error = None;
    for file in evidence.iter_mut().filter(|file| !file.structural()) {
        let e = file.entry;
        if ![base_path(e), e.filename.as_str()]
            .iter()
            .any(|p| matches!(extension(p).as_str(), "tf" | "tfvars" | "hcl"))
        {
            continue;
        }
        let edits = match &file.patch {
            Patch::Inline(text) => EditLines::read(text.as_bytes(), true),
            Patch::Recovered(bytes) => EditLines::read(bytes, false),
            Patch::Missing(_) => continue, // already unreadable
        };
        if !edits
            .added
            .iter()
            .chain(&edits.removed)
            .any(|line| line.readable().is_some_and(iam_weak))
        {
            continue;
        }
        let base = (e.status != "added")
            .then(|| read_base(base_path(e)))
            .transpose();
        let head = (e.status != "removed")
            .then(|| read_head(&e.filename))
            .transpose();
        let texts = match (base, head) {
            (Ok(base), Ok(head)) => Ok([base.unwrap_or_default(), head.unwrap_or_default()]),
            (Err(why), _) | (_, Err(why)) => Err(why),
        };
        match texts {
            Ok(texts) => file.iam_file = texts.iter().any(|text| text.lines().any(iam_structure)),
            Err(why) => {
                iam_read_error.get_or_insert_with(|| format!("{}: {why}", e.filename));
            }
        }
    }
    let mut scan = scan_lines(&evidence);
    if scan.unreadable.is_some() && scan.found.is_empty() {
        let mut recovery_error = None;
        let mut recovered = false;
        for file in &mut evidence {
            let Patch::Inline(text) = file.patch else {
                continue;
            };
            if !text.lines().any(|line| {
                line.strip_prefix(['+', '-']).is_some_and(|edit| {
                    let edit = edit.trim();
                    // A replacement character doesn't identify which bytes, or how many, were lost.
                    (edit.contains(char::REPLACEMENT_CHARACTER) && !is_comment(edit))
                        || scan.ambiguous_moves.contains(render_escape(edit).as_ref())
                })
            }) {
                continue;
            }
            match read_patch(file.entry) {
                Ok(bytes) => {
                    file.patch = Patch::Recovered(bytes);
                    recovered = true;
                }
                Err(why) => {
                    recovery_error.get_or_insert_with(|| format!("{}: {why}", file.entry.filename));
                }
            }
        }
        if recovered {
            scan = scan_lines(&evidence);
        }
        if let (Some(reason), Some(why)) = (&mut scan.unreadable, recovery_error) {
            reason.push_str(&format!("; {why}"));
        }
    }
    // A file whose IAM text could not be read for the line scan.
    if scan.found.is_empty() {
        if let Some(why) = iam_read_error {
            if let Some(reason) = &mut scan.unreadable {
                reason.push_str(&format!("; {why}"));
            } else {
                scan.unreadable = Some(why);
            }
        }
    }
    let LineScan {
        mut found,
        mut unreadable,
        ..
    } = scan;

    for file in evidence.iter().filter(|file| file.structural()) {
        let ExaminedFile {
            entry: e,
            base_kind,
            head_kind,
            ..
        } = *file;
        let base_path = base_path(e);
        let side = |present: bool,
                    k: Kind,
                    path: &str,
                    read: &mut dyn FnMut(&str) -> Result<String, String>| {
            if !present || !structural(k) {
                return Ok([Grants::default(), Grants::default()]);
            }
            read(path).and_then(|text| grants_of(k, &text))
        };
        let base = side(e.status != "added", base_kind, base_path, &mut read_base);
        let head = side(e.status != "removed", head_kind, &e.filename, &mut read_head);
        match (base, head) {
            (Ok(b), Ok(h)) => match compare(&b, &h) {
                Cmp::Widens(ws) => {
                    found.extend(ws.into_iter().map(|w| format!("{}: {w}", e.filename)));
                }
                Cmp::Unknown(why) => {
                    unreadable.get_or_insert(format!("{}: {why}", e.filename));
                }
                Cmp::Same => {}
            },
            (Err(why), _) => {
                unreadable.get_or_insert(format!("{base_path} at the merge base: {why}"));
            }
            (_, Err(why)) => {
                unreadable.get_or_insert(format!("{} at the head: {why}", e.filename));
            }
        }
    }
    if !found.is_empty() {
        Verdict::Widening(found)
    } else if let Some(why) = unreadable {
        Verdict::Unreadable(why)
    } else {
        Verdict::NoWidening
    }
}

// ---------------------------------------------------------------- the complete diff

/// One file's section of a unified diff.
#[derive(Debug, Default, PartialEq, Eq)]
struct FileDiff {
    /// Base and head paths, initialized from `diff --git` and refined by the file headers.
    old_path: Option<String>,
    new_path: Option<String>,
    /// The `@@` hunks. Decode only the requested file, since its neighbors may use other encodings.
    hunks: Vec<u8>,
    /// `Binary files … differ`: there is no text to read.
    binary: bool,
}

impl FileDiff {
    /// Take one line of the section that follows its `diff --git` header.
    fn absorb(&mut self, raw: &[u8]) {
        if !self.hunks.is_empty() || raw.starts_with(b"@@") {
            self.hunks.extend_from_slice(raw);
            return;
        }
        let Ok(metadata) = std::str::from_utf8(raw) else {
            return;
        };
        let line = metadata.trim_end_matches(['\n', '\r']);
        if line.starts_with("new file mode ") {
            self.old_path = None;
        } else if line.starts_with("deleted file mode ") {
            self.new_path = None;
        } else if let Some(p) = line.strip_prefix("--- ") {
            self.old_path = diff_path(p, b'a');
        } else if let Some(p) = line.strip_prefix("+++ ") {
            self.new_path = diff_path(p, b'b');
        } else if let Some(p) = line
            .strip_prefix("rename to ")
            .or_else(|| line.strip_prefix("copy to "))
        {
            self.new_path = unquoted(p);
        } else if let Some(p) = line
            .strip_prefix("rename from ")
            .or_else(|| line.strip_prefix("copy from "))
        {
            self.old_path = unquoted(p);
        } else if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
            self.binary = true;
        }
    }

    /// A type change may have a deletion and an addition at the same filename.
    fn matches_entry(&self, entry: &FileEntry) -> bool {
        let path = Some(entry.filename.as_str());
        let sides = match entry.status.as_str() {
            "added" => (None, path),
            "removed" => (path, None),
            "modified" | "changed" | "unchanged" => (path, path),
            "renamed" | "copied" if entry.previous_filename.is_some() => {
                (entry.previous_filename.as_deref(), path)
            }
            _ => return false,
        };
        (self.old_path.as_deref(), self.new_path.as_deref()) == sides
    }

    fn checked_edits(&self, entry: &FileEntry) -> Result<Vec<u8>, String> {
        if self.binary {
            return Err("holds a binary diff for it".into());
        }
        let (Some(additions), Some(deletions)) = (entry.additions, entry.deletions) else {
            return Err("cannot be verified without the file-list additions and deletions".into());
        };
        let (added, deleted) = hunk_counts(&self.hunks)?;
        if (added, deleted) != (additions, deletions) {
            return Err(format!(
                "contains +{added}/-{deleted} lines, expected +{additions}/-{deletions} from the file list"
            ));
        }
        // Keep only the edit bytes. The line scan decodes each changed line separately.
        Ok(self
            .hunks
            .split_inclusive(|&b| b == b'\n')
            .filter(|line| matches!(line.first(), Some(b'+' | b'-')))
            .flatten()
            .copied()
            .collect())
    }
}

/// Count edits only after each hunk supplies exactly its declared old and new lines.
/// The file totals also catch a compare response cut short between complete hunks.
fn hunk_counts(hunks: &[u8]) -> Result<(usize, usize), &'static str> {
    static HEADER: std::sync::LazyLock<regex::bytes::Regex> = std::sync::LazyLock::new(|| {
        regex::bytes::Regex::new(r"^@@ -[0-9]+(?:,([0-9]+))? \+[0-9]+(?:,([0-9]+))? @@(?: |$)")
            .expect("valid unified diff hunk header pattern")
    });
    let (mut old_left, mut new_left) = (0usize, 0usize);
    let (mut added, mut deleted) = (0, 0);
    for raw in hunks.split_inclusive(|&b| b == b'\n') {
        let line = raw
            .strip_suffix(b"\n")
            .ok_or("ends in the middle of a hunk line")?;
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        match line.first() {
            Some(b'@') => {
                if (old_left, new_left) != (0, 0) {
                    return Err("contains an incomplete hunk");
                }
                let header = HEADER
                    .captures(line)
                    .ok_or("contains an invalid hunk header")?;
                let count = |i| {
                    header.get(i).map_or(Ok(1), |n| {
                        std::str::from_utf8(n.as_bytes())
                            .ok()
                            .and_then(|n| n.parse::<usize>().ok())
                            .ok_or("contains an invalid hunk length")
                    })
                };
                (old_left, new_left) = (count(1)?, count(2)?);
            }
            Some(b'+') if new_left > 0 => {
                new_left -= 1;
                added += 1;
            }
            Some(b'-') if old_left > 0 => {
                old_left -= 1;
                deleted += 1;
            }
            Some(b' ') if old_left > 0 && new_left > 0 => {
                old_left -= 1;
                new_left -= 1;
            }
            _ if line == br"\ No newline at end of file" => {}
            _ => return Err("contains an invalid hunk body"),
        }
    }
    if (old_left, new_left) != (0, 0) {
        return Err("ends before the last hunk is complete");
    }
    Ok((added, deleted))
}

/// A path as git writes it: bare, or C-quoted (`"…"`) when it holds other special characters.
fn unquoted(s: &str) -> Option<String> {
    match s.strip_prefix('"') {
        None => Some(s.to_string()),
        Some(q) => unquote(q).and_then(|(path, rest)| rest.is_empty().then_some(path)),
    }
}

/// The content of a C-quoted string and what follows its closing quote.
fn unquote(s: &str) -> Option<(String, &str)> {
    let mut bytes = Vec::new();
    let mut chars = s.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return Some((String::from_utf8(bytes).ok()?, &s[i + 1..])),
            '\\' => {
                let escaped = chars.next()?.1;
                match escaped {
                    '"' => bytes.push(b'"'),
                    '\\' => bytes.push(b'\\'),
                    't' => bytes.push(b'\t'),
                    'n' => bytes.push(b'\n'),
                    'r' => bytes.push(b'\r'),
                    'a' => bytes.push(7),
                    'b' => bytes.push(8),
                    'f' => bytes.push(12),
                    'v' => bytes.push(11),
                    '0'..='7' => {
                        let mut v = escaped as u8 - b'0';
                        for _ in 0..2 {
                            match chars.clone().next() {
                                Some((_, d @ '0'..='7')) => {
                                    v = v.checked_mul(8)?.checked_add(d as u8 - b'0')?;
                                    chars.next();
                                }
                                _ => break,
                            }
                        }
                        bytes.push(v);
                    }
                    _ => return None,
                }
            }
            c => bytes.extend_from_slice(c.encode_utf8(&mut [0u8; 4]).as_bytes()),
        }
    }
    None
}

/// The path of a `--- a/<path>` / `+++ b/<path>` header, `None` for `/dev/null`. Git ends a
/// path that holds a space with a tab.
fn diff_path(field: &str, side: u8) -> Option<String> {
    let path = unquoted(field.strip_suffix('\t').unwrap_or(field))?;
    if path == "/dev/null" {
        return None;
    }
    path.strip_prefix(side as char)
        .and_then(|p| p.strip_prefix('/'))
        .map(str::to_string)
}

/// The two paths of a `diff --git a/<old> b/<new>` header, prefixes dropped. An unquoted path
/// may hold spaces: the split that leaves the same path on both sides is the right one, else
/// the first.
fn header_paths(rest: &str) -> (Option<String>, Option<String>) {
    let side = |s: &str, c: u8| {
        unquoted(s).and_then(|p| {
            p.strip_prefix(c as char)
                .and_then(|p| p.strip_prefix('/'))
                .map(str::to_string)
        })
    };
    if let Some(q) = rest.strip_prefix('"') {
        let Some((old, tail)) = unquote(q) else {
            return (None, None);
        };
        let old = old.strip_prefix("a/").map(str::to_string);
        let new = tail
            .strip_prefix(' ')
            .and_then(unquoted)
            .and_then(|p| p.strip_prefix("b/").map(str::to_string));
        return (old, new);
    }
    let mut first = None;
    for (i, _) in rest.match_indices(" b/") {
        let pair = (side(&rest[..i], b'a'), side(&rest[i + 1..], b'b'));
        if let (Some(o), Some(n)) = &pair {
            if o == n {
                return pair;
            }
        }
        if first.is_none() && pair.0.is_some() {
            first = Some(pair);
        }
    }
    first.unwrap_or((None, None))
}

/// Keep all sections for each file-list path (head for a rename, base for a deletion).
type DiffSections = BTreeMap<String, Vec<FileDiff>>;

fn split_diff(diff: &[u8]) -> DiffSections {
    fn keep(out: &mut DiffSections, f: FileDiff) {
        if let Some(path) = f.new_path.as_ref().or(f.old_path.as_ref()) {
            out.entry(path.clone()).or_default().push(f);
        }
    }
    let mut out = DiffSections::new();
    let mut current: Option<FileDiff> = None;
    for line in diff.split_inclusive(|b| *b == b'\n') {
        if let Some(rest) = line.strip_prefix(b"diff --git ") {
            if let Some(f) = current.take() {
                keep(&mut out, f);
            }
            let Ok(rest) = std::str::from_utf8(rest) else {
                continue;
            };
            let (old_path, new_path) = header_paths(rest.trim_end_matches(['\n', '\r']));
            current = Some(FileDiff {
                old_path,
                new_path,
                ..Default::default()
            });
        } else if let Some(f) = current.as_mut() {
            f.absorb(line);
        }
    }
    if let Some(f) = current {
        keep(&mut out, f);
    }
    out
}

/// The complete diff between the PR's merge base and its head, read once when an inline
/// patch is missing or may contain rendered escapes (#17429).
struct CompleteDiff<'a> {
    op: &'static str,
    gh: &'a Path,
    repo: &'a str,
    base: DiffSide<'a>,
    head: DiffSide<'a>,
    sections: Option<Result<DiffSections, String>>,
}

/// Leaf objects for one pinned commit, read only when a section has no hunks. Git trees give
/// the object at the exact path, including symlinks and gitlinks, without reading its contents.
struct DiffSide<'a> {
    commit: &'a str,
    leaves: Option<Result<LeafListing, String>>,
    directories: BTreeMap<String, Result<GitTree, String>>,
}

struct LeafListing {
    leaves: BTreeMap<String, GitObject>,
    truncated: bool,
}

#[derive(Deserialize)]
struct GitTree {
    tree: Vec<GitTreeEntry>,
    truncated: bool,
}

#[derive(Deserialize)]
struct GitTreeEntry {
    path: String,
    #[serde(flatten)]
    object: GitObject,
}

#[derive(Clone, PartialEq, Eq, Deserialize)]
struct GitObject {
    #[serde(rename = "type")]
    kind: GitObjectKind,
    sha: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum GitObjectKind {
    Blob,
    Commit,
    Tree,
    #[serde(other)]
    Other,
}

impl GitObject {
    fn is_leaf(&self) -> bool {
        matches!(self.kind, GitObjectKind::Blob | GitObjectKind::Commit)
    }

    fn is_empty_blob(&self) -> bool {
        self.kind == GitObjectKind::Blob && self.sha == "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
    }
}

impl GitTree {
    fn read(
        op: &'static str,
        gh: &Path,
        repo: &str,
        sha: &str,
        recursive: bool,
    ) -> Result<Self, String> {
        let query = if recursive { "?recursive=1" } else { "" };
        let route = format!("repos/{repo}/git/trees/{sha}{query}");
        let body = crate::verdict_equivalence::gh_api_checked(op, gh, None, &route)?;
        let mut tree: Self = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
        tree.tree
            .retain(|entry| entry.object.sha.len() == 40 && is_sha(&entry.object.sha));
        Ok(tree)
    }
}

impl<'a> DiffSide<'a> {
    fn new(commit: &'a str) -> Self {
        Self {
            commit,
            leaves: None,
            directories: BTreeMap::new(),
        }
    }

    fn leaf(
        &mut self,
        op: &'static str,
        gh: &Path,
        repo: &str,
        path: Option<&str>,
    ) -> Result<Option<GitObject>, String> {
        let Some(path) = path else {
            return Ok(None);
        };

        let commit = self.commit;
        let listing = self
            .leaves
            .get_or_insert_with(|| {
                let tree = GitTree::read(op, gh, repo, commit, true)?;
                Ok(LeafListing {
                    truncated: tree.truncated,
                    leaves: tree
                        .tree
                        .into_iter()
                        .filter(|entry| entry.object.is_leaf())
                        .map(|entry| (entry.path, entry.object))
                        .collect(),
                })
            })
            .as_ref()
            .map_err(|why| format!("could not verify {path} at {commit}: {why}"))?;
        if let Some(object) = listing.leaves.get(path) {
            return Ok(Some(object.clone()));
        }
        if listing.truncated {
            return self
                .walk_to_leaf(op, gh, repo, path)
                .map(Some)
                .map_err(|why| format!("could not verify {path} at {commit}: {why}"));
        }
        Err(format!("no readable leaf object for {path} at {commit}"))
    }

    /// A recursive tree can omit this path. Walk from the pinned root through just its
    /// ancestors, using object IDs in the API paths so even symlinks and unusual names work.
    fn walk_to_leaf(
        &mut self,
        op: &'static str,
        gh: &Path,
        repo: &str,
        path: &str,
    ) -> Result<GitObject, String> {
        let mut sha = self.commit.to_owned();
        let mut components = path.split('/').peekable();
        while let Some(component) = components.next() {
            let tree = self
                .directories
                .entry(sha.clone())
                .or_insert_with(|| GitTree::read(op, gh, repo, &sha, false))
                .as_ref()
                .map_err(Clone::clone)?;
            let is_leaf = components.peek().is_none();
            let entry = tree
                .tree
                .iter()
                .find(|entry| {
                    entry.path == component
                        && if is_leaf {
                            entry.object.is_leaf()
                        } else {
                            entry.object.kind == GitObjectKind::Tree
                        }
                })
                .ok_or_else(|| format!("tree {sha} has no readable entry for {component}"))?;
            if is_leaf {
                return Ok(entry.object.clone());
            }
            sha.clone_from(&entry.object.sha);
        }
        Err("missing leaf path".into())
    }
}

impl CompleteDiff<'_> {
    /// The checked edit lines for `entry`, or why they could not be read.
    fn patch(&mut self, entry: &FileEntry) -> Result<Vec<u8>, String> {
        let (op, gh, repo) = (self.op, self.gh, self.repo);
        let (base, head) = (self.base.commit, self.head.commit);
        let named = format!("the complete diff {base}...{head}");
        let sections = self.sections.get_or_insert_with(|| {
            forge_pr_diff::gh_fetch_diff(op, gh, repo, base, head)
                .map(|d| split_diff(&d))
                .map_err(|why| format!("{named} could not be read: {why}"))
        });
        let sections = sections.as_ref().map_err(Clone::clone)?;
        let candidates = sections
            .get(&entry.filename)
            .ok_or_else(|| format!("{named} has no section for it"))?;
        let mut matches = candidates.iter().filter(|f| f.matches_entry(entry));
        let file = matches.next().ok_or_else(|| {
            format!("{named} has no {} section with the expected paths", entry.status)
        })?;
        if matches.next().is_some() {
            return Err(format!(
                "{named} has multiple {} sections with the expected paths",
                entry.status
            ));
        }
        let edits = file
            .checked_edits(entry)
            .map_err(|why| format!("{named} {why}"))?;
        if edits.is_empty() {
            // Line totals of +0/-0 also describe binary changes. Only identical objects
            // or adding/removing an empty blob prove a hunkless section has no edits.
            let old = self.base.leaf(op, gh, repo, file.old_path.as_deref())?;
            let new = self.head.leaf(op, gh, repo, file.new_path.as_deref())?;
            let unchanged = match (old, new) {
                (Some(old), Some(new)) => old == new,
                (Some(object), None) | (None, Some(object)) => object.is_empty_blob(),
                (None, None) => false,
            };
            if !unchanged {
                return Err(format!("{named} has no text hunks for changed file contents"));
            }
        }
        Ok(edits)
    }
}

// ---------------------------------------------------------------- forge

/// Parsed `forge grant-widening` arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Args {
    /// Pull request number.
    pub pr: u32,
    /// `OWNER/REPO`; `None` resolves it from the cwd.
    pub repo: Option<String>,
    /// The head SHA the caller judged; a PR whose head differs is unreadable (moved).
    pub head: Option<String>,
}

fn is_sha(s: &str) -> bool {
    s.len() >= 7 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The whole verdict for one PR, read from the forge. Also asked by the
/// kept-set merge gate (#17672).
pub(crate) fn run(gh: &Path, repo: &str, args: &Args) -> Verdict {
    let pr = args.pr;
    let pr_path = format!("repos/{repo}/pulls/{pr}");
    let read_pr_shas = || -> Result<(String, String), String> {
        let body = crate::verdict_equivalence::gh_api_checked(OP, gh, None, &pr_path)?;
        let v: serde_json::Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
        let sha = |pointer| {
            v.pointer(pointer)
                .and_then(|s| s.as_str())
                .filter(|s| is_sha(s))
                .map(str::to_owned)
                .ok_or_else(|| format!("{pointer} missing"))
        };
        Ok((sha("/head/sha")?, sha("/base/sha")?))
    };
    let (head, base) = match read_pr_shas() {
        Ok(v) => v,
        Err(why) => return Verdict::Unreadable(format!("could not read the PR: {why}")),
    };
    if let Some(want) = &args.head {
        if !head.starts_with(want.as_str()) && !want.starts_with(&head) {
            return Verdict::Unreadable(format!("the PR head moved: {head} != {want}"));
        }
    }
    let merge_base = match forge_pr_diff::merge_base(OP, gh, repo, &base, &head) {
        Ok(m) => m,
        Err(why) => return Verdict::Unreadable(format!("could not read the merge base: {why}")),
    };
    let entries = match forge_pr_diff::list_files(|page| {
        forge_pr_diff::gh_fetch_page(OP, gh, repo, pr, page)
    }) {
        Ok(e) => e,
        Err(ListError::Fetch(why)) => {
            return Verdict::Unreadable(format!("could not read the file list: {why}"))
        }
        Err(ListError::Truncated) => {
            return Verdict::Unreadable("the PR's file list may be truncated".into())
        }
    };
    let mut complete = CompleteDiff {
        op: OP,
        gh,
        repo,
        base: DiffSide::new(&merge_base),
        head: DiffSide::new(&head),
        sections: None,
    };
    let verdict = decide_files(
        &entries,
        |f| forge_pr_diff::read_at(OP, gh, repo, f, &merge_base),
        |f| forge_pr_diff::read_at(OP, gh, repo, f, &head),
        |e| complete.patch(e),
    );
    // The file list is live, so either endpoint moving can invalidate the pinned comparison.
    match read_pr_shas() {
        Ok((now, _)) if now != head => {
            Verdict::Unreadable(format!("the PR head moved while reading: {now}"))
        }
        Ok((_, now)) if now != base => {
            Verdict::Unreadable(format!("the PR base moved while reading: {base} -> {now}"))
        }
        Ok(_) => verdict,
        Err(why) => Verdict::Unreadable(format!("could not re-read the PR head and base: {why}")),
    }
}

/// The verdict for PR `pr` of `repo` pinned to `head`, in process — the
/// decision `forge grant-widening` prints, for a daemon caller that merges
/// a PR it opened itself (#16710's revert).
#[must_use]
pub(crate) fn verdict_for(gh: &Path, repo: &str, pr: u32, head: &str) -> Verdict {
    if !is_sha(head) {
        return Verdict::Unreadable("--head is not a commit SHA".into());
    }
    run(
        gh,
        repo,
        &Args {
            pr,
            repo: Some(repo.to_string()),
            head: Some(head.to_string()),
        },
    )
}

fn one_line(s: &str) -> String {
    s.replace(char::is_control, " ")
}

/// Handle `loom-daemon forge grant-widening <pr> [--head SHA] [--repo OWNER/REPO]`. Never
/// returns: exits 0 / 1 / [`EX_UNREADABLE`] as documented on the module.
pub fn handle(args: &Args) -> Result<()> {
    let verdict = match forge_pr_diff::resolve_gh_repo(args.repo.as_deref()) {
        Err(RepoError::Invalid) => Verdict::Unreadable("--repo is not a plain OWNER/REPO".into()),
        Err(RepoError::Unresolved(why)) => Verdict::Unreadable(why),
        Ok(_) if args.head.as_deref().is_some_and(|h| !is_sha(h)) => {
            Verdict::Unreadable("--head is not a commit SHA".into())
        }
        Ok((gh, repo)) => run(Path::new(&gh), &repo, args),
    };
    match verdict {
        Verdict::NoWidening => {
            println!("GRANT_WIDENING=0");
            std::process::exit(0);
        }
        Verdict::Widening(lines) => {
            println!("GRANT_WIDENING=1");
            for l in lines {
                println!("GRANT_WIDENING_REASON={}", one_line(&l));
            }
            std::process::exit(1);
        }
        Verdict::Unreadable(why) => {
            println!("GRANT_WIDENING=unknown");
            println!("GRANT_WIDENING_REASON={}", one_line(&why));
            std::process::exit(EX_UNREADABLE);
        }
    }
}

#[cfg(test)]
#[path = "forge_grant_widening_tests.rs"]
mod tests;
