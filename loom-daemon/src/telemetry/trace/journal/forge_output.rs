//! Forge outputs recorded on a closing `loom.role_attempt` span (#16653).
//!
//! A `loom.role_attempt` records the item it was dispatched for (`loom.issue`,
//! `loom.pr_number`), not what the attempt *produced* on the forge. For roles
//! that create work (Hermit, Architect, Auditor filing issues; Builder opening
//! PRs; Curator/Judge/Doctor labelling and commenting; Champion merging), that
//! output is the outcome.
//!
//! # Capture & storage
//!
//! Every write made through the shared `loom-tools` / `loom-daemon` forge
//! dispatcher calls [`record_ambient`] with a typed [`ForgeOutput`]. Any forge
//! write that bypasses the dispatcher (a direct `gh` write through `agent_gh`
//! without `LOOM_GH_BOOKED=1`) records [`ForgeOutput::UnattributedWrite`] so
//! gaps are counted rather than dropped silently.
//!
//! Outputs fold into the active enclosing `loom.role_attempt` span in the
//! execution's trace journal (`LOOM_TRACE_CONTEXT_FILE`) by re-appending its
//! `Entry::Started` record — the same backward-compatible mechanism as
//! [`super::Journal::annotate_active`] (#15418), adding no new journal entry
//! variant that an older binary would fail to parse. When the attempt closes
//! ([`super::Journal::finish`] or [`super::Journal::finish_abandoned`]),
//! [`carry_recorded`] copies the accumulated `loom.output.*` attributes onto
//! the completed span record.

use std::collections::{BTreeMap, BTreeSet};

use super::{ActiveSpan, Entry};
use crate::telemetry::trace::{SpanName, SpanRecord, TraceAttributes, TraceContext};

/// Issue numbers created by this attempt (comma-separated).
pub const ISSUES_CREATED: &str = "loom.output.issues_created";
/// Pull request numbers opened by this attempt (comma-separated).
pub const PRS_OPENED: &str = "loom.output.prs_opened";
/// Issue/PR numbers commented on by this attempt (numbers only, no body text).
pub const COMMENTS: &str = "loom.output.comments";
/// Label transitions applied by this attempt (`<item>:+<add>,-<remove>;…`).
pub const LABELS: &str = "loom.output.labels";
/// Pull request numbers merged by this attempt (comma-separated).
pub const MERGES: &str = "loom.output.merges";
/// Count of forge writes observed during this attempt that bypassed the
/// shared dispatcher (integer string; absent when zero).
pub const UNATTRIBUTED_WRITES: &str = "loom.output.unattributed_writes";

/// Every `loom.output.*` span attribute key; admitted by `bounded_attributes`
/// and the gateway collector's span `keep_keys` (contract-tested).
pub const KEYS: &[&str] = &[
    ISSUES_CREATED,
    PRS_OPENED,
    COMMENTS,
    LABELS,
    MERGES,
    UNATTRIBUTED_WRITES,
];

/// Maximum encoded byte length per attribute, matching `bounded_attributes`.
const MAX_ATTR_BYTES: usize = 256;

/// Upper bound on parent-chain hops when walking from a child span up to its
/// enclosing `loom.role_attempt`.
const MAX_ANCESTOR_HOPS: usize = 16;

/// One forge write produced during a role attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForgeOutput {
    IssueCreated(u64),
    PrOpened(u64),
    Comment(u64),
    Labels {
        item: u64,
        added: Vec<String>,
        removed: Vec<String>,
    },
    Merged(u64),
    UnattributedWrite,
}

/// Fold `output` into `attributes` in place, keeping every value bounded to
/// [`MAX_ATTR_BYTES`] and free of control characters so `bounded_attributes`
/// always retains it.
pub fn fold(attributes: &mut TraceAttributes, output: &ForgeOutput) {
    match output {
        ForgeOutput::IssueCreated(n) => fold_number(attributes, ISSUES_CREATED, *n),
        ForgeOutput::PrOpened(n) => fold_number(attributes, PRS_OPENED, *n),
        ForgeOutput::Comment(n) => fold_number(attributes, COMMENTS, *n),
        ForgeOutput::Merged(n) => fold_number(attributes, MERGES, *n),
        ForgeOutput::Labels {
            item,
            added,
            removed,
        } => fold_labels(attributes, *item, added, removed),
        ForgeOutput::UnattributedWrite => {
            let next = attributes
                .get(UNATTRIBUTED_WRITES)
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0)
                .saturating_add(1);
            attributes.insert(UNATTRIBUTED_WRITES.to_owned(), next.to_string());
        }
    }
}

