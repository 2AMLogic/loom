//! Verdict-time gate and label transition behind `post-verdict.sh` (#10581).
//!
//! Two Judges reviewed PR #10578 at the same head six minutes apart and posted
//! opposite verdicts. The later one approved a tree whose CI was red and which
//! still carried `loom:changes-requested` and `loom:ci-failure`, because the
//! verdict comment and the label transition were decoupled: the script posted
//! the comment, and each call site in `judge.md` chained its own `gh pr edit`,
//! none of which removed the opposite verdict label. PR #10605 showed the
//! reverse: an approval comment whose label edit never ran.
//!
//! This module is the logic; `post-verdict.sh` only calls it:
//!
//! - [`decide`] — before posting. Refuses an approval over a `changes-requested`
//!   marker at the same head (unless an explicit overrule rationale is given),
//!   refuses an approval while `loom:ci-failure` is on the PR, and dedupes a
//!   second identical verdict at the same head inside a short window (two
//!   concurrent Judges). Unread state never passes an approval.
//! - [`transition`] / [`label_problems`] — after posting. One verdict label,
//!   never both: the add happens first, then the removals, then a re-read
//!   verifies the result, so a failure is loud instead of a verdict with no
//!   label.
//!
//! - [`reconcile`] — after posting and labelling. The per-PR lock is host-local,
//!   so two hosts can both pass the gate read before either writes. Each caller
//!   re-reads the forge after its write and compares the opposite-verdict marker
//!   count to what its gate saw; changes-requested deterministically wins, so
//!   every interleaving converges on the same outcome. A re-read that
//!   **succeeds** without listing the caller's own comment is neither a failed
//!   read nor a stable one: it is the forge's read-after-write lag (#15992),
//!   answered as [`Reconciled::OwnNotVisible`] and re-read with a bounded
//!   backoff by [`reconcile_until_visible`] before it is reported. A lag that
//!   clears inside that backoff would otherwise look exactly like a first-read
//!   listing, so the number of reads it took is rendered as a ` listed-after=N`
//!   suffix on the quiet answers ([`Reconciled::render_after_reads`], #16004).
//!
//! - [`stale_read`] — before every approval (#12614, #12714). A trusted human
//!   comment on the PR or a linked issue newer than the review's start, a
//!   human edit of a linked issue's body after it, or a body that no longer
//!   hashes to the one the Judge reviewed, means the approval would be against
//!   a stale read of the spec (PR #12512 / issue #12509: the operator rescoped
//!   the issue mid-review and the Judge approved the old design anyway). The
//!   start is the dispatch epoch ([`dispatch_epoch`]) or the PR's judge lease
//!   ([`lease_start`]), never later than the agent's `--review-started`
//!   ([`resolve_start`]); an approval with no resolvable start is refused.
//!   A linked issue may sit in another repository (`Part of OWNER/REPO#N`,
//!   [`IssueRef`], #16539): it is read there and named so in a refusal.
//!
//! - [`independent`] — the runtime record on each verdict comment and the
//!   two-runtime proof a protected merge consumes (#16709). A same-head
//!   approval can add independent review evidence. For a dispatched Judge on
//!   a waiting protected hold, [`decide`] compares counted runtimes.
//!   [`reconcile`] retains a racing bound approval when that hold needs its evidence.
//!
//! The exact-head CI read (#10485) is deliberately NOT here: that gate reads
//! check runs through `forge wait-checks`. This one only reads what the forge
//! already says about the PR (comments and labels).

use std::time::Duration;

use chrono::{DateTime, Utc};
use pulldown_cmark::{Event, Parser, Tag};
use serde_json::Value;

use crate::claim_reconciliation::VerdictKind;
use crate::worktree_ops::gh::LinkageKind;

pub mod independent;

/// How long a same-head, same-verdict marker counts as "another Judge's
/// verdict is still landing" rather than history (`--window-secs`).
pub const DEFAULT_WINDOW_SECS: i64 = 600;

/// Minimum length of an `--overrules-prior` rationale, matching
/// `--reviews-reconciled` (#7647): a sentence, not a token.
pub const OVERRULE_MIN_CHARS: usize = 40;

/// The companion label that means "CI was red when someone last looked".
pub const CI_FAILURE_LABEL: &str = "loom:ci-failure";

/// Exit code for a refusal.
pub const EXIT_REFUSE: i32 = 3;

/// Exit code for a dedupe (do not post, still apply the labels).
pub const EXIT_DEDUPE: i32 = 10;

/// The first token of every gate answer, so a caller accepts only a positive
/// signal (an old binary or a crash prints something else).
pub const GATE_SENTINEL: &str = "LOOM-VERDICT-GATE";

/// The first token of a successful label transition.
pub const LABELS_SENTINEL: &str = "LOOM-VERDICT-LABELS";

/// The first token of a reconcile answer.
pub const RECONCILE_SENTINEL: &str = "LOOM-VERDICT-RECONCILE";

/// Exit code for a reconcile that found the caller's approval superseded.
pub const EXIT_SUPERSEDED: i32 = 11;

/// Exit code for a reconcile that found this caller's verdict a concurrent
/// duplicate of an earlier identical one (its own comment is to be withdrawn).
pub const EXIT_DUPLICATE: i32 = 12;

/// How many times a reconcile reads the forge while the caller's own verdict
/// comment is posted but not yet listed, the first read included (#15992).
pub const OWN_VISIBILITY_ATTEMPTS: u32 = 6;

/// The pause before each further read in that case. Long enough to outlast
/// the forge's read-after-write lag (on PR #14046 a listing read 45 s after
/// the post still lacked both just-posted verdicts; they showed up within
/// ~105 s), short enough that the caller learns the answer soon after.
pub const OWN_VISIBILITY_BACKOFF: Duration = Duration::from_secs(20);

