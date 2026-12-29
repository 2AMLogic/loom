//! `guard.verdict` spans from a shell hook's ask or deny (epic #17177). The
//! command guard records its own under the same name through
//! [`crate::guard_shadow::enforced_span`] (#17242). This path was built for the
//! bash destructive-command guard, deleted in #17242; an install that still has
//! that script calls it until resynced.
//!
//! Nothing recorded which guard rule fired. Steps ended
//! `loom.step.outcome.gate = guard_refused` (116 in one 24 h window) with no
//! record of what was refused or why, so there was no way to tell a rule that
//! catches real problems from one that is only friction. This was the evidence
//! half of the Rust rewrite.
//!
//! # Transport
//!
//! The same path as [`crate::cargo_target_guard`]'s deny span: the hook hands
//! the verdict to `loom-daemon guards verdict` (the command on stdin, never in
//! argv), which appends an instant span to the execution's trace journal
//! (`LOOM_TRACE_CONTEXT_FILE`, parented on `LOOM_TRACEPARENT`). The daemon
//! drains that journal to its OTLP exporters. A session with no traced
//! execution records nothing, and the hook does not even spawn the binary.
//!
//! The record is fire-and-forget: every failure (no journal, no parent, an
//! unwritable file, a missing binary) is silent and never changes the
//! verdict, which the hook has already decided before it calls this.
//!
//! # What is recorded
//!
//! - `loom.guard.verdict`: `ask` or `deny`.
//! - `loom.guard.category`: the rule family, from the rule tag's prefix
//!   ([`category`]): `catastrophic`, `write-confinement`,
//!   `primary-checkout-mutation`, `rm-scope`, `force-op`, `stash-scope`, `ask`,
//!   `cloud`, `reversible-gh`, `sql`, `lifecycle`, `gh-body-literal`,
//!   `cargo-clean`, `git-read-tree`, `masker-failed`, `untagged`, `other`.
//! - `loom.guard.rule`: the guard's own stable rule tag (#3771), made safe by
//!   [`rule_id`]: a plain tag (`stash-scope:main-checkout`) is kept; a suffix
//!   that is a regex pattern or carries command-derived text (`ask:printenv
//!   NAME`) becomes its leading word plus `h` and a 12-hex sha256 of the
//!   suffix (`ask:printenv:h…`). Map a pattern back by hashing the guard's
//!   pattern arrays.
//! - `loom.guard.command_sha`: the first 12 hex digits of the command's
//!   sha256, so repeats and retries of one command can be grouped.
//! - `loom.role`, `loom.runtime`, `loom.repo`, `loom.sweep_id`: from
//!   `LOOM_ROLE`, `LOOM_RUNTIME`, `LOOM_REPO` and `LOOM_SWEEP_ID` when set and
//!   well formed. The parent span links the record to its step either way.
//!
//! # What is never recorded
//!
//! The command, any path or argument from it, and the guard's reason text
//! (which quotes the command).

use std::io::Read;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};

use crate::telemetry::trace::{SpanName, SpanRecord, SpanStatus, TraceAttributes, TraceContext};

/// Span attribute: `ask` or `deny`.
pub const ATTR_VERDICT: &str = "loom.guard.verdict";
/// Span attribute: the rule family ([`category`]).
pub const ATTR_CATEGORY: &str = "loom.guard.category";
/// Span attribute: the stable rule id ([`rule_id`]).
pub const ATTR_RULE: &str = "loom.guard.rule";
/// Span attribute: a 12-hex sha256 prefix of the command.
pub const ATTR_COMMAND_SHA: &str = "loom.guard.command_sha";

/// Hex digits of the command hash kept on the span.
const COMMAND_SHA_LEN: usize = 12;
/// Longest plain rule tag or tag part kept verbatim.
const MAX_TOKEN: usize = 64;

/// The guard's decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Verdict {
    Ask,
    Deny,
}

impl Verdict {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Deny => "deny",
        }
    }
}