/// Append `number` to a comma-separated number list attribute, deduplicated
/// and bounded to [`MAX_ATTR_BYTES`].
fn fold_number(attributes: &mut TraceAttributes, key: &str, number: u64) {
    let token = number.to_string();
    match attributes.get(key) {
        None => {
            attributes.insert(key.to_owned(), token);
        }
        Some(existing) => {
            if existing.split(',').any(|n| n == token) {
                return;
            }
            let needed = existing.len() + 1 + token.len();
            if needed <= MAX_ATTR_BYTES {
                let mut updated = String::with_capacity(needed);
                updated.push_str(existing);
                updated.push(',');
                updated.push_str(&token);
                attributes.insert(key.to_owned(), updated);
            }
        }
    }
}

/// Sanitize a label name for the compact `<item>:+<add>,-<remove>;…` format.
fn sanitize_label(raw: &str) -> Option<String> {
    let clean: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control() && *c != ';' && *c != ',')
        .collect();
    let trimmed = clean.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Parsed representation of one item's label delta in `loom.output.labels`.
struct ItemLabels {
    item: u64,
    added: Vec<String>,
    removed: Vec<String>,
}

impl ItemLabels {
    fn encode(&self) -> Option<String> {
        let mut parts = Vec::with_capacity(self.added.len() + self.removed.len());
        for l in &self.added {
            parts.push(format!("+{l}"));
        }
        for l in &self.removed {
            parts.push(format!("-{l}"));
        }
        (!parts.is_empty()).then(|| format!("{}:{}", self.item, parts.join(",")))
    }
}

fn parse_labels_attr(raw: &str) -> Vec<ItemLabels> {
    let mut out = Vec::new();
    for segment in raw.split(';').filter(|s| !s.is_empty()) {
        let Some((num_str, ops)) = segment.split_once(':') else {
            continue;
        };
        let Ok(item) = num_str.parse::<u64>() else {
            continue;
        };
        let mut added = Vec::new();
        let mut removed = Vec::new();
        for tok in ops.split(',').filter(|t| !t.is_empty()) {
            if let Some(label) = tok.strip_prefix('+') {
                if !label.is_empty() && !added.iter().any(|x| x == label) {
                    added.push(label.to_owned());
                }
            } else if let Some(label) = tok.strip_prefix('-') {
                if !label.is_empty() && !removed.iter().any(|x| x == label) {
                    removed.push(label.to_owned());
                }
            }
        }
        if !added.is_empty() || !removed.is_empty() {
            out.push(ItemLabels {
                item,
                added,
                removed,
            });
        }
    }
    out
}

fn fold_labels(attributes: &mut TraceAttributes, item: u64, added: &[String], removed: &[String]) {
    let clean_added: Vec<String> = added.iter().filter_map(|l| sanitize_label(l)).collect();
    let clean_removed: Vec<String> = removed.iter().filter_map(|l| sanitize_label(l)).collect();
    if clean_added.is_empty() && clean_removed.is_empty() {
        return;
    }
    let mut entries = attributes
        .get(LABELS)
        .map(|s| parse_labels_attr(s))
        .unwrap_or_default();
    if let Some(existing) = entries.iter_mut().find(|e| e.item == item) {
        for l in clean_added {
            if !existing.added.contains(&l) {
                existing.added.push(l);
            }
        }
        for l in clean_removed {
            if !existing.removed.contains(&l) {
                existing.removed.push(l);
            }
        }
    } else {
        let mut dedup_added = Vec::new();
        for l in clean_added {
            if !dedup_added.contains(&l) {
                dedup_added.push(l);
            }
        }
        let mut dedup_removed = Vec::new();
        for l in clean_removed {
            if !dedup_removed.contains(&l) {
                dedup_removed.push(l);
            }
        }
        entries.push(ItemLabels {
            item,
            added: dedup_added,
            removed: dedup_removed,
        });
    }
    let mut encoded = String::new();
    for entry in &entries {
        let Some(seg) = entry.encode() else {
            continue;
        };
        if encoded.is_empty() {
            if seg.len() <= MAX_ATTR_BYTES {
                encoded.push_str(&seg);
            } else if let Some(prefix) = truncate_label_segment(&seg) {
                encoded.push_str(&prefix);
            }
        } else if encoded.len() + 1 + seg.len() <= MAX_ATTR_BYTES {
            encoded.push(';');
            encoded.push_str(&seg);
        }
    }
    if !encoded.is_empty() {
        attributes.insert(LABELS.to_owned(), encoded);
    }
}