/// Hard cap on the total added wait those re-reads may cost a caller: the
/// backoff times the re-reads, in the style of
/// [`crate::forge_retry::MAX_ADDED_WAIT`]. Spent only when the comment never
/// becomes visible; a read that lists it at once adds nothing.
pub const OWN_VISIBILITY_MAX_ADDED_WAIT: Duration =
    Duration::from_secs(OWN_VISIBILITY_BACKOFF.as_secs() * ((OWN_VISIBILITY_ATTEMPTS - 1) as u64));

/// A `<!-- loom:verdict-sha ... -->` marker read back from a comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriorMarker {
    /// The SHA the marker records.
    pub sha: String,
    /// The verdict it records.
    pub verdict: VerdictKind,
    /// When the carrying comment was created, if the listing said.
    pub created_at: Option<DateTime<Utc>>,
    /// The runtime the carrying comment's `loom:verdict-runtime` line records
    /// (#16709); `None` for a legacy or unattributed comment.
    pub runtime: Option<String>,
}

/// The gate's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Post the verdict.
    Proceed(String),
    /// The same verdict at the same head just landed: do not post a second
    /// comment, but do apply the labels (they may be what failed last time).
    Dedupe(String),
    /// Do not post anything.
    Refuse(String),
}

impl Decision {
    /// The one-line answer `post-verdict.sh` parses, and the exit code.
    #[must_use]
    pub fn render(&self) -> (String, i32) {
        match self {
            Self::Proceed(m) => (format!("{GATE_SENTINEL} PROCEED {m}"), 0),
            Self::Dedupe(m) => (format!("{GATE_SENTINEL} DEDUPE {m}"), EXIT_DEDUPE),
            Self::Refuse(m) => (format!("{GATE_SENTINEL} REFUSE {m}"), EXIT_REFUSE),
        }
    }
}

/// `approved` / `changes-requested` → the verdict kind.
#[must_use]
pub fn parse_verdict(token: &str) -> Option<VerdictKind> {
    match token {
        "approved" => Some(VerdictKind::Approved),
        "changes-requested" => Some(VerdictKind::ChangesRequested),
        _ => None,
    }
}

/// Two SHAs name the same commit when one is a prefix of the other (the
/// marker accepts 7-40 hex chars, like `verdict-staleness-guard.sh`).
#[must_use]
pub fn same_sha(a: &str, b: &str) -> bool {
    let (a, b) = (a.to_ascii_lowercase(), b.to_ascii_lowercase());
    a.len() >= 7 && b.len() >= 7 && (a.starts_with(&b) || b.starts_with(&a))
}

/// The newest marker recorded for `sha` among `records` (a comment listing,
/// oldest first, already filtered to trusted authors). Markers for other
/// SHAs are ignored: a verdict on another tree says nothing about this one.
#[must_use]
pub fn latest_marker_for(records: &[Value], sha: &str) -> Option<PriorMarker> {
    latest_marker_record_for(records, sha).map(|(marker, _)| marker)
}

pub(crate) fn latest_marker_record_for<'a>(
    records: &'a [Value],
    sha: &str,
) -> Option<(PriorMarker, &'a Value)> {
    latest_marker_record(records, sha, true)
}

fn latest_marker_record<'a>(
    records: &'a [Value],
    sha: &str,
    include_pending: bool,
) -> Option<(PriorMarker, &'a Value)> {
    let re = regex::Regex::new(
        r"<!-- loom:verdict-sha sha=([0-9a-f]{7,40}) verdict=(approved|changes-requested) -->",
    )
    .ok()?;
    let mut latest = None;
    for record in records {
        let Some(body) = record.get("body").and_then(Value::as_str) else {
            continue;
        };
        let created_at = ["created_at", "createdAt"]
            .iter()
            .find_map(|k| record.get(*k).and_then(Value::as_str))
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&Utc));
        for cap in re.captures_iter(body) {
            if same_sha(&cap[1], sha) {
                if let Some(verdict) = parse_verdict(&cap[2]) {
                    if !include_pending
                        && verdict == VerdictKind::Approved
                        && independent::approval_pending(body)
                    {
                        continue;
                    }
                    latest = Some((
                        PriorMarker {
                            sha: cap[1].to_string(),
                            verdict,
                            created_at,
                            runtime: independent::attribution(body).map(|a| a.runtime),
                        },
                        record,
                    ));
                }
            }
        }
    }
    latest
}

/// How many trusted markers for `sha` carry `verdict`. A count, not a
/// timestamp: it compares forge state to forge state, so host clock skew
/// cannot matter.
#[must_use]
pub fn count_markers(records: &[Value], sha: &str, verdict: VerdictKind) -> usize {
    let Ok(re) = regex::Regex::new(
        r"<!-- loom:verdict-sha sha=([0-9a-f]{7,40}) verdict=(approved|changes-requested) -->",
    ) else {
        return 0;
    };
    records
        .iter()
        .filter_map(|r| r.get("body").and_then(Value::as_str))
        .flat_map(|body| re.captures_iter(body))
        .filter(|cap| same_sha(&cap[1], sha) && parse_verdict(&cap[2]) == Some(verdict))
        .count()
}

/// Every `(comment id, verdict-marker count)` for `sha` and `verdict`: the ids
/// of the trusted comments carrying such a marker. Ids order comments across
/// hosts with no clock involved.
#[must_use]
pub fn marker_ids(records: &[Value], sha: &str, verdict: VerdictKind) -> Vec<u64> {
    let Ok(re) = regex::Regex::new(
        r"<!-- loom:verdict-sha sha=([0-9a-f]{7,40}) verdict=(approved|changes-requested) -->",
    ) else {
        return Vec::new();
    };
    records
        .iter()
        .filter(|r| {
            r.get("body").and_then(Value::as_str).is_some_and(|b| {
                re.captures_iter(b)
                    .any(|c| same_sha(&c[1], sha) && parse_verdict(&c[2]) == Some(verdict))
            })
        })
        .filter_map(|r| r.get("id").and_then(Value::as_u64))
        .collect()
}

