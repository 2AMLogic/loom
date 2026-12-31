//! The `reaper.pass` span (#12461): one per worktree-reaper pass over one repo
//! and one worktree class, so the outcomes #12453 measured from host logs and
//! `du` reach the OTLP exporter.
//!
//! A pass is one of four, named by `loom.reaper.class` (`issue` / `pr`) and
//! `loom.reaper.phase`:
//!
//! - `reap`: the removal pass. `removed` / `failed` / `preserved` count
//!   worktrees, `bytes` is what the removed worktrees held.
//! - `reclaim`: the artifact-reclaim pass over the worktrees the removal pass
//!   kept. `removed` / `failed` count artifact directories, `preserved` the
//!   worktrees left untouched as a whole, `bytes` what was reclaimed.
//!
//! `loom.reaper.preserved.<reason>` splits `preserved` by the gate's fixed
//! category ([`PRESERVE_REASONS`]), never its free-text wording, so the series
//! count is bounded by that list. The repo is the workspace directory's name,
//! never a path.
//!
//! The span is an instant (the log seam has no start time), its own root, keyed
//! like every derived ID on the facts that name it, and carries the daemon's
//! version and full SHA through [`provenance::stamp`](crate::telemetry::trace::provenance::stamp).
//!
//! [`SeatAttempt`] / [`seat_reclaim_span`] build the `loom.seat_reclaim` span
//! (#17217) beside these: one per seat a private-workspace seat-reclaim walk
//! reached **or skipped**, so "is reclaim running, and what does it free?" is
//! answerable from the store. A seat the walk skipped emits nothing above —
//! `report_seat` publishes the per-seat passes only for an outcome — which is
//! how days of `skip(image)` went unseen (2AMLogic/.loom#822).

use std::path::Path;

use chrono::{DateTime, Utc};

use crate::telemetry::trace::{
    SpanName, SpanRecord, SpanStatus, TraceAttributes, TraceContext, TraceId, STATUS_MESSAGE,
};

/// The removal pass.
pub const PHASE_REAP: &str = "reap";
/// The artifact-reclaim pass.
pub const PHASE_RECLAIM: &str = "reclaim";

/// Every `loom.reaper.preserved.<reason>` category, plus `other` for a wording
/// no category claims. This list is the span-attribute allowlist's source.
pub const PRESERVE_REASONS: &[&str] = &[
    "in_use",
    "unmanaged",
    "editable_install",
    "issue_open",
    "pr_open",
    "pr_unknown",
    "not_merged",
    "grace",
    "uncommitted",
    "private_workspace",
    "backup_failed",
    "other",
];

/// The fixed category for the reaper's free-text preserve wording.
#[must_use]
pub fn preserve_reason(wording: &str) -> &'static str {
    let w = wording.to_ascii_lowercase();
    // Grace first: "no PR found ..., grace period not passed" also names a PR.
    // Then the #12458 backup failure, whose git error text can name a push,
    // a remote or a branch and would otherwise land in `not_merged`.
    if w.contains("grace period") {
        "grace"
    } else if w.starts_with("remote backup failed") {
        "backup_failed"
    } else if w.starts_with("uncommitted") {
        "uncommitted"
    } else if w.starts_with("editable") {
        "editable_install"
    } else if w.starts_with("no .loom-managed") {
        "unmanaged"
    } else if w.starts_with("private workspace") {
        "private_workspace"
    } else if w.starts_with("pr still open") {
        "pr_open"
    } else if w.starts_with("pr status unknown") {
        "pr_unknown"
    } else if w.starts_with("issue is ") {
        "issue_open"
    } else if w.contains("in use") || w.contains("in-use") || w.contains("claim") {
        "in_use"
    } else if w.contains("merged") || w.contains("unpushed") || w.contains("pushed") {
        "not_merged"
    } else {
        "other"
    }
}

/// One pass's outcome, as the span reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pass<'a> {
    /// `issue` / `pr`.
    pub class: &'a str,
    /// [`PHASE_REAP`] / [`PHASE_RECLAIM`].
    pub phase: &'a str,
    pub scanned: usize,
    pub removed: usize,
    pub failed: usize,
    /// The wording of each worktree the pass left alone.
    pub preserved: Vec<&'a str>,
    /// Bytes reclaimed (worktrees for `reap`, artifact directories for `reclaim`).
    pub bytes: u64,
    /// Open-item worktrees whose whole state was pushed to a remote backup
    /// ref before removal (#12458). Always `0` for `reclaim`.
    pub backed_up: usize,
    /// The backup refs that pass pushed, one per `backed_up` worktree — the
    /// restore handle, so an operator can find the content from the span.
    pub backup_refs: Vec<&'a str>,
    /// The pass stopped before it evaluated every candidate it listed
    /// (#17485), so its counts cover only part of them: the seat pass sets
    /// it when a Git error stopped its inspection. What it did not reach
    /// appears in neither `removed`, `failed` nor `preserved`.
    pub incomplete: bool,
}

/// The workspace directory's name, lowercased: the repo identity a span can
/// carry without a path or a `gh` lookup.
fn repo_name(repo_root: &Path) -> String {
    repo_root
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().to_ascii_lowercase())
}