/// Fit one `<item>:+a,-b,...` segment within [`MAX_ATTR_BYTES`] on a comma
/// boundary so a single huge edit never causes the entire attribute to drop.
fn truncate_label_segment(seg: &str) -> Option<String> {
    let (head, ops) = seg.split_once(':')?;
    let mut out = format!("{head}:");
    let mut first = true;
    for tok in ops.split(',') {
        let extra = usize::from(!first) + tok.len();
        if out.len() + extra > MAX_ATTR_BYTES {
            break;
        }
        if !first {
            out.push(',');
        }
        out.push_str(tok);
        first = false;
    }
    (!first).then_some(out)
}

/// Find the active enclosing `loom.role_attempt` span for `caller` by walking
/// the journal's `parent_span_id` chain from `caller.span_id` upward.
pub(super) fn find_active_role_attempt(
    entries: Vec<Entry>,
    caller: &TraceContext,
) -> Option<ActiveSpan> {
    let mut parent_of: BTreeMap<String, Option<String>> = BTreeMap::new();
    for entry in &entries {
        let record = match entry {
            Entry::Started(a) => &a.record,
            Entry::Completed(r) => r,
            Entry::Owner { .. } | Entry::Supervisor { .. } => continue,
        };
        if record.context.trace_id == caller.trace_id {
            parent_of.insert(
                record.context.span_id.as_str().to_owned(),
                record
                    .parent_span_id
                    .as_ref()
                    .map(|p| p.as_str().to_owned()),
            );
        }
    }
    let active: BTreeMap<String, ActiveSpan> = super::Journal::active_entries(entries)
        .into_iter()
        .map(|a| (a.record.context.span_id.as_str().to_owned(), a))
        .collect();
    let mut current = Some(caller.span_id.as_str().to_owned());
    let mut visited = BTreeSet::new();
    for _ in 0..=MAX_ANCESTOR_HOPS {
        let id = current?;
        if !visited.insert(id.clone()) {
            return None;
        }
        if let Some(span) = active.get(&id) {
            if span.record.name == SpanName::RoleAttempt
                && span.record.context.trace_id == caller.trace_id
            {
                return Some(span.clone());
            }
        }
        current = parent_of.get(&id).and_then(Clone::clone);
    }
    None
}

/// Carry `loom.output.*` attributes recorded via `Entry::Started` updates onto
/// a closing `loom.role_attempt` record.
pub(super) fn carry_recorded(record: &mut SpanRecord, entries: &[Entry]) {
    let latest = entries.iter().rev().find_map(|entry| match entry {
        Entry::Started(active) if active.record.context == record.context => Some(&active.record),
        _ => None,
    });
    let Some(latest) = latest else {
        return;
    };
    for key in KEYS {
        if let Some(value) = latest.attributes.get(*key) {
            record
                .attributes
                .entry((*key).to_owned())
                .or_insert_with(|| value.clone());
        }
    }
}

/// Best-effort: record `output` into the ambient execution's trace journal
/// (`LOOM_TRACEPARENT` + `LOOM_TRACE_CONTEXT_FILE`). A no-op outside a traced
/// attempt; never fails or panics into the caller.
pub fn record_ambient(output: &ForgeOutput) {
    let (Some(caller), Some(context_file)) = crate::gh_invocation::telemetry::ambient_journal()
    else {
        return;
    };
    if let Err(e) = super::Journal::for_context(&context_file).record_forge_output(&caller, output)
    {
        log::debug!("observability: forge output not journalled: {e}");
    }
}