/// The newest comment id among `marker_ids` (0 when there is none): what a
/// caller's gate read saw, so a later identical verdict is recognisably
/// concurrent.
#[must_use]
pub fn max_marker_id(records: &[Value], sha: &str, verdict: VerdictKind) -> u64 {
    marker_ids(records, sha, verdict)
        .into_iter()
        .max()
        .unwrap_or(0)
}

/// What a caller's post-write re-read concluded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reconciled {
    /// No rival verdict landed after the gate read.
    Stable,
    /// A rival changes-requested landed at the same head after the gate read
    /// and this caller approved: the approval loses (changes-requested is the
    /// safe side). The caller must post a superseding marker and flip labels.
    Superseded(String),
    /// This caller posted changes-requested and a rival approval landed after
    /// its gate read: changes-requested wins; re-assert its labels.
    Prevails(String),
    /// An identical verdict from another caller landed at the same head after
    /// this caller's gate read, with a lower comment id: it stands, and this
    /// caller's own comment (the carried id) is withdrawn. Nobody applies
    /// labels for the loser.
    Duplicate(u64),
    /// The re-read failed. Never treated as stable.
    Unread,
    /// A racing approval may supply protected proof, but the live hold labels are unknown.
    UnreadLabels,
    /// The re-read **succeeded** but does not list this caller's own comment
    /// (the carried nonce): the write was accepted, yet the forge's
    /// read-after-write lag keeps it invisible (#15992). Not a failed read —
    /// the caller knows its comment is posted — and never stable, because
    /// arbitration is impossible until the comment shows up.
    OwnNotVisible(String),
}

impl Reconciled {
    /// The one-line answer `post-verdict.sh` parses, and the exit code.
    #[must_use]
    pub fn render(&self) -> (String, i32) {
        match self {
            Self::Stable => (format!("{RECONCILE_SENTINEL} STABLE"), 0),
            Self::Prevails(m) => (format!("{RECONCILE_SENTINEL} PREVAILS {m}"), 0),
            Self::Superseded(m) => {
                (format!("{RECONCILE_SENTINEL} SUPERSEDED {m}"), EXIT_SUPERSEDED)
            }
            Self::Duplicate(id) => (
                format!(
                    "{RECONCILE_SENTINEL} DUPLICATE comment={id} an identical verdict landed first"
                ),
                EXIT_DUPLICATE,
            ),
            Self::Unread => {
                (format!("{RECONCILE_SENTINEL} UNREAD the PR's comments could not be re-read"), 1)
            }
            Self::UnreadLabels => {
                (format!("{RECONCILE_SENTINEL} UNREAD the PR's labels could not be re-read"), 1)
            }
            // Same `UNREAD` token and exit code as a failed read, so a caller
            // that only knows that shape still fails closed; the sub-token
            // tells one that reads it the comment IS posted (#15992).
            Self::OwnNotVisible(nonce) => (
                format!(
                    "{RECONCILE_SENTINEL} UNREAD OWN-NOT-VISIBLE nonce={nonce} the verdict comment \
                     was posted but is not yet visible in a re-read that succeeded (read-after-write \
                     lag); it was not a failed read"
                ),
                1,
            ),
        }
    }

    /// [`Self::render`] for an answer that took `reads` listing reads to reach
    /// (#16004). `reads > 1` means the caller's own comment was posted but a
    /// re-read that succeeded did not list it until the `reads`-th read: the
    /// forge's read-after-write lag, clearing inside [`reconcile_until_visible`]'s
    /// wait — a case that otherwise leaves no trace, because the answer is a
    /// plain `STABLE`. Only the two quiet answers ([`Self::Stable`],
    /// [`Self::Prevails`]) carry ` listed-after=N`, so the wait constants can
    /// be tuned on evidence; every other answer is loud already and stays
    /// byte-identical, as does a first-read listing. The exit code never changes.
    #[must_use]
    pub fn render_after_reads(&self, reads: u32) -> (String, i32) {
        let (line, code) = self.render();
        if reads > 1 && matches!(self, Self::Stable | Self::Prevails(_)) {
            return (format!("{line} listed-after={reads}"), code);
        }
        (line, code)
    }
}

/// Arbitrate verdicts at one head that both passed their gate read before
/// either wrote (two hosts share no lock). `seen_opposite` is the number of
/// opposite-verdict same-head markers the caller's gate saw; any extra now
/// arrived concurrently. Deterministic: changes-requested wins over approval,
/// and among equivalent verdicts the lowest comment id wins. Approvals from
/// different runtimes may each stand. A waiting protected hold also retains a
/// dispatch-bound approval that adds missing evidence. Each caller writes
/// before it re-reads, so at least one of two racing callers sees the other.
///
/// `own_nonce` is the token this caller put in its comment (empty when it
/// posted nothing, e.g. a deduped caller); `seen_same_max_id` is the newest
/// same-verdict marker id the gate saw (0 for none).
#[must_use]
pub fn reconcile(
    verdict: VerdictKind,
    sha: &str,
    seen_opposite: usize,
    seen_same_max_id: u64,
    own_nonce: &str,
    comments: Option<&[Value]>,
    read_labels: impl FnOnce() -> Option<Vec<String>>,
) -> Reconciled {
    let Some(comments) = comments else {
        return Reconciled::Unread;
    };
    let opposite = match verdict {
        VerdictKind::Approved => VerdictKind::ChangesRequested,
        VerdictKind::ChangesRequested => VerdictKind::Approved,
    };
    let now = count_markers(comments, sha, opposite);
    if now > seen_opposite {
        let msg = format!(
            "{} concurrent {} verdict(s) landed at {sha} after the gate read",
            now - seen_opposite,
            opposite.marker_token()
        );
        return match verdict {
            VerdictKind::Approved => Reconciled::Superseded(msg),
            VerdictKind::ChangesRequested => Reconciled::Prevails(msg),
        };
    }
    if own_nonce.is_empty() {
        return Reconciled::Stable;
    }
    let own = comments
        .iter()
        .filter(|r| {
            r.get("body")
                .and_then(Value::as_str)
                .is_some_and(|b| b.contains(own_nonce))
        })
        .filter_map(|r| r.get("id").and_then(Value::as_u64))
        .min();
    let Some(own) = own else {
        // Posted but absent from a re-read that succeeded: the forge's
        // read-after-write lag, not a failed read (#15992). Arbitration is
        // impossible until the comment is visible, so never stable.
        return Reconciled::OwnNotVisible(own_nonce.to_string());
    };
    let mut earlier = marker_ids(comments, sha, verdict)
        .into_iter()
        .filter(|id| *id > seen_same_max_id && *id < own)
        .peekable();
    if earlier.peek().is_none() {
        return Reconciled::Stable;
    }
    if verdict != VerdictKind::Approved {
        return Reconciled::Duplicate(own);
    }

    let attribution_of = |id: u64| {
        comments
            .iter()
            .find(|r| r.get("id").and_then(Value::as_u64) == Some(id))
            .and_then(independent::comment_attribution)
    };
    let own_attribution = attribution_of(own);
    let own_runtime = own_attribution.as_ref().map(|a| a.runtime.as_str());
    let rival_first = earlier.any(|id| {
        let rival = attribution_of(id);
        !independent::independent(own_runtime, rival.as_ref().map(|a| a.runtime.as_str()))
    });
    if !rival_first {
        return Reconciled::Stable;
    }
    if own_attribution.is_some_and(|a| {
        independent::bound_review_adds_evidence(comments, sha, &a.session, &a.runtime, Some(own))
            == Some(true)
    }) {
        // Only a race for missing protected evidence needs a live label read.
        let Some(labels) = read_labels() else {
            return Reconciled::UnreadLabels;
        };
        if independent::approved_hold_labels(&labels) {
            return Reconciled::Stable;
        }
    }
    Reconciled::Duplicate(own)
}