/// The span for `p` over `repo_root`, at `at`.
#[must_use]
pub fn pass_span(repo_root: &Path, p: &Pass<'_>, at: DateTime<Utc>) -> SpanRecord {
    let name = SpanName::ReaperPass;
    let repo = repo_name(repo_root);
    let instant = crate::telemetry::trace::instant(at);
    let pid = std::process::id().to_string();
    let context = TraceContext::derived(
        name.as_str(),
        &[
            repo.as_str(),
            p.class,
            p.phase,
            instant.as_str(),
            pid.as_str(),
        ],
    );
    let mut attributes = TraceAttributes::new();
    attributes.insert("loom.repo".into(), repo);
    attributes.insert("loom.reaper.class".into(), p.class.to_string());
    attributes.insert("loom.reaper.phase".into(), p.phase.to_string());
    attributes.insert("loom.reaper.scanned".into(), p.scanned.to_string());
    attributes.insert("loom.reaper.removed".into(), p.removed.to_string());
    attributes.insert("loom.reaper.failed".into(), p.failed.to_string());
    attributes.insert("loom.reaper.preserved".into(), p.preserved.len().to_string());
    attributes.insert("loom.reaper.bytes".into(), p.bytes.to_string());
    // #12458: the restore handles. Only `reap` over open items ever sets them;
    // absent when nothing was backed up, like the per-reason counts.
    attributes.insert("loom.reaper.backed_up".into(), p.backed_up.to_string());
    if !p.backup_refs.is_empty() {
        attributes.insert("loom.reaper.backup_refs".into(), p.backup_refs.join(" "));
    }
    // #17485: absent when the pass ran to the end, like the per-reason
    // counts — an operator reading a checkout's absence from every count
    // needs to know whether the pass ever judged it.
    if p.incomplete {
        attributes.insert("loom.reaper.inspection_incomplete".into(), "true".to_owned());
    }
    for reason in PRESERVE_REASONS {
        let n = p
            .preserved
            .iter()
            .filter(|w| preserve_reason(w) == *reason)
            .count();
        if n > 0 {
            attributes.insert(format!("loom.reaper.preserved.{reason}"), n.to_string());
        }
    }
    crate::telemetry::trace::provenance::stamp(&mut attributes);
    SpanRecord {
        context,
        parent_span_id: None,
        name,
        started_at: at,
        ended_at: at,
        status: if p.failed == 0 {
            SpanStatus::Ok
        } else {
            SpanStatus::Error
        },
        attributes,
        events: Vec::new(),
        links: Vec::new(),
    }
}

/// Export one pass through the daemon's ops sink. Never fails; nothing is
/// built without a sink.
pub fn publish(repo_root: &Path, p: &Pass<'_>) {
    if super::spans_exported() {
        super::emit_span(pass_span(repo_root, p, Utc::now()));
    }
}

/// One item a seat pass removed (#14889): the volume-relative path, the
/// worktree's branch and full pre-removal tip, or the scratch entry's byte
/// count — what a wrong removal leaves behind for an operator to find.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removal<'a> {
    /// `worktree`, `scratch`, `target`, `pytest`, `tree`, or `clone`.
    pub kind: &'a str,
    /// The item's path relative to the seat volume, never a host path.
    pub path: &'a str,
    /// The removed worktree's branch (worktree removals only).
    pub branch: Option<&'a str>,
    /// The removed worktree's full pre-removal tip SHA (worktrees only).
    pub tip: Option<&'a str>,
    /// The bytes the removal freed.
    pub bytes: Option<u64>,
}

/// The span for one removal `r` over `repo_root` (the seat pseudo-root),
/// at `at`: its own root like a `reaper.pass`, one per removed item.
#[must_use]
pub fn removal_span(repo_root: &Path, r: &Removal<'_>, at: DateTime<Utc>) -> SpanRecord {
    removal_span_for(repo_root, "seat", r, at)
}

pub(crate) fn removal_span_for(
    repo_root: &Path,
    class: &str,
    r: &Removal<'_>,
    at: DateTime<Utc>,
) -> SpanRecord {
    let name = SpanName::ReaperRemoval;
    let repo = repo_name(repo_root);
    let instant = crate::telemetry::trace::instant(at);
    let pid = std::process::id().to_string();
    let context = TraceContext::derived(
        name.as_str(),
        &[
            repo.as_str(),
            r.kind,
            r.path,
            instant.as_str(),
            pid.as_str(),
        ],
    );
    let mut attributes = TraceAttributes::new();
    attributes.insert("loom.repo".into(), repo);
    attributes.insert("loom.reaper.class".into(), class.into());
    attributes.insert("loom.reaper.removal.kind".into(), r.kind.to_string());
    attributes.insert("loom.reaper.removal.path".into(), r.path.to_string());
    // Keep a readable base name when the raw path is long or contains controls.
    // The host logs this span's trace ID even when the escaped name is too long.
    if let Some(base) = Path::new(r.path)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
    {
        attributes.insert("loom.reaper.removal.name".into(), base.escape_debug().to_string());
    }
    if let Some(branch) = r.branch {
        attributes.insert("loom.reaper.removal.branch".into(), branch.to_string());
    }
    if let Some(tip) = r.tip {
        attributes.insert("loom.reaper.removal.tip".into(), tip.to_string());
    }
    if let Some(bytes) = r.bytes {
        attributes.insert("loom.reaper.removal.bytes".into(), bytes.to_string());
    }
    crate::telemetry::trace::provenance::stamp(&mut attributes);
    SpanRecord {
        context,
        parent_span_id: None,
        name,
        started_at: at,
        ended_at: at,
        status: SpanStatus::Ok,
        attributes,
        events: Vec::new(),
        links: Vec::new(),
    }
}