/// Parse the item number from the URL printed by `gh issue create` or
/// `gh pr create` (last non-empty line ending in `/issues/<N>` or `/pull/<N>`).
#[must_use]
pub fn parse_created_number(entity: &str, stdout: &str) -> Option<u64> {
    let segment = match entity {
        "issue" => "/issues/",
        "pr" => "/pull/",
        _ => return None,
    };
    stdout.lines().rev().find_map(|line| {
        let trimmed = line.trim();
        let (_, tail) = trimmed.rsplit_once(segment)?;
        let digits = tail.split(['/', '?', '#']).next()?;
        digits.parse::<u64>().ok()
    })
}

/// Parse a `loom-tools forge issue|pr <args…>` passthrough write into a typed
/// [`ForgeOutput`], given the entity (`"issue"` or `"pr"`), its trailing args,
/// and optional captured stdout (for `create`).
#[must_use]
pub fn parse_passthrough_output(
    entity: &str,
    args: &[String],
    stdout: Option<&str>,
) -> Option<ForgeOutput> {
    let op = args.first()?.as_str();
    let rest = &args[1..];
    match (entity, op) {
        ("issue", "create") => {
            parse_created_number("issue", stdout?).map(ForgeOutput::IssueCreated)
        }
        ("pr", "create") => parse_created_number("pr", stdout?).map(ForgeOutput::PrOpened),
        ("issue" | "pr", "comment") => {
            if rest
                .iter()
                .any(|a| a == "--delete-last" || a == "--edit-last" || a == "--web" || a == "-w")
            {
                return None;
            }
            first_item_number(rest).map(ForgeOutput::Comment)
        }
        ("pr", "merge") => first_item_number(rest).map(ForgeOutput::Merged),
        ("issue" | "pr", "edit") => {
            let item = first_item_number(rest)?;
            let added = collect_label_flags(rest, "--add-label");
            let removed = collect_label_flags(rest, "--remove-label");
            if added.is_empty() && removed.is_empty() {
                None
            } else {
                Some(ForgeOutput::Labels {
                    item,
                    added,
                    removed,
                })
            }
        }
        _ => None,
    }
}

/// Extract the first positional issue/PR number from `gh issue|pr <op>` args,
/// skipping flags and their values. Accepts `42`, `#42`, or a GitHub URL.
fn first_item_number(args: &[String]) -> Option<u64> {
    const VALUED_FLAGS: &[&str] = &[
        "-R",
        "--repo",
        "-b",
        "--body",
        "-F",
        "--body-file",
        "-t",
        "--title",
        "--add-label",
        "--remove-label",
        "--add-assignee",
        "--remove-assignee",
        "--add-project",
        "--remove-project",
        "--add-reviewer",
        "--remove-reviewer",
        "-m",
        "--milestone",
        "-B",
        "--base",
        "--match-head-commit",
        "--subject",
        "--author-email",
    ];
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--" {
            return args.get(i + 1).and_then(|s| parse_item_selector(s));
        }
        if a.starts_with('-') {
            if !a.contains('=') && VALUED_FLAGS.contains(&a) {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        return parse_item_selector(a);
    }
    None
}

fn parse_item_selector(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if let Ok(n) = trimmed.strip_prefix('#').unwrap_or(trimmed).parse::<u64>() {
        return Some(n);
    }
    parse_created_number("issue", trimmed).or_else(|| parse_created_number("pr", trimmed))
}

fn collect_label_flags(args: &[String], flag: &str) -> Vec<String> {
    let prefix = format!("{flag}=");
    let mut labels = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let value = if args[i] == flag {
            i += 1;
            args.get(i).map(String::as_str)
        } else {
            args[i].strip_prefix(&prefix)
        };
        if let Some(val) = value {
            for part in val.split(',') {
                if let Some(clean) = sanitize_label(part) {
                    if !labels.contains(&clean) {
                        labels.push(clean);
                    }
                }
            }
        }
        i += 1;
    }
    labels
}