/// [`reconcile`] against the forge until this caller's own comment is listed
/// or the wait budget is spent (#15992).
///
/// `read` arbitrates a fresh trusted comment listing.
/// It is called again, after [`OWN_VISIBILITY_BACKOFF`] (`sleep`), **only**
/// while the previous read succeeded without listing `own_nonce`: the forge
/// accepted the comment, but a listing read right after the write can still
/// answer from state that has not caught up (PR #14046, 2026-11-29: 100 of
/// 102 comments listed 45 s after the post, both just-posted verdicts among
/// the missing). Reporting that as unread told the caller to re-run, and the
/// re-run's dedupe read was equally blind, so it posted a second identical
/// verdict. Every other outcome returns at once: a failed read stays
/// [`Reconciled::Unread`] after the reader's own #14002 retry, unchanged.
/// At most [`OWN_VISIBILITY_ATTEMPTS`] reads, never more than
/// [`OWN_VISIBILITY_MAX_ADDED_WAIT`] of added wait. Returns the outcome and the
/// 1-based number of the read that produced it (#16004): 1 unless a re-read
/// was needed, which [`Reconciled::render_after_reads`] turns into the
/// ` listed-after=N` suffix on a quiet answer.
pub fn reconcile_until_visible(
    mut read: impl FnMut() -> Reconciled,
    mut sleep: impl FnMut(Duration),
) -> (Reconciled, u32) {
    let mut outcome = read();
    let mut reads = 1;
    while matches!(outcome, Reconciled::OwnNotVisible(_)) && reads < OWN_VISIBILITY_ATTEMPTS {
        sleep(OWN_VISIBILITY_BACKOFF);
        outcome = read();
        reads += 1;
    }
    (outcome, reads)
}

/// An issue the PR closes or references, as the gate re-read it (#12614).
/// `body` / `comments` are `None` when the read failed.
#[derive(Debug, Clone)]
pub struct IssueSnapshot {
    /// The repository the issue is in: `None` is the PR's own, `Some` an
    /// `OWNER/REPO` another one names (#16539).
    pub repo: Option<String>,
    pub number: u64,
    /// The hash of the body the Judge reviewed (`--issue-body-sha`).
    pub expected_body_sha: Option<String>,
    /// The body as it is now.
    pub body: Option<String>,
    /// The issue's trusted comments now.
    pub comments: Option<Vec<Value>>,
    /// The body's edit history (GraphQL `userContentEdits`); `None` when it
    /// could not be read, which is never a pass.
    pub edits: Option<Vec<BodyEdit>>,
}

impl IssueSnapshot {
    /// `#N` for the PR's own repository, `OWNER/REPO#N` for another one.
    #[must_use]
    pub fn render(&self) -> String {
        issue_label(self.repo.as_deref(), self.number)
    }
}

/// One edit of an issue body (#12714). REST has no edit time (`updated_at`
/// also moves on comments and labels), so this comes from GraphQL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BodyEdit {
    pub at: DateTime<Utc>,
    pub editor: String,
    /// The editor is a bot/App: fleet traffic, not an operator rescope.
    pub bot: bool,
}

/// The dispatch time a step sweep id encodes (`step-<role>-<item>-<epoch>`,
/// optionally `-r<n>`; `generate_sweep_id`). The agent cannot choose it.
#[must_use]
pub fn dispatch_epoch(sweep_id: &str) -> Option<DateTime<Utc>> {
    let secs: i64 = sweep_id
        .trim()
        .strip_prefix("step-")?
        .split('-')
        .nth(2)?
        .parse()
        .ok()?;
    DateTime::from_timestamp(secs, 0)
}

/// The creation time of the newest live judge `loom:pr-lease` comment: the
/// fallback start when `LOOM_SWEEP_ID` does not reach the gate. A released,
/// yielded or renewed-only record does not match.
#[must_use]
pub fn lease_start(pr_comments: &[Value]) -> Option<DateTime<Utc>> {
    pr_comments
        .iter()
        .filter(|c| {
            c.get("body")
                .and_then(Value::as_str)
                .is_some_and(|b| b.contains("<!-- loom:pr-lease role=judge "))
        })
        .filter_map(crate::comment_trust::records::created_at)
        .max()
}