/// Return the emitted span's trace ID so the host can name it in the audit log.
pub fn publish_removal(repo_root: &Path, r: &Removal<'_>) -> Option<TraceId> {
    if !super::spans_exported() {
        return None;
    }
    let span = removal_span(repo_root, r, Utc::now());
    let trace_id = span.context.trace_id.clone();
    super::emit_span(span);
    Some(trace_id)
}

/// One seat's attempt in a private-workspace seat-reclaim walk (#17217), as
/// its `loom.seat_reclaim` span reports it — for a seat the walk reached and
/// for one it skipped alike, since a walk that skipped every seat freed
/// nothing and used to leave no trace outside the host log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeatAttempt<'a> {
    /// The seat's account name, never a host path (account names are
    /// validated to `[A-Za-z0-9._-]`).
    pub account: &'a str,
    /// The completion line's per-seat class: `reclaimed` (the in-container
    /// verb ran to a usable report, whether or not it freed anything), a
    /// fixed `skip(<class>)` (`skip(image)`, `skip(busy)`, `skip(stopped)`,
    /// `skip(not-idle)`, `skip(recent)`), `abandoned` (a job admission's
    /// maintenance turn ended at its window, #17486), or `error`. Never the
    /// skip's free-text reason.
    pub outcome: &'a str,
    /// For an `error` outcome, the step that failed the seat as a fixed
    /// token (`containment`, `container-identity`, …; #17485): the bounded
    /// reason an operator can act on and an alert can group by, in place of
    /// the free-text reason, which names host paths and never exports.
    /// `None` for every other outcome.
    pub error: Option<&'a str>,
    /// The session image reference the container runs (`Config.Image`) — the
    /// in-container verb's version proxy, since a stock release image is
    /// tagged with the `loom-daemon` version it ships. Absent when the walk
    /// never inspected the container.
    pub image: Option<&'a str>,
    /// Bytes the attempt freed; `0` for a skipped seat.
    pub bytes: u64,
    /// Step-scratch entries the attempt removed; `0` for a skipped seat.
    pub scratch_removed: usize,
    /// Linked worktrees the attempt removed; `0` for a skipped seat.
    pub worktrees_removed: usize,
    /// Idle clone working trees the attempt evicted; `0` for a skipped seat.
    pub trees_removed: usize,
    /// Idle clones the attempt removed whole; `0` for a skipped seat.
    pub clones_removed: usize,
    /// How long the attempt took, skip or run.
    pub elapsed: std::time::Duration,
    /// The walk reached no seat and at least one skip needs an operator:
    /// `(such seats, seats in the walk)`. Every seat span of such a walk is
    /// an error, so one alert rule matches a host whose reclaim is not
    /// running at all; a walk where any seat ran, or whose skips were all
    /// benign, emits `ok` spans.
    pub walk_unreachable: Option<(usize, usize)>,
    /// What took the attempt ([`SEAT_TRIGGER_WALK`] or
    /// [`SEAT_TRIGGER_ADMISSION`], #17486): a periodic walk's seat span, or
    /// the maintenance turn a job admission gave its seat before beginning
    /// the job.
    pub trigger: &'a str,
}

/// `loom.seat_reclaim.trigger` of a seat span the periodic walk exports.
pub const SEAT_TRIGGER_WALK: &str = "walk";

/// `loom.seat_reclaim.trigger` of a seat span a job admission's maintenance
/// turn exports (#17486).
pub const SEAT_TRIGGER_ADMISSION: &str = "admission";