/// The ambient identity the span carries, read from the hook's environment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identity {
    pub role: Option<String>,
    pub runtime: Option<String>,
    pub repo: Option<String>,
    pub sweep_id: Option<String>,
}

impl Identity {
    /// `LOOM_ROLE`, `LOOM_RUNTIME`, `LOOM_REPO`, `LOOM_SWEEP_ID`.
    #[must_use]
    pub fn from_env() -> Self {
        let var = |k: &str| std::env::var(k).ok();
        Self {
            role: var("LOOM_ROLE"),
            runtime: var("LOOM_RUNTIME"),
            repo: var("LOOM_REPO"),
            sweep_id: var("LOOM_SWEEP_ID"),
        }
    }
}

impl Identity {
    /// Insert the well-formed fields as `loom.role`, `loom.runtime`,
    /// `loom.repo` and `loom.sweep_id`; a malformed one is dropped. Shared
    /// with [`crate::guard_shadow`]'s `guard.shadow` span.
    pub fn stamp(&self, attributes: &mut TraceAttributes) {
        for (key, value, slash) in [
            ("loom.role", &self.role, false),
            ("loom.runtime", &self.runtime, false),
            ("loom.repo", &self.repo, true),
            ("loom.sweep_id", &self.sweep_id, false),
        ] {
            if let Some(v) = token(value.as_deref(), slash) {
                attributes.insert(key.into(), v);
            }
        }
    }
}

/// `[A-Za-z0-9._-]`, plus `/` when `slash`, 1..=128 bytes. Anything else is
/// dropped rather than cleaned: these are ids, never free text.
fn token(value: Option<&str>, slash: bool) -> Option<String> {
    let v = value?.trim();
    (!v.is_empty()
        && v.len() <= 128
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c) || (slash && c == '/')))
    .then(|| v.to_string())
}

fn is_plain(s: &str) -> bool {
    let mut chars = s.chars();
    s.len() <= MAX_TOKEN
        && chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

fn sha_hex(bytes: &[u8], len: usize) -> String {
    let mut hex = hex::encode(Sha256::digest(bytes));
    hex.truncate(len);
    hex
}

/// The stable, safe rule id for one guard tag (`deny "<reason>" "<tag>"`).
///
/// - empty → `untagged`; a head that is not a plain token → `invalid`.
/// - `head` or `head:<plain>` → kept verbatim.
/// - `head:<anything else>` (a regex pattern, or text derived from the
///   command) → `head:<leading word>:h<12 hex>`, or `head:h<12 hex>` when the
///   suffix does not start with a word.
#[must_use]
pub fn rule_id(tag: &str) -> String {
    let tag = tag.trim();
    if tag.is_empty() {
        return "untagged".into();
    }
    let (head, suffix) = match tag.split_once(':') {
        Some((h, s)) => (h, Some(s)),
        None => (tag, None),
    };
    if !is_plain(head) {
        return "invalid".into();
    }
    let Some(suffix) = suffix else {
        return head.to_string();
    };
    if is_plain(suffix) {
        return format!("{head}:{suffix}");
    }
    let lead: String = suffix
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || "_-".contains(*c))
        .take(MAX_TOKEN)
        .collect();
    let hash = sha_hex(suffix.as_bytes(), COMMAND_SHA_LEN);
    if lead.is_empty() {
        format!("{head}:h{hash}")
    } else {
        format!("{head}:{lead}:h{hash}")
    }
}