/// The effective review start: the dispatch-derived time, moved only
/// *earlier* by the agent's `--review-started`, so reporting a late time
/// cannot hide a pre-claim edit. With no dispatch time the agent's value
/// stands alone (a manual run); with neither there is none (#12714).
#[must_use]
pub fn resolve_start(
    flag: Option<DateTime<Utc>>,
    dispatch: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    match (flag, dispatch) {
        (Some(f), Some(d)) => Some(f.min(d)),
        (f, d) => f.or(d),
    }
}

/// The hash of an issue body that `--issue-body-sha` carries: sha256 hex of the
/// body with trailing newlines removed, which is what
/// `printf %s "$(gh api … --jq .body)" | sha256sum` yields in a shell.
#[must_use]
pub fn body_sha(body: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(body.trim_end_matches(['\n', '\r']).as_bytes()))
}

/// Whether `expected` is the hash of `body`, compared case-insensitively.
/// Accepts: the canonical [`body_sha`] (trailing newlines trimmed); that
/// trimmed body plus exactly one `\n`, which `gh api … --jq .body | sha256sum`
/// yields when the body has no trailing newline; and (#13992) the raw
/// untrimmed body, with or without that one `\n` — the forms the same command
/// yields when the body itself already ends in a newline.
fn body_sha_matches(expected: &str, body: &str) -> bool {
    use sha2::{Digest, Sha256};
    let expected = expected.trim();
    let trimmed = body.trim_end_matches(['\n', '\r']);
    expected.eq_ignore_ascii_case(&body_sha(body))
        || expected.eq_ignore_ascii_case(&hex::encode(Sha256::digest(format!("{trimmed}\n"))))
        || expected.eq_ignore_ascii_case(&hex::encode(Sha256::digest(body.as_bytes())))
        || expected.eq_ignore_ascii_case(&hex::encode(Sha256::digest(format!("{body}\n"))))
}

/// An issue a PR body links or a `--issue-body-sha` key names. `repo` is
/// `None` for a bare `#N` — the PR's own repository — and `Some` for a
/// qualified reference or an issue URL that names its repository. Identity is the repository,
/// case-insensitive as GitHub is, plus the number.
#[derive(Debug, Clone)]
pub struct IssueRef {
    /// `owner/repo`, or `None` for the PR's own repository.
    pub repo: Option<String>,
    pub number: u64,
}

impl IssueRef {
    /// `#N`, or `OWNER/REPO#N` for another repository: how a refusal names it.
    #[must_use]
    pub fn render(&self) -> String {
        issue_label(self.repo.as_deref(), self.number)
    }

    /// The same issue as a target of a PR in `pr_repo`: a qualified reference
    /// to that very repository is the PR's own, the same target as the bare
    /// `#N`.
    #[must_use]
    pub fn in_pr_repo(self, pr_repo: &str) -> Self {
        Self {
            repo: self.repo.filter(|r| !r.eq_ignore_ascii_case(pr_repo)),
            number: self.number,
        }
    }

    fn key(&self) -> (Option<String>, u64) {
        (self.repo.as_deref().map(str::to_ascii_lowercase), self.number)
    }
}

impl PartialEq for IssueRef {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl Eq for IssueRef {}

impl PartialOrd for IssueRef {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for IssueRef {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.key().cmp(&other.key())
    }
}

impl std::hash::Hash for IssueRef {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.key().hash(state);
    }
}

/// `#N` for the PR's own repository, `OWNER/REPO#N` for another one.
fn issue_label(repo: Option<&str>, number: u64) -> String {
    match repo {
        None => format!("#{number}"),
        Some(repo) => format!("{repo}#{number}"),
    }
}

/// One `--issue-body-sha` value: `N=HASH`, an issue in the PR's own
/// repository, or `OWNER/REPO#N=HASH`, one in another repository (#16539), so
/// a Judge that read the body through `gh api repos/OWNER/REPO/issues/N`
/// names exactly the issue it read. `Err` carries the message to print.
pub fn parse_issue_body_sha(arg: &str) -> Result<(IssueRef, String), String> {
    let bad = || format!("--issue-body-sha must be N=HASH or OWNER/REPO#N=HASH, got {arg:?}");
    let (key, hash) = arg.split_once('=').ok_or_else(bad)?;
    let key = key.trim();
    let (repo, number) = match key.split_once('#') {
        // No `#` at all: the bare `N`. A leading one (`#N`) is the same key.
        None => (None, key),
        Some(("", n)) => (None, n.trim_start_matches('#')),
        Some((slug, n)) if crate::forge_slug::valid_slug(slug) => (Some(slug.to_string()), n),
        Some(_) => return Err(bad()),
    };
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    let number = number.parse().map_err(|_| bad())?;
    Ok((IssueRef { repo, number }, hash.trim().to_string()))
}

/// The issues a GitHub PR body closes or contributes to (`Closes #N`, `Fixes: #N`,
/// `Resolves #N` and their inflections, plus `Part of #N` and
/// `Contributes to #N`, #12714), each `#N` in the PR's own repository or
/// `OWNER/REPO#N` or a full GitHub issue URL carrying a repository (#16539),
/// ascending and deduplicated by repository (case-insensitive) and number.
#[must_use]
pub fn closing_issues(pr_body: &str) -> Vec<IssueRef> {
    declared_links(pr_body, true)
        .into_iter()
        .map(|(r, _)| r)
        .collect()
}

/// A `github.com` URL can declare a link when the PR's forge is GitHub.com.
/// Repository slugs alone do not distinguish GitHub from other forge hosts.
pub(crate) fn github_issue_urls(root: &std::path::Path) -> bool {
    !crate::gitea_read::on_gitea(root)
        && crate::forge_etag_store::host_scope(&Default::default())
            .eq_ignore_ascii_case("github.com")
}