/// The span for one seat attempt `s` on `host`, at `at`: an instant, its own
/// root, keyed like every derived ID on the facts that name it.
#[must_use]
pub fn seat_reclaim_span(s: &SeatAttempt<'_>, host: &str, at: DateTime<Utc>) -> SpanRecord {
    let name = SpanName::SeatReclaim;
    let instant = crate::telemetry::trace::instant(at);
    let pid = std::process::id().to_string();
    let context = TraceContext::derived(
        name.as_str(),
        &[host, s.account, s.outcome, instant.as_str(), pid.as_str()],
    );
    let mut attributes = TraceAttributes::new();
    attributes.insert("loom.seat_reclaim.seat".into(), s.account.to_string());
    attributes.insert("loom.seat_reclaim.host".into(), host.to_string());
    attributes.insert("loom.seat_reclaim.outcome".into(), s.outcome.to_string());
    attributes.insert("loom.seat_reclaim.trigger".into(), s.trigger.to_string());
    // #17485: the reason an `error` seat carries, in every walk — only a
    // walk that reached no seat says so in its status, so a seat that failed
    // beside one that ran used to be `error` with nothing else.
    if let Some(error) = s.error {
        attributes.insert("loom.seat_reclaim.error".into(), error.to_owned());
    }
    if let Some(image) = s.image {
        attributes.insert("loom.seat_reclaim.image".into(), image.to_string());
    }
    attributes.insert("loom.seat_reclaim.bytes".into(), s.bytes.to_string());
    attributes.insert("loom.seat_reclaim.scratch_removed".into(), s.scratch_removed.to_string());
    attributes
        .insert("loom.seat_reclaim.worktrees_removed".into(), s.worktrees_removed.to_string());
    attributes.insert("loom.seat_reclaim.trees_removed".into(), s.trees_removed.to_string());
    attributes.insert("loom.seat_reclaim.clones_removed".into(), s.clones_removed.to_string());
    attributes.insert("loom.seat_reclaim.duration_ms".into(), s.elapsed.as_millis().to_string());
    let status = if let Some((unreachable, seats)) = s.walk_unreachable {
        // A fixed template plus the two counts: never a skip's wording.
        attributes.insert(
            STATUS_MESSAGE.to_owned(),
            format!(
                "seat reclaim reached no seat: {unreachable} of {seats} seat(s) skipped, at \
                 least one for a reason an operator must act on"
            ),
        );
        SpanStatus::Error
    } else {
        SpanStatus::Ok
    };
    crate::telemetry::trace::provenance::stamp(&mut attributes);
    SpanRecord {
        context,
        parent_span_id: None,
        name,
        started_at: at,
        ended_at: at,
        status,
        attributes,
        events: Vec::new(),
        links: Vec::new(),
    }
}