/// Whether a raw `gh` argv (without the `gh` binary name) is a forge write
/// that should be counted as an unattributed write when invoked outside the
/// shared dispatcher (`LOOM_GH_BOOKED != "1"`).
#[must_use]
pub fn is_gh_write(args: &[String]) -> bool {
    if args.is_empty()
        || args
            .iter()
            .any(|a| matches!(a.as_str(), "--help" | "-h" | "--version" | "--web" | "-w"))
    {
        return false;
    }
    let cmd = args[0].as_str();
    let verb = args.get(1).map(String::as_str).unwrap_or("");
    match (cmd, verb) {
        ("issue", v) => matches!(
            v,
            "create"
                | "edit"
                | "comment"
                | "close"
                | "reopen"
                | "delete"
                | "lock"
                | "unlock"
                | "pin"
                | "unpin"
                | "transfer"
                | "develop"
        ),
        ("pr", v) => matches!(
            v,
            "create"
                | "edit"
                | "comment"
                | "close"
                | "reopen"
                | "merge"
                | "ready"
                | "review"
                | "lock"
                | "unlock"
                | "update-branch"
        ),
        ("label", v) => matches!(v, "create" | "edit" | "delete" | "clone"),
        ("release", v) => matches!(v, "create" | "edit" | "delete" | "delete-asset" | "upload"),
        ("repo", v) => matches!(
            v,
            "create" | "edit" | "delete" | "archive" | "unarchive" | "rename" | "fork" | "sync"
        ),
        ("run", v) => matches!(v, "rerun" | "cancel" | "delete"),
        ("workflow", v) => matches!(v, "run" | "enable" | "disable"),
        ("secret" | "variable", v) => matches!(v, "set" | "delete" | "remove"),
        ("api", _) => is_gh_api_write(&args[1..]),
        _ => false,
    }
}

fn is_gh_api_write(args: &[String]) -> bool {
    let mut method: Option<String> = None;
    let mut has_body_flag = false;
    let mut is_graphql = false;
    let mut has_graphql_mutation = false;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "-X" || a == "--method" {
            if let Some(m) = args.get(i + 1) {
                method = Some(m.to_ascii_uppercase());
            }
            i += 2;
            continue;
        }
        if let Some(m) = a
            .strip_prefix("--method=")
            .or_else(|| a.strip_prefix("-X").filter(|rest| !rest.is_empty()))
        {
            method = Some(m.to_ascii_uppercase());
            i += 1;
            continue;
        }
        if matches!(a, "-f" | "-F" | "--field" | "--raw-field" | "--input") {
            has_body_flag = true;
            if let Some(val) = args.get(i + 1) {
                if looks_like_graphql_mutation(val) {
                    has_graphql_mutation = true;
                }
            }
            i += 2;
            continue;
        }
        if a.starts_with("--field=")
            || a.starts_with("--raw-field=")
            || a.starts_with("--input=")
            || a.starts_with("-f") && a.len() > 2
            || a.starts_with("-F") && a.len() > 2
        {
            has_body_flag = true;
            if looks_like_graphql_mutation(a) {
                has_graphql_mutation = true;
            }
            i += 1;
            continue;
        }
        if matches!(
            a,
            "-H" | "--header" | "-q" | "--jq" | "-t" | "--template" | "--hostname" | "--cache"
        ) {
            i += 2;
            continue;
        }
        if !a.starts_with('-') {
            let trimmed = a.trim_start_matches('/');
            if trimmed == "graphql" || trimmed.starts_with("graphql?") {
                is_graphql = true;
            }
        }
        i += 1;
    }

    if is_graphql {
        return has_graphql_mutation;
    }
    match method.as_deref() {
        Some("POST" | "PUT" | "PATCH" | "DELETE") => true,
        Some("GET" | "HEAD" | "OPTIONS") => false,
        Some(_) => false,
        None => has_body_flag,
    }
}

fn looks_like_graphql_mutation(field: &str) -> bool {
    let lower = field.to_ascii_lowercase();
    let body = lower
        .split_once("query=")
        .map_or(lower.as_str(), |(_, rhs)| rhs)
        .trim_start();
    body.starts_with("mutation")
}

#[cfg(test)]
#[path = "forge_output/tests.rs"]
mod tests;