/// The rule family for one guard tag. A closed set (see the module doc).
#[must_use]
pub fn category(tag: &str) -> &'static str {
    let tag = tag.trim();
    let head = tag.split(':').next().unwrap_or("");
    match head {
        "" => "untagged",
        // The bare default tags deny()/ask() fall back to.
        "deny" | "ask" if !tag.contains(':') => "untagged",
        "catastrophic" => "catastrophic",
        "ask" => "ask",
        "force-op" => "force-op",
        "stash-scope" => "stash-scope",
        "primary-checkout-mutation" => "primary-checkout-mutation",
        "cloud-cli" | "cloud-delete-ask" => "cloud",
        "reversible-gh" => "reversible-gh",
        "sql-ddl" | "sql-delete-no-where" => "sql",
        "lifecycle" => "lifecycle",
        "git-read-tree" => "git-read-tree",
        "masker-failed" => "masker-failed",
        h if h.starts_with("worktree-write-confinement") => "write-confinement",
        h if h.starts_with("rm-scope-") || h == "rm-protected-path" => "rm-scope",
        h if h.starts_with("cargo-clean-scope") => "cargo-clean",
        h if h.starts_with("gh-") && h.contains("-literal-at") => "gh-body-literal",
        _ => "other",
    }
}

/// The 12-hex sha256 prefix of `command`.
#[must_use]
pub fn command_sha(command: &[u8]) -> String {
    sha_hex(command, COMMAND_SHA_LEN)
}

/// The `guard.verdict` span: a child of `parent` when there is one, else its
/// own root.
#[must_use]
pub fn verdict_span(
    verdict: Verdict,
    tag: &str,
    command: &[u8],
    identity: &Identity,
    at: DateTime<Utc>,
    parent: Option<&TraceContext>,
) -> SpanRecord {
    let name = SpanName::GuardVerdict;
    let started = crate::telemetry::trace::instant(at);
    let pid = std::process::id().to_string();
    let sha = command_sha(command);
    let key = [name.as_str(), started.as_str(), pid.as_str(), sha.as_str()];
    let (context, parent_span_id) = match parent {
        Some(p) => (p.derived_child(&key), Some(p.span_id.clone())),
        None => (TraceContext::derived(name.as_str(), &key[1..]), None),
    };
    let mut attributes = TraceAttributes::new();
    attributes.insert(ATTR_VERDICT.into(), verdict.as_str().into());
    attributes.insert(ATTR_CATEGORY.into(), category(tag).into());
    attributes.insert(ATTR_RULE.into(), rule_id(tag));
    attributes.insert(ATTR_COMMAND_SHA.into(), sha);
    identity.stamp(&mut attributes);
    crate::telemetry::trace::provenance::stamp(&mut attributes);
    SpanRecord {
        context,
        parent_span_id,
        name,
        started_at: at,
        ended_at: at,
        status: SpanStatus::Ok,
        attributes,
        events: Vec::new(),
        links: Vec::new(),
    }
}

/// Append one verdict span to the journal at `file`, parented on `parent`.
/// Returns whether it was written; never panics.
pub fn journal(
    verdict: Verdict,
    tag: &str,
    command: &[u8],
    identity: &Identity,
    parent: &TraceContext,
    file: &Path,
) -> bool {
    let span = verdict_span(verdict, tag, command, identity, Utc::now(), Some(parent));
    match crate::telemetry::trace::journal::Journal::for_context(file).append_completed(span) {
        Ok(()) => true,
        Err(e) => {
            log::debug!("guard_verdict: span not journalled: {e}");
            false
        }
    }
}

/// `loom-daemon guards verdict`: read the command from stdin and journal the
/// span through the ambient trace context. Silent and infallible: with no
/// traced execution it reads nothing and writes nothing.
pub fn record_process(verdict: Verdict, tag: &str) {
    use crate::telemetry::trace::store::{CONTEXT_FILE_ENV, TRACEPARENT_ENV};
    let (parent, file) = crate::gh_invocation::telemetry::parse_ambient(
        std::env::var(TRACEPARENT_ENV).ok().as_deref(),
        std::env::var_os(CONTEXT_FILE_ENV).map(PathBuf::from),
    );
    let (Some(parent), Some(file)) = (parent, file) else {
        return;
    };
    let mut command = Vec::new();
    if std::io::stdin().lock().read_to_end(&mut command).is_err() {
        command.clear();
    }
    journal(verdict, tag, &command, &Identity::from_env(), &parent, &file);
}

#[cfg(test)]
#[path = "guard_verdict/tests.rs"]
mod tests;