/// Export one walk's seat attempts through the daemon's ops sink: one span
/// per attempt, all under one report instant and this host's id, resolved
/// once. Never fails; nothing is built without a sink.
pub fn publish_seat_reclaim<'a>(seats: impl IntoIterator<Item = SeatAttempt<'a>>) {
    if !super::spans_exported() {
        return;
    }
    let host = crate::host_identity::host_identity();
    let at = Utc::now();
    for seat in seats {
        super::emit_span(seat_reclaim_span(&seat, &host, at));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-10-16T14:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn pass<'a>(preserved: Vec<&'a str>, failed: usize) -> Pass<'a> {
        Pass {
            class: "issue",
            phase: PHASE_REAP,
            scanned: 7,
            removed: 2,
            failed,
            preserved,
            bytes: 4096,
            backed_up: 0,
            backup_refs: Vec::new(),
            incomplete: false,
        }
    }

    #[test]
    fn every_wording_the_reaper_writes_maps_to_a_fixed_category() {
        for (wording, want) in [
            ("grace period not passed (30s remaining)", "grace"),
            ("PR closed without merge, grace period not passed (9s remaining)", "grace"),
            ("no PR found for closed issue, grace period not passed (9s remaining)", "grace"),
            ("uncommitted changes", "uncommitted"),
            (
                "uncommitted changes (quarantine-stash failed or nothing to stash)",
                "uncommitted",
            ),
            ("editable pip install(s): foo", "editable_install"),
            ("no .loom-managed sentinel (user-provisioned)", "unmanaged"),
            ("private workspace ownership; host worktree is unrelated", "private_workspace"),
            ("PR still open", "pr_open"),
            ("PR status unknown", "pr_unknown"),
            ("issue is OPEN", "issue_open"),
            (
                "remote backup failed: push of refs/loom/backup/issue-1/feature/issue-1/x to \
                 origin failed: git push exited with exit status: 128: fatal: unable to access",
                "backup_failed",
            ),
            ("something nobody categorised", "other"),
            // #14678: the in-volume seat pass's preserve wordings, so the
            // seat spans land in the same fixed categories.
            ("uncommitted changes in worktree", "uncommitted"),
            ("unpushed commits on HEAD", "not_merged"),
            ("PR closed without merging (not merged)", "not_merged"),
            ("no merged PR for the branch at this tip", "not_merged"),
            // #17485: a Loom-managed detached checkout whose PR is not
            // merged at the checked-out commit.
            ("no merged PR at this commit", "not_merged"),
            ("merged PR grace period not passed", "grace"),
            ("worktree locked (in use)", "in_use"),
            // #17893: a checkout at an earlier commit of its merged PR,
            // kept because Git could not place it in the PR's history.
            ("commit not in the merged PR's history", "not_merged"),
            ("PR status unknown (merged PR head commit missing from the clone)", "pr_unknown"),
            ("PR status unknown (merged PR history check inconclusive)", "pr_unknown"),
            ("PR status unknown (unusable merged PR head commit)", "pr_unknown"),
        ] {
            assert_eq!(preserve_reason(wording), want, "{wording}");
            assert!(PRESERVE_REASONS.contains(&preserve_reason(wording)));
        }
    }

    /// #14678: a seat pass's span names the seat (never a host path) and
    /// carries the seat class beside the workspace classes.
    #[test]
    fn a_seat_pass_span_names_the_seat_and_its_class() {
        let p = Pass {
            class: "seat",
            phase: PHASE_REAP,
            scanned: 6,
            removed: 1,
            failed: 0,
            preserved: vec![
                "uncommitted changes in worktree",
                "unpushed commits on HEAD",
                "PR still open",
                "PR closed without merging (not merged)",
                "merged PR grace period not passed",
            ],
            bytes: 2048,
            backed_up: 0,
            backup_refs: Vec::new(),
            incomplete: false,
        };
        let span = pass_span(Path::new("/private-workspace-seats/agent-1"), &p, at());
        assert!(span.validate().is_ok());
        let bounded = span.clone().bounded();
        for (key, want) in [
            ("loom.repo", "agent-1"),
            ("loom.reaper.class", "seat"),
            ("loom.reaper.preserved.uncommitted", "1"),
            ("loom.reaper.preserved.not_merged", "2"),
            ("loom.reaper.preserved.pr_open", "1"),
            ("loom.reaper.preserved.grace", "1"),
        ] {
            assert_eq!(bounded.attributes.get(key).map(String::as_str), Some(want), "{key}");
        }
        assert!(!span
            .attributes
            .values()
            .any(|v| v.contains("/private-workspace-seats")));
    }

    #[test]
    fn the_span_carries_counts_reasons_bytes_and_provenance() {
        let preserved = vec!["PR still open", "PR still open", "uncommitted changes"];
        let span = pass_span(Path::new("/srv/Work/Loom"), &pass(preserved, 0), at());
        assert_eq!(span.name.as_str(), "reaper.pass");
        assert_eq!(span.status, SpanStatus::Ok);
        assert!(span.parent_span_id.is_none());
        assert!(span.validate().is_ok());
        let bounded = span.clone().bounded();
        for (key, want) in [
            ("loom.repo", "loom"),
            ("loom.reaper.class", "issue"),
            ("loom.reaper.phase", "reap"),
            ("loom.reaper.scanned", "7"),
            ("loom.reaper.removed", "2"),
            ("loom.reaper.failed", "0"),
            ("loom.reaper.preserved", "3"),
            ("loom.reaper.bytes", "4096"),
            ("loom.reaper.preserved.pr_open", "2"),
            ("loom.reaper.preserved.uncommitted", "1"),
        ] {
            assert_eq!(bounded.attributes.get(key).map(String::as_str), Some(want), "{key}");
            // `loom.repo` is admitted by `bounded_attributes` itself.
            assert!(
                key == "loom.repo" || crate::telemetry::ops::OPS_SPAN_ATTRIBUTE_KEYS.contains(&key),
                "{key}"
            );
        }
        assert!(!bounded
            .attributes
            .contains_key("loom.reaper.preserved.grace"));
        assert!(
            span.attributes
                .contains_key(crate::telemetry::trace::provenance::DAEMON_VERSION)
                && span
                    .attributes
                    .contains_key(crate::telemetry::trace::provenance::DAEMON_REVISION),
            "version and full SHA"
        );
        assert!(!span.attributes.values().any(|v| v.contains("/srv")), "no path");
        assert_eq!(
            span.context,
            pass_span(Path::new("/srv/Work/Loom"), &pass(vec![], 0), at()).context,
            "deterministic"
        );
    }

    #[test]
    fn backups_are_counted_and_their_refs_carried_as_the_restore_handle() {
        let refs = [
            "refs/loom/backup/issue-12/feature/issue-12/20261020T120000Z",
            "refs/loom/backup/pr-7/detached/20261020T120001Z",
        ];
        let p = Pass {
            backed_up: 2,
            backup_refs: refs.to_vec(),
            ..pass(vec![], 0)
        };
        let span = pass_span(Path::new("/r/x"), &p, at());
        assert!(span.validate().is_ok());
        let bounded = span.bounded();
        assert_eq!(bounded.attributes["loom.reaper.backed_up"], "2");
        assert_eq!(bounded.attributes["loom.reaper.backup_refs"], refs.join(" "));
        for key in ["loom.reaper.backed_up", "loom.reaper.backup_refs"] {
            assert!(crate::telemetry::ops::OPS_SPAN_ATTRIBUTE_KEYS.contains(&key), "{key}");
        }
        // Nothing backed up: the count is 0 and the refs attribute is absent.
        let none = pass_span(Path::new("/r/x"), &pass(vec![], 0), at()).bounded();
        assert_eq!(none.attributes["loom.reaper.backed_up"], "0");
        assert!(!none.attributes.contains_key("loom.reaper.backup_refs"));
    }

    #[test]
    fn a_failed_removal_marks_the_span_an_error() {
        let span = pass_span(Path::new("/r/x"), &pass(vec![], 1), at());
        assert_eq!(span.status, SpanStatus::Error);
    }

    /// #17485: a pass whose inspection stopped early says so on its span —
    /// an operator reading a checkout's absence from every count needs to
    /// know whether the pass ever judged it — and one that ran to the end
    /// carries nothing. The status stays the removals' own verdict.
    #[test]
    fn an_incomplete_pass_says_so_without_becoming_an_error() {
        let stopped = Pass {
            incomplete: true,
            ..pass(vec![], 0)
        };
        let span = pass_span(Path::new("/r/x"), &stopped, at());
        assert!(span.validate().is_ok());
        assert_eq!(span.status, SpanStatus::Ok, "no removal failed");
        let bounded = span.bounded();
        assert_eq!(
            bounded
                .attributes
                .get("loom.reaper.inspection_incomplete")
                .map(String::as_str),
            Some("true")
        );
        assert!(crate::telemetry::ops::OPS_SPAN_ATTRIBUTE_KEYS
            .contains(&"loom.reaper.inspection_incomplete"));
        let complete = pass_span(Path::new("/r/x"), &pass(vec![], 0), at());
        assert!(!complete
            .attributes
            .contains_key("loom.reaper.inspection_incomplete"));
    }

    #[test]
    fn publish_goes_to_the_ops_sink_when_one_is_registered() {
        let ((), captured) = super::super::capture::capture(|| {
            publish(Path::new("/r/x"), &pass(vec![], 0));
        });
        assert_eq!(captured.spans.len(), 1);
        assert_eq!(captured.spans[0].name.as_str(), "reaper.pass");
    }

    /// #14889: the removal span — one per item a seat pass removed.
    #[test]
    fn a_removal_span_names_the_seat_item_branch_and_tip() {
        let tip = "a".repeat(40);
        let r = Removal {
            kind: "worktree",
            path: "repo/.loom/worktrees/issue-9",
            branch: Some("feature/issue-9"),
            tip: Some(tip.as_str()),
            bytes: Some(4096),
        };
        let span = removal_span(Path::new("/private-workspace-seats/agent-1"), &r, at());
        assert_eq!(span.name.as_str(), "reaper.removal");
        assert_eq!(span.status, SpanStatus::Ok);
        assert!(span.parent_span_id.is_none());
        assert!(span.validate().is_ok());
        let bounded = span.clone().bounded();
        for (key, want) in [
            ("loom.repo", "agent-1"),
            ("loom.reaper.class", "seat"),
            ("loom.reaper.removal.kind", "worktree"),
            ("loom.reaper.removal.path", "repo/.loom/worktrees/issue-9"),
            ("loom.reaper.removal.name", "issue-9"),
            ("loom.reaper.removal.branch", "feature/issue-9"),
            ("loom.reaper.removal.tip", tip.as_str()),
            ("loom.reaper.removal.bytes", "4096"),
        ] {
            assert_eq!(bounded.attributes.get(key).map(String::as_str), Some(want), "{key}");
            assert!(
                key == "loom.repo" || crate::telemetry::ops::OPS_SPAN_ATTRIBUTE_KEYS.contains(&key),
                "{key}"
            );
        }
        assert!(!span
            .attributes
            .values()
            .any(|v| v.contains("/private-workspace-seats")));
        assert_eq!(
            span.context,
            removal_span(Path::new("/private-workspace-seats/agent-1"), &r, at()).context,
            "deterministic"
        );
        // A scratch item carries name and bytes only.
        let scratch = Removal {
            kind: "scratch",
            path: "cache/sta-6421",
            branch: None,
            tip: None,
            bytes: Some(4),
        };
        let bounded = removal_span(Path::new("/r/agent-1"), &scratch, at()).bounded();
        assert_eq!(bounded.attributes["loom.reaper.removal.name"], "sta-6421");
        assert_eq!(bounded.attributes["loom.reaper.removal.bytes"], "4");
        assert!(!bounded
            .attributes
            .contains_key("loom.reaper.removal.branch"));
    }

    /// #14889: an over-long path is dropped by the export bound, but the
    /// base name keeps the span correlatable with the item's local log line.
    #[test]
    fn an_over_long_path_keeps_a_bounded_correlation_name() {
        let long = format!("repo/.loom/worktrees/issue-9/{}", vec!["branch-xyz"; 24].join("/"));
        assert!(long.len() > 256);
        let tip = "b".repeat(40);
        let r = Removal {
            kind: "worktree",
            path: &long,
            branch: Some("feature/issue-9"),
            tip: Some(tip.as_str()),
            bytes: Some(4096),
        };
        let bounded = removal_span(Path::new("/r/agent-1"), &r, at()).bounded();
        assert!(!bounded.attributes.contains_key("loom.reaper.removal.path"));
        assert_eq!(bounded.attributes["loom.reaper.removal.name"], "branch-xyz");
        assert_eq!(bounded.attributes["loom.reaper.removal.tip"], tip);
    }

    #[test]
    fn removal_publish_goes_to_the_ops_sink_when_one_is_registered() {
        let r = Removal {
            kind: "scratch",
            path: "cache/sta-6421",
            branch: None,
            tip: None,
            bytes: Some(4),
        };
        let (trace_id, captured) =
            super::super::capture::capture(|| publish_removal(Path::new("/r/agent-1"), &r));
        assert_eq!(captured.spans.len(), 1);
        assert_eq!(trace_id.as_ref(), Some(&captured.spans[0].context.trace_id));
        assert_eq!(captured.spans[0].name.as_str(), "reaper.removal");
    }

    /// #17217: a helper with every field set, so each test varies only what
    /// it is about.
    fn attempt<'a>(account: &'a str, outcome: &'a str) -> SeatAttempt<'a> {
        SeatAttempt {
            account,
            outcome,
            error: None,
            image: Some("ghcr.io/2amlogic/loom-worker-session:0.20.101"),
            bytes: 4096,
            scratch_removed: 2,
            worktrees_removed: 1,
            trees_removed: 3,
            clones_removed: 4,
            elapsed: std::time::Duration::from_millis(1400),
            walk_unreachable: None,
            trigger: SEAT_TRIGGER_WALK,
        }
    }

    /// #17217 AC: one span per seat of `{ran, skip(image), skip(busy)}`,
    /// each naming the seat, the host, the image, the outcome, the bytes, the
    /// four counts and the wall time, and every key surviving the export bound.
    #[test]
    fn one_seat_reclaim_span_per_seat_ran_or_skipped() {
        let seats = [
            attempt("agent-1", "reclaimed"),
            attempt("agent-2", "skip(image)"),
            attempt("agent-3", "skip(busy)"),
        ];
        let mut trace_ids = Vec::new();
        for s in &seats {
            let span = seat_reclaim_span(s, "loom-crew-3", at());
            assert_eq!(span.name.as_str(), "loom.seat_reclaim");
            assert_eq!(span.status, SpanStatus::Ok, "{s:?}");
            assert!(span.parent_span_id.is_none(), "its own root");
            assert_eq!(span.started_at, span.ended_at, "an instant");
            assert!(span.validate().is_ok());
            let bounded = span.clone().bounded();
            for (key, want) in [
                ("loom.seat_reclaim.seat", s.account),
                ("loom.seat_reclaim.host", "loom-crew-3"),
                ("loom.seat_reclaim.outcome", s.outcome),
                ("loom.seat_reclaim.image", "ghcr.io/2amlogic/loom-worker-session:0.20.101"),
                ("loom.seat_reclaim.bytes", "4096"),
                ("loom.seat_reclaim.scratch_removed", "2"),
                ("loom.seat_reclaim.worktrees_removed", "1"),
                ("loom.seat_reclaim.trees_removed", "3"),
                ("loom.seat_reclaim.clones_removed", "4"),
                ("loom.seat_reclaim.duration_ms", "1400"),
            ] {
                assert_eq!(bounded.attributes.get(key).map(String::as_str), Some(want), "{key}");
                assert!(
                    crate::telemetry::ops::OPS_SPAN_ATTRIBUTE_KEYS.contains(&key),
                    "{key} is not exportable"
                );
            }
            assert!(!bounded.attributes.contains_key(STATUS_MESSAGE));
            assert!(
                span.attributes
                    .contains_key(crate::telemetry::trace::provenance::DAEMON_VERSION)
                    && span
                        .attributes
                        .contains_key(crate::telemetry::trace::provenance::DAEMON_REVISION),
                "the host daemon's version and full SHA"
            );
            // The builder takes no path at all: the seat is its account name.
            assert!(
                !span
                    .attributes
                    .values()
                    .any(|v| v.contains("/private-workspace-seats") || v.contains("/origin")),
                "no path: {:?}",
                span.attributes
            );
            assert_eq!(
                span.context,
                seat_reclaim_span(s, "loom-crew-3", at()).context,
                "deterministic"
            );
            trace_ids.push(span.context.trace_id.as_str().to_owned());
        }
        assert_eq!(
            trace_ids
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            seats.len(),
            "one walk's seats are one span each, never one deduplicated span"
        );
    }

    /// #17217 AC: a skipped seat has no bytes or counts, and the span says
    /// so with zeros rather than dropping the attributes.
    #[test]
    fn a_seat_never_inspected_carries_zeros_and_no_image() {
        let s = SeatAttempt {
            image: None,
            bytes: 0,
            scratch_removed: 0,
            worktrees_removed: 0,
            trees_removed: 0,
            clones_removed: 0,
            elapsed: std::time::Duration::from_millis(12),
            ..attempt("agent-1", "skip(busy)")
        };
        let bounded = seat_reclaim_span(&s, "h", at()).bounded();
        for key in [
            "loom.seat_reclaim.bytes",
            "loom.seat_reclaim.scratch_removed",
            "loom.seat_reclaim.worktrees_removed",
            "loom.seat_reclaim.trees_removed",
            "loom.seat_reclaim.clones_removed",
        ] {
            assert_eq!(bounded.attributes.get(key).map(String::as_str), Some("0"), "{key}");
        }
        assert_eq!(bounded.attributes["loom.seat_reclaim.duration_ms"], "12");
        // Unknown is absent, never a placeholder.
        assert!(!bounded.attributes.contains_key("loom.seat_reclaim.image"));
    }

    /// #17217 AC: a walk that reached no seat, with at least one skip an
    /// operator must act on, marks every one of its seat spans an error with
    /// a fixed status message; a walk where a seat ran, or whose skips were
    /// all benign, marks none.
    #[test]
    fn a_walk_that_reached_no_seat_marks_its_seat_spans_as_errors() {
        for outcome in ["skip(image)", "skip(busy)", "error"] {
            let s = SeatAttempt {
                walk_unreachable: Some((12, 13)),
                ..attempt("agent-1", outcome)
            };
            let span = seat_reclaim_span(&s, "h", at());
            assert_eq!(span.status, SpanStatus::Error, "{outcome}");
            let bounded = span.bounded();
            assert_eq!(
                bounded.attributes.get(STATUS_MESSAGE).map(String::as_str),
                Some(
                    "seat reclaim reached no seat: 12 of 13 seat(s) skipped, at least one for a \
                     reason an operator must act on"
                ),
                "{outcome}"
            );
        }
        for outcome in [
            "reclaimed",
            "skip(image)",
            "skip(busy)",
            "skip(stopped)",
            "skip(not-idle)",
        ] {
            let span = seat_reclaim_span(&attempt("agent-1", outcome), "h", at());
            assert_eq!(span.status, SpanStatus::Ok, "{outcome}");
            assert!(!span.attributes.contains_key(STATUS_MESSAGE), "{outcome}");
        }
    }

    /// #17485: an `error` seat carries the step that failed it as a fixed
    /// token — whatever the walk's severity, since only a walk that reached
    /// no seat says anything in its status — and no other outcome carries
    /// one. Two causes stay distinguishable; every key survives the bound.
    #[test]
    fn an_error_seat_carries_the_step_that_failed_it() {
        for (class, walk_unreachable) in [
            ("containment", None),
            ("containment", Some((12, 13))),
            ("container-identity", None),
        ] {
            let s = SeatAttempt {
                error: Some(class),
                walk_unreachable,
                ..attempt("agent-1", "error")
            };
            let span = seat_reclaim_span(&s, "h", at());
            assert!(span.validate().is_ok());
            assert_eq!(
                span.status,
                if walk_unreachable.is_some() {
                    SpanStatus::Error
                } else {
                    SpanStatus::Ok
                },
                "the walk's severity is the walk's own"
            );
            let bounded = span.bounded();
            assert_eq!(
                bounded
                    .attributes
                    .get("loom.seat_reclaim.error")
                    .map(String::as_str),
                Some(class)
            );
            assert_eq!(bounded.attributes["loom.seat_reclaim.outcome"], "error");
        }
        assert!(crate::telemetry::ops::OPS_SPAN_ATTRIBUTE_KEYS.contains(&"loom.seat_reclaim.error"));
        // Any other outcome: the attribute is absent, never a placeholder.
        for outcome in [
            "reclaimed",
            "error",
            "skip(image)",
            "skip(busy)",
            "skip(stopped)",
            "skip(not-idle)",
        ] {
            let span = seat_reclaim_span(&attempt("agent-1", outcome), "h", at());
            assert!(!span.attributes.contains_key("loom.seat_reclaim.error"), "{outcome}");
        }
    }

    #[test]
    fn seat_reclaim_publish_goes_to_the_ops_sink_when_one_is_registered() {
        let seats = [
            attempt("agent-7", "skip(image)"),
            attempt("agent-8", "reclaimed"),
        ];
        let ((), captured) =
            super::super::capture::capture(|| publish_seat_reclaim(seats.iter().cloned()));
        assert_eq!(captured.spans.len(), 2, "one per seat attempt");
        for (span, s) in captured.spans.iter().zip(&seats) {
            assert_eq!(span.name.as_str(), "loom.seat_reclaim");
            assert_eq!(span.attributes["loom.seat_reclaim.seat"], s.account);
            assert_eq!(span.attributes["loom.seat_reclaim.outcome"], s.outcome);
            assert_eq!(
                span.attributes["loom.seat_reclaim.host"],
                crate::host_identity::host_identity()
            );
        }
        assert_eq!(
            captured.spans[0].started_at, captured.spans[1].started_at,
            "one walk, one report instant"
        );
        assert_ne!(
            captured.spans[0].context.trace_id, captured.spans[1].context.trace_id,
            "and still one trace per seat"
        );
    }

    /// #17486: every seat span says what took it — a walk, or the maintenance
    /// turn a job admission gave its seat — and the trigger is kept when the
    /// span is bounded, as the walk's own outcome is.
    #[test]
    fn a_seat_span_says_what_took_it() {
        let walk = seat_reclaim_span(&attempt("agent-1", "reclaimed"), "h", at());
        assert_eq!(walk.attributes["loom.seat_reclaim.trigger"], SEAT_TRIGGER_WALK);

        let s = SeatAttempt {
            trigger: SEAT_TRIGGER_ADMISSION,
            ..attempt("agent-1", "abandoned")
        };
        let turn = seat_reclaim_span(&s, "h", at()).bounded();
        assert_eq!(turn.attributes["loom.seat_reclaim.trigger"], SEAT_TRIGGER_ADMISSION);
        assert_eq!(turn.attributes["loom.seat_reclaim.outcome"], "abandoned");
        assert!(
            crate::telemetry::ops::OPS_SPAN_ATTRIBUTE_KEYS.contains(&"loom.seat_reclaim.trigger")
        );
    }
}