/// [`closing_issues`] with the declaring family: a closing keyword is
/// [`LinkageKind::Closes`], `Part of` / `Contributes to` is
/// [`LinkageKind::PartOf`]. Emphasized keywords count and Markdown code is
/// skipped. Targets are sorted, with the first spelling of each kept.
#[must_use]
pub fn declared_links(pr_body: &str, github_issue_urls: bool) -> Vec<(IssueRef, LinkageKind)> {
    // Underscores can start Markdown emphasis, so a word boundary is too
    // strict. The captured declaration excludes the preceding delimiter.
    #[allow(clippy::expect_used)] // A broken static pattern must not erase every link.
    static DECLARATION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?i)(?:^|[^\pL\pN])(?P<declaration>",
            r"(?:(?P<closing>close[sd]?|fix(?:e[sd])?|resolve[sd]?)|part\s+of|contributes?\s+to)",
            r"(?:[*_:\s]*#|[*_:\s]*?\s+(?:(?P<repo>[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)#",
            r"|https://github\.com/(?P<url_repo>[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)/issues/))",
            r"(?P<number>[1-9][0-9]*))",
        ))
        .expect("valid issue declaration pattern")
    });
    // Match the original source so skipping an example cannot join prose on
    // its two sides into a new declaration. Both iterators are in source order.
    let mut code = Parser::new(pr_body)
        .into_offset_iter()
        .filter_map(|(event, range)| {
            matches!(event, Event::Code(_) | Event::Start(Tag::CodeBlock(_))).then_some(range)
        })
        .peekable();
    let mut out: Vec<(IssueRef, LinkageKind)> = DECLARATION
        .captures_iter(pr_body)
        .filter_map(|c| {
            let declaration = c.name("declaration")?;
            while code
                .peek()
                .is_some_and(|range| range.end <= declaration.start())
            {
                code.next();
            }
            if code
                .peek()
                .is_some_and(|range| range.start < declaration.end())
            {
                return None;
            }
            let url_repo = c.name("url_repo");
            if url_repo.is_some() {
                // A URL must end at the issue number, optionally followed by prose punctuation.
                let after = pr_body[declaration.end()..].trim_start_matches([
                    '.', ',', ';', ':', '!', '?', ')', ']', '}', '>', '*', '_',
                ]);
                if !github_issue_urls
                    || !(after.is_empty() || after.starts_with(char::is_whitespace))
                {
                    return None;
                }
            }
            let repo = url_repo.or_else(|| c.name("repo")).map(|m| m.as_str());
            if repo.is_some_and(|slug| !crate::forge_slug::valid_slug(slug)) {
                return None;
            }
            let kind = if c.name("closing").is_some() {
                LinkageKind::Closes
            } else {
                LinkageKind::PartOf
            };
            Some((
                IssueRef {
                    repo: repo.map(str::to_owned),
                    number: c["number"].parse().ok()?,
                },
                kind,
            ))
        })
        .collect();
    // Stable: among equal targets the first spelling in the body is kept.
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out.dedup_by(|dup, kept| {
        let same = dup.0 == kept.0;
        if same {
            kept.1 = kept.1.min(dup.1);
        }
        same
    });
    out
}

/// Every issue an approval is checked against, ascending and deduplicated by
/// repository (case-insensitive) and number, each with the hash the Judge
/// reviewed it under (`--issue-body-sha`), if any: the PR body's links plus
/// the hash keys (#16539). A bare `#N` and a qualified reference to `pr_repo`
/// itself are one target; a hash key alone still names one, so a body that
/// links nothing the vocabulary recognizes does not leave a reviewed body
/// unchecked.
#[must_use]
pub fn linked_targets(
    pr_body: &str,
    hashes: &[(IssueRef, String)],
    pr_repo: &str,
    github_issue_urls: bool,
) -> Vec<(IssueRef, Option<String>)> {
    let mut targets: std::collections::BTreeMap<IssueRef, Option<String>> = Default::default();
    for (r, _) in declared_links(pr_body, github_issue_urls) {
        targets.entry(r.in_pr_repo(pr_repo)).or_insert(None);
    }
    for (r, hash) in hashes {
        targets
            .entry(r.clone().in_pr_repo(pr_repo))
            .or_insert(None)
            .get_or_insert_with(|| hash.clone());
    }
    targets.into_iter().collect()
}

/// Comments the stale-read check must not count (#13134): the Judge's own
/// notes and ones it was told to acknowledge. Neither excuses a body edit or
/// an `--issue-body-sha` mismatch.
#[derive(Debug, Clone, Copy, Default)]
pub struct StaleIgnore<'a> {
    /// `$LOOM_SWEEP_ID`: a body carrying `sweep=<id>` is this dispatch's own
    /// note, even if it was stamped without a `<!-- loom:` marker.
    pub sweep: Option<&'a str>,
    /// Comment ids the Judge re-read and confirmed spec-neutral.
    pub acknowledged: &'a [u64],
}

impl StaleIgnore<'_> {
    fn is_own_sweep_note(&self, body: &str) -> bool {
        let Some(id) = self.sweep.map(str::trim).filter(|s| !s.is_empty()) else {
            return false;
        };
        let needle = format!("sweep={id}");
        body.match_indices(&needle).any(|(i, _)| {
            body[i + needle.len()..]
                .chars()
                .next()
                .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        })
    }
}

/// The newest-first-found trusted *human* comment created after `started`:
/// not an App/bot author, and carrying no Loom marker (verdict, lease,
/// standdown, claim-activity … traffic is the fleet's own, even when it is
/// posted through a human token). Returned as a description naming it.
fn human_comment_after(
    comments: &[Value],
    started: DateTime<Utc>,
    ignore: &StaleIgnore<'_>,
) -> Option<String> {
    comments
        .iter()
        .filter(|c| !crate::comment_trust::Author::from_json(c).app)
        .filter(|c| {
            !c.get("id")
                .and_then(Value::as_u64)
                .is_some_and(|i| ignore.acknowledged.contains(&i))
        })
        .filter(|c| {
            !c.get("body")
                .and_then(Value::as_str)
                .is_some_and(|b| ignore.is_own_sweep_note(b))
        })
        .filter(|c| {
            !c.get("body")
                .and_then(Value::as_str)
                .is_some_and(|b| b.contains("<!-- loom:"))
        })
        .filter_map(|c| {
            let at = crate::comment_trust::records::created_at(c).filter(|t| *t > started)?;
            let who = c
                .pointer("/user/login")
                .and_then(Value::as_str)
                .unwrap_or("an unknown author");
            let id = c
                .get("id")
                .and_then(Value::as_u64)
                .map_or_else(String::new, |i| format!("comment {i} "));
            let url = c
                .get("html_url")
                .and_then(Value::as_str)
                .map_or_else(String::new, |u| format!(" ({u})"));
            Some((at, format!("{id}by {who} at {}{url}", at.to_rfc3339())))
        })
        .max_by_key(|(at, _)| *at)
        .map(|(_, d)| d)
}

