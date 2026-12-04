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
//! - **Any other text file** (code, scripts, HCL), by diff pattern: an added line that grants a
//!   level of `write` or `admin` on a GitHub permission scope, `write-all`,
//!   `repository_selection: all`, a `gh auth login|refresh` with `--scopes`, or an OAuth/token
//!   scope list widens unless the same line was removed elsewhere in the PR (a move). A removed
//!   line that *restricts* a token (`permissions`, `repositories`, `repository_ids`) widens
//!   unless the same file still adds a line naming that restriction, or the line moved. Markdown
//!   and plain text grant nothing; test and fixture paths run nowhere with a credential.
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
//!   read (a forge error, a truncated list, an unparseable workflow, a missing patch, a head that
//!   moved). The decision is deferred, never taken as "no widening".
//! - clap's `2` (a daemon predating the verb) and `126`/`127` (no binary) are also "defer".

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
    /// App-token steps that state their permissions (`permission-<scope>` inputs).
    mint_explicit: u32,
    /// App-token steps that state none, so the token inherits every permission of the App's
    /// installation, which is not readable here.
    mint_inherit: u32,
    /// Set when a grant-keyword-free config did not parse. Harmless when the other side declares
    /// nothing, but it cannot show that a restriction the other side declared survived.
    unparsed: Option<String>,
}

impl Grants {
    /// Whether the text declared any grant, restriction or resource.
    fn is_grant_bearing(&self) -> bool {
        !self.scopes.is_empty() || !self.resources.is_empty() || !self.restrictions.is_empty()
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
        // A base token that inherits the whole installation already holds whatever an explicit
        // `permission-*` request can name.
        if scope.starts_with("mint:") && base.mint_inherit > 0 {
            continue;
        }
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
        out.push(format!("new {resource}"));
    }
    // A minted token with no stated permissions inherits the whole installation; with no token
    // minted before, that is a new credential of unstated width.
    if head.mint_inherit > 0 && base.mint_inherit == 0 && base.mint_explicit == 0 {
        out.push("new App token inheriting the installation's permissions".into());
    }
    for (path, parent) in &base.restrictions {
        if !head.restrictions.contains_key(path) && head.containers.contains(parent) {
            out.push(format!("removed restriction {path}"));
        }
    }
    out
}

/// Whether the head's App tokens may inherit more than the base stated: a token stopped stating
/// its permissions (an explicit one was converted), or one was added beside explicit-only tokens.
fn inherits_unknown_installation(base: &Grants, head: &Grants) -> bool {
    let converted =
        head.mint_inherit > base.mint_inherit && head.mint_explicit < base.mint_explicit;
    let added_beside = base.mint_inherit == 0 && base.mint_explicit > 0 && head.mint_inherit > 0;
    converted || added_beside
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
    // An App token that stopped stating its permissions inherits the installation's, which may
    // exceed what the base stated.
    if inherits_unknown_installation(&base[0], &head[0]) {
        return Cmp::Unknown(
            "a minted App token now inherits the installation's permissions, which are \
             unavailable, and the base stated its own"
                .into(),
        );
    }
    Cmp::Same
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
        collect_token_minting(job, &mut grants);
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
    Ok(grants)
}