/// Why an approval would rest on a stale read of the spec, or `None`
/// (#12614). Every cause found is named (#12714). `issues` is `None` when the
/// linked issues could not be determined; an unread issue is never a pass.
#[must_use]
pub fn stale_read(
    started: DateTime<Utc>,
    pr_comments: &[Value],
    issues: Option<&[IssueSnapshot]>,
    ignore: &StaleIgnore<'_>,
) -> Option<String> {
    let remedy = "re-review against the current spec (read the comment or edit first). The \
                  start is the dispatch time, so a fresh --review-started does not help. If \
                  you re-read the named comment and confirmed it is spec-neutral and the issue \
                  body hash is unchanged, retry with --acknowledged-comment <id> for that \
                  comment id (it never excuses a body edit, a hash mismatch or another \
                  comment); otherwise, if the PR still meets the spec, end without a verdict \
                  and let a fresh dispatch approve it; if it no longer does, post \
                  changes-requested (never refused). Only a manual run with no dispatch epoch \
                  and no lease may retry with a fresh --review-started";
    let at = started.to_rfc3339();
    let mut why: Vec<String> = Vec::new();
    if let Some(d) = human_comment_after(pr_comments, started, ignore) {
        why.push(format!(
            "a human comment landed on the PR after this review started ({at}): {d}"
        ));
    }
    let Some(issues) = issues else {
        why.push(
            "the linked issues could not be determined or read, so a mid-review rescope cannot \
             be ruled out; an unread state is never a pass — retry"
                .into(),
        );
        return Some(why.join("; "));
    };
    for issue in issues {
        // `#12509`, or `2AMLogic/loom#16495` for another repository (#16539).
        let n = issue.render();
        let (Some(body), Some(comments), Some(edits)) =
            (issue.body.as_deref(), issue.comments.as_deref(), issue.edits.as_deref())
        else {
            why.push(format!(
                "issue {n}'s body, edit history or comments could not be read, so a mid-review \
                 rescope cannot be ruled out; an unread state is never a pass — retry"
            ));
            continue;
        };
        if let Some(expected) = issue.expected_body_sha.as_deref() {
            if !body_sha_matches(expected, body) {
                // The recipe names the issue's own repository when it is in
                // another one; the PR's is the Judge's to substitute.
                let repo = issue.repo.as_deref().unwrap_or("OWNER/REPO");
                why.push(format!(
                    "issue {n}'s body changed since this review started (it no longer matches \
                     the body you reviewed) — or the hash form is wrong: the gate accepts the \
                     sha256 of the body you read, trailing newlines trimmed, and also the raw \
                     body with or without one trailing newline. Recompute yours and retry in \
                     this dispatch with: printf %s \"$(gh \
                     api repos/{repo}/issues/{number} --jq .body)\" | sha256sum | cut -d' ' -f1",
                    number = issue.number
                ));
            }
        }
        if let Some(e) = edits
            .iter()
            .filter(|e| !e.bot && e.at > started)
            .max_by_key(|e| e.at)
        {
            why.push(format!(
                "issue {n}'s body was edited by {} at {} after this review started ({at})",
                e.editor,
                e.at.to_rfc3339()
            ));
        }
        if let Some(d) = human_comment_after(comments, started, ignore) {
            why.push(format!(
                "a human comment landed on issue {n} after this review started ({at}): {d}"
            ));
        }
    }
    if why.is_empty() {
        None
    } else {
        Some(format!("{}; {remedy}", why.join("; ")))
    }
}

/// Everything [`decide`] looks at. `comments` / `labels` are `None` when the
/// read failed — never conflated with "none found".
#[derive(Debug, Clone)]
pub struct GateInput<'a> {
    pub verdict: VerdictKind,
    pub sha: &'a str,
    pub comments: Option<&'a [Value]>,
    pub labels: Option<&'a [String]>,
    pub overrule: &'a str,
    /// The writer verified it is resuming the latest approval at this head.
    pub resuming_approval: bool,
    pub now: DateTime<Utc>,
    pub window_secs: i64,
    /// When this review began, from [`resolve_start`] (#12614, #12714). `None`
    /// refuses an approval: an unread start is never a pass.
    pub review_started: Option<DateTime<Utc>>,
    /// The linked issues as re-read; see [`stale_read`].
    pub issues: Option<&'a [IssueSnapshot]>,
    /// This dispatch's `$LOOM_SWEEP_ID`; its own notes never count (#13134).
    pub own_sweep: Option<&'a str>,
    /// `--acknowledged-comment` ids excluded from the comment check (#13134).
    pub acknowledged: &'a [u64],
    /// The runtime this caller's comment will record (`LOOM_RUNTIME`, #16709);
    /// `None` when unknown, which keeps the pre-#16709 dedupe.
    pub own_runtime: Option<&'a str>,
}