/// A step that mints a GitHub App installation token states that token's grant in its `with:`
/// inputs: `permission-<scope>` levels, and the `repositories` / `owner` it spans. A token that
/// loses `repositories` spans every repository of the installation.
fn collect_token_minting(job: &Y, grants: &mut Grants) {
    let Some(Y::Seq(steps)) = job.get("steps") else {
        return;
    };
    for step in steps {
        let Some(Y::Str(uses)) = step.get("uses") else {
            continue;
        };
        let uses = uses.to_ascii_lowercase();
        if !(uses.contains("app-token") || uses.contains("github-app")) {
            continue;
        }
        let mut states_permissions = false;
        let mut repositories: BTreeSet<String> = BTreeSet::new();
        let mut owner: Option<String> = None;
        if let Some(Y::Map(inputs)) = step.get("with") {
            for (k, v) in inputs {
                let (Y::Str(key), Some(value)) = (k, scalar(v)) else {
                    continue;
                };
                let key = key.trim().to_ascii_lowercase().replace('_', "-");
                if let Some(name) = key.strip_prefix("permission-") {
                    states_permissions = true;
                    if let Some(level) = Level::parse(&value) {
                        grants.raise(format!("mint:{name}"), level);
                    }
                } else if matches!(key.as_str(), "repositories" | "repository") {
                    repositories.extend(
                        collapse_expressions(&value)
                            .split(|c: char| c.is_whitespace() || c == ',')
                            .filter(|r| !r.is_empty())
                            .map(mint_repository_name),
                    );
                } else if key == "owner" && !value.is_empty() {
                    grants.resources.insert(format!("mint-owner:{value}"));
                    owner = Some(value.to_ascii_lowercase());
                }
            }
        }
        // With no permission inputs the token carries every permission of the installation.
        if states_permissions {
            grants.mint_explicit += 1;
        } else {
            grants.mint_inherit += 1;
        }
        // With no `repositories` input the token spans the current repository, or, when an
        // `owner` is named, every repository of that owner's installation: two different targets.
        if repositories.is_empty() {
            repositories.insert(match owner {
                Some(o) => format!("@all-of:{o}"),
                None => CURRENT_REPOSITORY.to_string(),
            });
        }
        for repo in repositories {
            grants.resources.insert(format!("mint-repository:{repo}"));
        }
    }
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
/// A one-line reason when a file that mentions a grant key cannot be parsed.
pub fn config_grants(text: &str) -> Result<Grants, String> {
    let mut grants = Grants::default();
    if !CONFIG_KEYWORDS.iter().any(|k| text.contains(k)) {
        // No grant key, so nothing to grant, but the maps still exist: a removed restriction is
        // only read as one when its enclosing map survives, which parsing (not the keyword gate)
        // decides. An unparseable keyword-free file declares nothing, but the failure is
        // recorded: `compare` needs it when the other side declared a restriction.
        match parse_yaml(text) {
            Ok(root) => walk_config(&root, "", &mut grants),
            Err(why) => grants.unparsed = Some(why),
        }
        return Ok(grants);
    }
    let root = parse_yaml(text)?;
    walk_config(&root, "", &mut grants);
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

fn walk_config(node: &Y, path: &str, grants: &mut Grants) {
    match node {
        Y::Map(pairs) => {
            grants.containers.insert(path.to_string());
            for (k, v) in pairs {
                let key = scalar(k).unwrap_or_else(|| "?".into());
                let here = format!("{path}/{key}");
                match key.to_ascii_lowercase().as_str() {
                    "permissions" | "default_permissions" => {
                        let before = grants.scopes.len();
                        grant_map(v, &here, grants);
                        if grants.scopes.len() > before {
                            grants.restrictions.insert(here.clone(), path.to_string());
                        }
                    }
                    "repository_selection" => {
                        if let Some(value) = scalar(v) {
                            let level = match value.to_ascii_lowercase().as_str() {
                                "selected" | "none" => Level::Read,
                                _ => Level::Write, // `all`, or a value not known to be narrower
                            };
                            grants.raise(format!("cfg{here}:selection"), level);
                        }
                    }
                    "repositories" | "repository_ids" | "repository_names" | "scopes"
                    | "oauth_scopes" | "token_scopes" => {
                        list_resources(v, &here, grants);
                        grants.restrictions.insert(here.clone(), path.to_string());
                    }
                    _ => {}
                }
                walk_config(v, &here, grants);
            }
        }
        Y::Seq(items) => {
            for (i, item) in items.iter().enumerate() {
                walk_config(item, &format!("{path}[{}]", element_id(item, i)), grants);
            }
        }
        _ => {}
    }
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

fn list_resources(node: &Y, path: &str, grants: &mut Grants) {
    match node {
        Y::Seq(items) => {
            for item in items {
                if let Some(v) = scalar(item) {
                    grants.resources.insert(format!("cfg{path}:{v}"));
                }
            }
        }
        Y::Str(s) => {
            for v in s
                .split(|c: char| c.is_whitespace() || c == ',')
                .filter(|v| !v.is_empty())
            {
                grants.resources.insert(format!("cfg{path}:{v}"));
            }
        }
        _ => {}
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

/// The `+` / `-` lines of a unified-diff patch, trimmed, comments dropped.
fn patch_lines(patch: &str, sign: char) -> Vec<&str> {
    patch
        .lines()
        .filter_map(|l| l.strip_prefix(sign))
        .map(str::trim)
        .filter(|l| !l.is_empty() && !is_comment(l))
        .collect()
}

/// Line-pattern widenings of one file's patch. `removed_anywhere` / `added_anywhere` are the
/// PR-wide trimmed removed/added lines, so a line that only moved is not a change.
fn line_widenings(
    patch: &str,
    removed_anywhere: &HashSet<String>,
    added_anywhere: &HashSet<String>,
) -> Vec<String> {
    let added = patch_lines(patch, '+');
    let mut out = Vec::new();
    for line in &added {
        if grant_patterns().iter().any(|re| re.is_match(line)) && !removed_anywhere.contains(*line)
        {
            out.push(format!("added grant: {}", short(line)));
        }
    }
    for line in patch_lines(patch, '-') {
        if added_anywhere.contains(line) {
            continue;
        }
        for re in restrict_patterns() {
            let Some(key) = re.captures(line).and_then(|c| c.get(1)) else {
                continue;
            };
            let key = key.as_str().to_ascii_lowercase();
            if !added.iter().any(|a| a.to_ascii_lowercase().contains(&key)) {
                out.push(format!("removed restriction: {}", short(line)));
            }
        }
    }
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

/// Decide over the whole file list. `read_base` / `read_head` return a file's text at the merge
/// base / the PR head.
pub(crate) fn decide_files<B, H>(
    entries: &[FileEntry],
    mut read_base: B,
    mut read_head: H,
) -> Verdict
where
    B: FnMut(&str) -> Result<String, String>,
    H: FnMut(&str) -> Result<String, String>,
{
    // A line only "moved" when it left one file and entered another that is itself examined:
    // deleting a grant from prose or a test must not excuse adding it to a script.
    let collect = |sign: char| -> HashSet<String> {
        entries
            .iter()
            .filter(|e| {
                let base_path = e.previous_filename.as_deref().unwrap_or(&e.filename);
                kind(base_path) != Kind::Skip || kind(&e.filename) != Kind::Skip
            })
            .filter_map(|e| e.patch.as_deref())
            .flat_map(|p| patch_lines(p, sign))
            .map(str::to_string)
            .collect()
    };
    let (removed_all, added_all) = (collect('-'), collect('+'));
    let mut found = Vec::new();
    let mut unreadable = None;
    for e in entries {
        let base_path = e.previous_filename.as_deref().unwrap_or(&e.filename);
        let (base_kind, head_kind) = (kind(base_path), kind(&e.filename));
        if structural(base_kind) || structural(head_kind) {
            let side =
                |present: bool,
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
            continue;
        }
        if head_kind == Kind::Skip && base_kind == Kind::Skip {
            continue;
        }
        match e.patch.as_deref() {
            Some(patch) => found.extend(
                line_widenings(patch, &removed_all, &added_all)
                    .into_iter()
                    .map(|w| format!("{}: {w}", e.filename)),
            ),
            None if e.status == "renamed" => {} // a pure rename has no patch and changes no line
            None => {
                unreadable.get_or_insert(format!(
                    "{}: the forge returned no patch (binary or too large)",
                    e.filename
                ));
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

fn json_field(body: &[u8], pointer: &str) -> Result<String, String> {
    let v: serde_json::Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    v.pointer(pointer)
        .and_then(|s| s.as_str())
        .filter(|s| is_sha(s))
        .map(str::to_string)
        .ok_or_else(|| format!("{pointer} missing"))
}

fn read_at(gh: &Path, repo: &str, file: &str, sha: &str) -> Result<String, String> {
    if !forge_pr_diff::safe_path(file) {
        return Err("unsafe file path".into());
    }
    let path = format!("repos/{repo}/contents/{file}?ref={sha}");
    forge_pr_diff::decode_contents(&crate::verdict_equivalence::gh_api_checked(
        OP, gh, None, &path,
    )?)
}

fn run(gh: &Path, repo: &str, args: &Args) -> Verdict {
    let pr = args.pr;
    let pr_path = format!("repos/{repo}/pulls/{pr}");
    let head_sha = || {
        crate::verdict_equivalence::gh_api_checked(OP, gh, None, &pr_path)
            .and_then(|b| json_field(&b, "/head/sha").map(|h| (h, b)))
    };
    let (head, body) = match head_sha() {
        Ok(v) => v,
        Err(why) => return Verdict::Unreadable(format!("could not read the PR: {why}")),
    };
    if let Some(want) = &args.head {
        if !head.starts_with(want.as_str()) && !want.starts_with(&head) {
            return Verdict::Unreadable(format!("the PR head moved: {head} != {want}"));
        }
    }
    let base = match json_field(&body, "/base/sha") {
        Ok(b) => b,
        Err(why) => return Verdict::Unreadable(format!("could not read the PR base: {why}")),
    };
    let merge_base = match crate::verdict_equivalence::gh_api_checked(
        OP,
        gh,
        None,
        &format!("repos/{repo}/compare/{base}...{head}"),
    )
    .and_then(|b| json_field(&b, "/merge_base_commit/sha"))
    {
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
    let verdict = decide_files(
        &entries,
        |f| read_at(gh, repo, f, &merge_base),
        |f| read_at(gh, repo, f, &head),
    );
    // The file list is read live; a push while it was read makes it a different PR.
    match head_sha() {
        Ok((now, _)) if now == head => verdict,
        Ok((now, _)) => Verdict::Unreadable(format!("the PR head moved while reading: {now}")),
        Err(why) => Verdict::Unreadable(format!("could not re-read the PR head: {why}")),
    }
}

fn one_line(s: &str) -> String {
    s.replace(['\n', '\r'], " ")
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