/// The pre-post decision. Pure; see the module docs for the rules.
#[must_use]
pub fn decide(input: &GateInput<'_>) -> Decision {
    let approving = input.verdict == VerdictKind::Approved;
    if approving {
        let Some(labels) = input.labels else {
            return Decision::Refuse(
                "the PR's labels could not be read, so loom:ci-failure cannot be ruled out; \
                 an unread state is never a pass — retry"
                    .into(),
            );
        };
        if input.comments.is_none() {
            return Decision::Refuse(
                "the PR's comments could not be read, so a same-head changes-requested verdict \
                 cannot be ruled out; an unread state is never a pass — retry"
                    .into(),
            );
        }
        if labels.iter().any(|l| l == CI_FAILURE_LABEL) {
            return Decision::Refuse(format!(
                "the PR carries {CI_FAILURE_LABEL}; never approve over red CI. If CI on this \
                 exact head is now green (verify with `loom-daemon forge wait-checks`), remove \
                 the stale label and retry; otherwise post changes-requested"
            ));
        }
    }
    if let (true, Some(comments)) = (approving, input.comments) {
        let Some(started) = input.review_started else {
            return Decision::Refuse(
                "no review start time could be resolved (no step dispatch epoch in \
                 $LOOM_SWEEP_ID, no judge lease on the PR, no --review-started), so a \
                 mid-review rescope cannot be ruled out; an unread state is never a pass"
                    .into(),
            );
        };
        if let Some(why) = stale_read(
            started,
            comments,
            input.issues,
            &StaleIgnore {
                sweep: input.own_sweep,
                acknowledged: input.acknowledged,
            },
        ) {
            return Decision::Refuse(why);
        }
    }
    let prior = input
        .comments
        .and_then(|c| latest_marker_record(c, input.sha, input.resuming_approval))
        .map(|(marker, _)| marker);
    let Some(prior) = prior else {
        return Decision::Proceed(format!("no earlier verdict at {}", input.sha));
    };
    let age = prior.created_at.map(|t| (input.now - t).num_seconds());
    // An unknown age counts as recent: for a dedupe that is the harmless side.
    let recent = age.is_none_or(|a| a < input.window_secs);
    if approving && prior.verdict == input.verdict {
        let bound_evidence =
            if recent && input.labels.is_some_and(independent::approved_hold_labels) {
                input
                    .own_sweep
                    .zip(input.own_runtime)
                    .and_then(|(session, runtime)| {
                        independent::bound_review_adds_evidence(
                            input.comments.unwrap_or_default(),
                            input.sha,
                            session,
                            runtime,
                            None,
                        )
                    })
            } else {
                None
            };
        if bound_evidence == Some(true) {
            return Decision::Proceed(format!(
                "dispatch-bound approval adds runtime evidence for protected head {}",
                input.sha
            ));
        }
        if bound_evidence.is_none()
            && independent::independent(input.own_runtime, prior.runtime.as_deref())
        {
            return Decision::Proceed(format!(
                "the approval at {} was recorded by runtime {}; this is an independent review by \
                 runtime {} (#16709)",
                prior.sha,
                prior.runtime.as_deref().unwrap_or(independent::UNKNOWN),
                input.own_runtime.unwrap_or(independent::UNKNOWN)
            ));
        }
    }
    if prior.verdict == input.verdict && recent {
        return Decision::Dedupe(format!(
            "a {} verdict for {} was posted {} ago (window {}s); not posting a second one",
            prior.verdict.marker_token(),
            prior.sha,
            age.map_or_else(|| "an unknown time".to_string(), |a| format!("{a}s")),
            input.window_secs
        ));
    }
    if approving && prior.verdict == VerdictKind::ChangesRequested {
        let given = input.overrule.trim().chars().count();
        if given < OVERRULE_MIN_CHARS {
            return Decision::Refuse(format!(
                "the newest verdict at this same head ({}) is changes-requested and the head has \
                 not moved. Read that verdict and wait for a new push, or pass --overrules-prior \
                 \"<why each point no longer blocks>\" (at least {OVERRULE_MIN_CHARS} chars, got \
                 {given})",
                prior.sha
            ));
        }
        return Decision::Proceed(format!(
            "overruling the changes-requested verdict at {} with an explicit rationale",
            prior.sha
        ));
    }
    Decision::Proceed(format!(
        "newest verdict at this head is {}; proceeding",
        prior.verdict.marker_token()
    ))
}

/// The labels a verdict adds and removes. Exactly one verdict label survives.
#[must_use]
pub fn transition(verdict: VerdictKind) -> (&'static [&'static str], &'static [&'static str]) {
    match verdict {
        VerdictKind::Approved => (
            &["loom:pr"],
            &[
                "loom:review-requested",
                "loom:reviewing",
                "loom:changes-requested",
                CI_FAILURE_LABEL,
            ],
        ),
        VerdictKind::ChangesRequested => (
            &["loom:changes-requested"],
            &["loom:pr", "loom:review-requested", "loom:reviewing"],
        ),
    }
}

/// What is wrong with `labels` after the transition, empty when it held.
#[must_use]
pub fn label_problems(verdict: VerdictKind, labels: &[String]) -> Vec<String> {
    let (add, remove) = transition(verdict);
    let has = |l: &str| labels.iter().any(|x| x == l);
    add.iter()
        .filter(|l| !has(l))
        .map(|l| format!("missing {l}"))
        .chain(
            remove
                .iter()
                .filter(|l| has(l))
                .map(|l| format!("still carries {l}")),
        )
        .collect()
}

/// Retry a half-applied transition only while the reviewed head and verdict stand.
#[must_use]
pub fn repair_command(pr: u64, repo: &str, verdict: VerdictKind, sha: &str) -> String {
    format!(
        "loom-daemon forge verdict-labels {pr} --repo {repo} --verdict {} --expected-head-sha {sha} --repair",
        verdict.marker_token()
    )
}

/// Label names from a REST `issues/{n}/labels` (or issue object) document.
#[must_use]
pub fn label_names(doc: &Value) -> Option<Vec<String>> {
    let items = doc.as_array().or_else(|| doc.get("labels")?.as_array())?;
    items
        .iter()
        .map(|label| {
            let name = label.get("name")?.as_str()?;
            (!name.trim().is_empty()).then(|| name.to_string())
        })
        .collect()
}

#[cfg(test)]
mod tests;
