//! The Judge no-verdict backstop (#11855).
//!
//! ## The loop this bounds
//!
//! A Judge pass that ends without a verdict leaves its PR exactly where it
//! found it: `loom:review-requested`, same head, same labels. Nothing in the
//! PR's state records that a Judge already tried, so `pr-queue --role judge`
//! serves it again on the next tick, on every host, and the next Judge hits
//! the same wall. When the wall never moves (a verdict gate that cannot read
//! what it needs, say) the PR is re-judged without end: one incident logged
//! hundreds of Judge runs in a day on a handful of PRs across three hosts,
//! and thousands of runs fleet-wide for a few hundred verdicts.
//!
//! ## The record
//!
//! Every Judge pass that claimed the PR ends with `lease pr release`, which
//! already rewrites its lease comment's first line to the
//! `loom:pr-lease-released` marker. When the release finds the PR still open,
//! still `loom:review-requested`, and carrying neither verdict label, it
//! appends what it saw:
//!
//! ```text
//! <!-- loom:pr-lease-released role=judge host=<h> sweep=<s> head=<sha> verdict=none labels=<digest> -->
//! ```
//!
//! A Judge run the role runner terminates at its timeout ceiling never
//! reaches its release; the daemon reaps its lease instead (#11931,
//! [`crate::pr_lease_reap`]) and writes the same record with `reaped=timeout`
//! appended, whatever the head's CI is doing — a pass that burned the whole
//! ceiling counts toward [`MAX_PER_WINDOW`] like any other.
//!
//! The comment's own forge `updated_at` is when. No extra comment is posted,
//! and older readers of the marker read only its first three tokens, so they
//! are unaffected. The record lives on the PR, so every host sees it.
//!
//! ## The hold
//!
//! A PR is held from Judge while its no-verdict records **at its current head
//! and label digest** inside the trailing [`WINDOW_HOURS`] say so
//! ([`hold_until`]): one hour after the first, four after the second, and
//! after the third until the oldest of the last three ages out of the window.
//! An unchanged PR therefore gets at most [`MAX_PER_WINDOW`] Judge runs per
//! window. A push (new head), or a change to the PR's `loom:*` label *set*
//! (new digest), releases the hold at once, because the old records no longer
//! match; so does the operator verb `lease pr backstop-clear` (#15096), which
//! rewrites the records themselves to `verdict=cleared` — the release for a
//! hold whose cause (a runtime fault, say) is fixed without touching the PR.
//! Removing and re-adding the same label leaves the set — and the hold —
//! unchanged unless the operator releases a per-head hold. To force a
//! re-review of an unchanged PR, push, or run the Judge
//! with [`DISABLE_ENV`]`=0`. A pass whose head still has a check run in
//! progress that started within [`PENDING_EXEMPT_HOURS`], or a legacy commit
//! status pending that long, is not recorded (CI settling changes neither
//! head nor labels); one stuck longer is. Every page of the head's check
//! runs counts, up to [`MAX_CHECK_RUN_PAGES`] (#11903).
//!
//! A pass that stood down *because* CI was pending says so on its release
//! (`--skip-reason` [`SKIP_CI_PENDING`], #11972), and is not recorded if CI
//! finished between its check and its release: re-reading CI at release time
//! once found a green head 12 s after the pass skipped, recorded
//! `verdict=none` and held the PR from Judge for an hour. Its release still
//! reads CI, for the age bound alone: if everything still pending is past
//! [`PENDING_EXEMPT_HOURS`] or has no start stamp (stuck, not settling, the
//! CI the PR planner serves, #12003) the pass is recorded as before. A
//! release without a skip reason (an older prompt) is unchanged.
//!
//! Check runs a terminal-failed workflow run left queued for good (#14128,
//! #14415) are deliberately NOT attributed to that run here, unlike
//! `forge wait-checks` and the merge-group check
//! ([`crate::merge_pr::check_runs_rollup::fail_stranded_rows`]). They already
//! land on the intended side of this module's only question: a stranded row
//! exempts a pass only while it is young, and ages into [`CiState::Stuck`]
//! like any CI that is not settling. Attributing them would add a
//! workflow-runs read to every PR the planner lists and change no outcome
//! past [`PENDING_EXEMPT_HOURS`].
//!
//! Only trusted authors' records count (the caller filters): a record
//! suppresses review, so an outsider must not be able to post one.
//!
//! The backstop is an efficiency guard, not a safety gate: every failure to
//! read the records fails open (the PR is served), and
//! [`DISABLE_ENV`]`=0` turns it off.
//!
//! ## The per-head bound (#15967)
//!
//! The windowed hold above counts a pass only while the head **and the label
//! digest** repeat, and it expires with time. A PR whose verdicts flip
//! `loom:review-requested` / `loom:changes-requested` between passes, or one
//! whose Doctor finds nothing to repair, therefore kept being drawn: one PR
//! took 35 Judge passes at one head in a day. So beside the windowed hold the
//! same records feed a second count, [`no_change_passes`]: every Judge
//! no-verdict record at the head (gate-refused ones excluded, as above)
//! **plus every Doctor no-change record** ([`doctor_ended_without_change`]),
//! whatever the label digest and however old. When a release or a reap makes
//! that count reach the configured limit ([`DEFAULT_NO_CHANGE_PASSES`]), it
//! applies `loom:operator` with the evidence in one comment
//! ([`hold_comment`]) that carries the [`HOLD_PREFIX`] record on its own
//! line. The label is the hold: no role draws a `loom:operator` PR. The
//! daemon lifts its own hold when the head moves or when the head's CI state
//! changes ([`hold_release`]), which buys one more look; time alone never
//! does, and a human removing the label does too. Once the label is gone,
//! records through that hold's timestamp stop contributing to the windowed
//! cooldown. They still feed the per-head bound. The count is not reset at
//! a head except through `backstop-clear`, which rewrites the records inside
//! `WINDOW_HOURS`; an older record at the same head survives it.
//! In fleet mode the captain also keeps a Judge's ordinary first-review
//! passes ([`crate::fleet_dispatch::no_verdict`], #18047), and this count
//! (not the windowed hold) adds the ones no trusted comment shows.

//! ## The independent second review (#17488)
//!
//! A protected PR (`loom:pr` + `loom:blocked`, Champion's hold in
//! `champion:protected-merge state=waiting`) is approved by one runtime and
//! waits for another's (#16709). A Judge drawn for that second review ends
//! with the PR in the same label shape whether it approved or not, so the
//! rule above (`loom:review-requested`, no verdict label) never saw its
//! passes: one stalled PR took fourteen dispatches in five days and kept
//! none of them. Now a Judge `release` or `reap` that finds the held shape
//! asks the two-runtime proof what the pass still owed at the PR's head
//! (`verdict_gate::independent::second_review_debt`, the probe's
//! own rule over the trusted comments): a pass that ran and left the review
//! owing writes the no-verdict record with `review=second` added, and a
//! reaped one adds `reaped=<reason>` as for any pass. The first runtime's
//! approval alone never settles it; a bound approval of this very session
//! does. A pass whose evidence could not be read writes nothing and says so.
//! The record feeds both holds above as an ordinary one does, so a head
//! that keeps missing its second review is held from Judge, then held for
//! the operator with the passes named. A session that never reached the
//! review — its eligibility probe failed before the claim, say — is reaped
//! with a reason of its own ([`crate::pr_lease_reap::REASON_PROBE_FAILED`])
//! and leaves only that reason on the record: nothing counts it.
//!
//! ## Unreplaced cancellations (#17037)
//!
//! A job that hits its time limit ends its check run `completed`/`cancelled`:
//! nothing is running, yet `forge wait-checks` has no verdict to settle on
//! (#14571), so every Judge pass on the head reads `LOOM-CHECKS-TIMEOUT` and
//! hands back `ci-pending` — `Settled`, hence exempt above — and is re-drawn
//! (gf180-antifuse#744: ten passes in six hours). A Judge `release` with
//! `--skip-reason ci-pending` therefore reads the head once more
//! ([`cancelled_only`]). When only unreplaced cancellations hold it, the pass
//! spends the head's **one rerun**: the record
//! `<!-- loom:judge-ci-rerun sha=… runs=… -->` is posted first, then each run
//! is re-run. A later pass that finds that record and the same cancellations,
//! with nothing queued or running, parks the PR (`loom:blocked`, a `by=judge`
//! park record, one note), and a parked PR is drawn by no role. A queued or
//! running row — a replacement for the cancellation included — changes
//! nothing: that is the pending handback. A cancellation no run can address
//! parks at once, and a rerun GitHub refused spends the allowance all the
//! same and parks too. The actor is `cli/pr_lease.rs`.

use chrono::{DateTime, Duration, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// First-line prefix of a released Judge lease record (the
/// `loom:pr-lease-released` family, `cli/pr_lease.rs`).
pub const RELEASED_JUDGE_PREFIX: &str = "<!-- loom:pr-lease-released role=judge ";

/// First-line prefix of a released Doctor lease record (the same family): a
/// Doctor pass that did not push.
pub const RELEASED_DOCTOR_PREFIX: &str = "<!-- loom:pr-lease-released role=doctor ";

/// The most no-change passes (Judge or Doctor) one head gets before the PR
/// is held for the operator; `hyperparameters.rework.noChangePassesPerHead`
/// overrides it (`hyperparams::no_change_passes_per_head`).
pub const DEFAULT_NO_CHANGE_PASSES: usize = 3;

/// The label the per-head bound applies: a human must act or decide. The
/// work-finder's hold, not a second literal: one name for the registry, the
/// park and this bound.
pub const OPERATOR_LABEL: &str = crate::work_finder::OPERATOR_HOLD_LABEL;

/// The hold `labels` already carry that the per-head bound must not add to:
/// the operator hold under any of its names (#11795, a human's) or
/// `loom:frozen` (#11743). The trip leaves such a PR as it is — record and
/// all — rather than parking it under a second hold.
#[must_use]
pub fn human_hold_in<S: AsRef<str>>(labels: &[S]) -> Option<&str> {
    use crate::work_finder::{FROZEN_LABEL, OPERATOR_HOLD_NAMES};
    labels
        .iter()
        .map(S::as_ref)
        .find(|l| OPERATOR_HOLD_NAMES.contains(l) || *l == FROZEN_LABEL)
}

/// Which PR-phase role's pass a record counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassRole {
    Judge,
    Doctor,
}

impl PassRole {
    /// The marker's `role=` token.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Judge => "judge",
            Self::Doctor => "doctor",
        }
    }
}

/// `0` / `false` / `no` / `off` disables the backstop (hold and refusal);
/// anything else, or unset, leaves it on.
pub const DISABLE_ENV: &str = "LOOM_JUDGE_BACKSTOP";

/// The trailing window records are counted in.
pub const WINDOW_HOURS: i64 = 24;

/// The most Judge runs an unchanged PR gets per [`WINDOW_HOURS`].
pub const MAX_PER_WINDOW: usize = 3;

/// The hold after the first and the second no-verdict record, in hours.
const COOLDOWN_HOURS: [i64; MAX_PER_WINDOW - 1] = [1, 4];

/// The hold after a gate-refused pass (#13135), in minutes: a tight
/// re-dispatch loop is still stopped, but the long escalating hold is not
/// armed for a tooling artifact.
pub const REFUSED_COOLDOWN_MINUTES: i64 = 15;

/// The prefix of a `lease pr release --skip-reason` that says the pass
/// reached a verdict but a gate refused it (`gate-refused:<token>`, #13135).
pub const SKIP_GATE_REFUSED: &str = "gate-refused:";

/// How long a pending check run exempts a no-verdict pass from the record
/// (`lease pr release`): CI that is merely running should not hold the PR,
/// but a run stuck queued forever (no runner) must not exempt every pass,
/// or the loop this module bounds comes back.
pub const PENDING_EXEMPT_HOURS: i64 = 6;

/// Whether pending check runs, given their `started_at` stamps (empty when
/// GitHub sent none), still exempt a pass: at least one started inside
/// [`PENDING_EXEMPT_HOURS`]. A stamp that is missing or unparseable counts
/// as stale, so the exemption stays bounded.
#[must_use]
pub fn pending_exempts(started: &[String], now: DateTime<Utc>) -> bool {
    started.iter().any(|s| {
        DateTime::parse_from_rfc3339(s.trim())
            .is_ok_and(|t| now - t.with_timezone(&Utc) < Duration::hours(PENDING_EXEMPT_HOURS))
    })
}

/// The `lease pr release --skip-reason` of a Judge pass that stood down
/// because the head's CI was still pending (#11972).
pub const SKIP_CI_PENDING: &str = "ci-pending";

/// Whether a release's own skip reason says the pass stood down for pending
/// CI ([`SKIP_CI_PENDING`]), which also exempts it once CI has concluded (but
/// never on stuck CI; module docs). No reason, or one this binary does not
/// know, keeps the default.
#[must_use]
pub fn skipped_for_pending_ci(reason: Option<&str>) -> bool {
    reason.map(str::trim) == Some(SKIP_CI_PENDING)
}

/// The refusal token of a release's skip reason (`gate-refused:<token>`),
/// reduced to `[a-z0-9-]` so it can never break the marker; `unknown` when
/// nothing is left. `None` for any other (or no) reason.
#[must_use]
pub fn refusal_token(reason: Option<&str>) -> Option<String> {
    let token: String = reason?
        .trim()
        .strip_prefix(SKIP_GATE_REFUSED)?
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-')
        .collect();
    Some(if token.is_empty() {
        "unknown".into()
    } else {
        token
    })
}

/// The page size of the check-run and commit-status reads (GitHub's max).
pub const CI_PAGE: usize = 100;

/// The most check-run pages one `checks_pending` reads (#11903). A head with
/// more runs than this is read only this far; what is left unread counts as
/// not pending, the same best-effort answer as an unreadable page.
pub const MAX_CHECK_RUN_PAGES: usize = 5;

/// The `started_at` stamps (empty when absent) of the check runs in one
/// `commits/{sha}/check-runs` page that are not `completed`.
#[must_use]
pub fn pending_check_runs(page: &Value) -> Vec<String> {
    page.get("check_runs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|r| !crate::merge_pr::check_runs_rollup::is_settled(r))
        .map(|r| stamp(r, "started_at"))
        .collect()
}

/// The `created_at` stamps of the `pending` legacy statuses in a
/// `commits/{sha}/status` (combined status) document. The combined `state`
/// alone cannot be used: GitHub reports `pending` for a commit with no
/// statuses at all, and it carries no age to bound the exemption by.
#[must_use]
pub fn pending_statuses(combined: &Value) -> Vec<String> {
    combined
        .get("statuses")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|s| s.get("state").and_then(Value::as_str) == Some("pending"))
        .map(|s| stamp(s, "created_at"))
        .collect()
}

fn stamp(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// How many check runs one page lists.
#[must_use]
pub fn check_runs_listed(page: &Value) -> usize {
    page.get("check_runs")
        .and_then(Value::as_array)
        .map_or(0, Vec::len)
}

/// Whether another check-run page follows `page`, given `read` runs read so
/// far: this page was full and its `total_count` says more remain.
#[must_use]
pub fn more_check_runs(page: &Value, read: usize) -> bool {
    let total = page.get("total_count").and_then(Value::as_u64).unwrap_or(0);
    check_runs_listed(page) == CI_PAGE && (read as u64) < total
}

/// A head's CI as the release reads it (#11972).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CiState {
    /// Something still pending started inside the exemption window
    /// ([`pending_exempts`]).
    Young,
    /// Something is still pending, but every pending run or status is past
    /// the window or has no start stamp: CI that is stuck, not settling.
    Stuck,
    /// Nothing pending was read: CI concluded (or could not be read).
    Settled,
}

impl CiState {
    /// Whether a Judge pass that ended without a verdict at this CI is
    /// exempt from the no-verdict record. By default only young pending CI
    /// exempts. A pass that said it stood down for pending CI
    /// (`--skip-reason ci-pending`) is also exempt once CI has settled since
    /// (the race #11972 fixes), but never on stuck CI: `forge wait-checks`
    /// has no age cap, so stuck CI would exempt every pass, and the PR
    /// planner serves exactly those PRs (#12003); recording them keeps the
    /// loop bounded.
    #[must_use]
    pub fn exempts(self, skipped_for_pending_ci: bool) -> bool {
        match self {
            Self::Young => true,
            Self::Settled => skipped_for_pending_ci,
            Self::Stuck => false,
        }
    }
}

/// Which read of [`ci_state`] a `get` call is, so each can carry its own
/// forge-call-stats op.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CiRead {
    /// One page of `commits/{sha}/check-runs`.
    CheckRuns,
    /// The legacy `commits/{sha}/status`.
    CommitStatus,
}

/// `sha`'s [`CiState`], read through `get(kind, path)` with `path` relative
/// to `repos/{o}/{r}/`: every page of its check runs, up to
/// [`MAX_CHECK_RUN_PAGES`], then its legacy commit statuses (#11903). Stops at
/// the first read that is [`CiState::Young`], so the usual cost is one call;
/// an unreadable read contributes nothing. Required contexts are not read:
/// [`ci_state_required`] with an empty set.
pub fn ci_state(
    sha: &str,
    now: DateTime<Utc>,
    get: impl FnMut(CiRead, &str) -> Option<Value>,
) -> CiState {
    ci_state_required(sha, now, &[], get)
}

/// [`ci_state`], also counting a `required` context (the base branch's
/// required set; empty when unknown) that has no check run and no status on
/// the head as pending (#16721), the way `forge wait-checks` does: it waits
/// on such a context, so a Judge's snapshot of the head reads `TIMEOUT`
/// however long ago the rest of CI concluded. The authorization context
/// ([`REQUIRED_CHECK_CONTEXT`]) is left out as there: it is an output of
/// approval.
///
/// A missing context has no stamp of its own. It is stamped with when CI
/// began on the head, the oldest stamp any check run or status carries, and
/// so is [`CiState::Young`] for [`PENDING_EXEMPT_HOURS`] after that and
/// [`CiState::Stuck`] once past it (a required job behind a path filter that
/// never runs, sky130-ble-baseband PR #301: 46 Judge steps in one day). A
/// head with no CI rows at all keeps today's answer: nothing has registered
/// yet, and that is not evidence of a missing context.
///
/// [`REQUIRED_CHECK_CONTEXT`]: crate::forge_merge_queue::authz::REQUIRED_CHECK_CONTEXT
pub fn ci_state_required(
    sha: &str,
    now: DateTime<Utc>,
    required: &[String],
    mut get: impl FnMut(CiRead, &str) -> Option<Value>,
) -> CiState {
    let base = format!("commits/{sha}/check-runs?per_page={CI_PAGE}");
    let mut stuck = false;
    let mut read = 0;
    let mut seen = Seen::default();
    for page in 1..=MAX_CHECK_RUN_PAGES {
        let path = if page == 1 {
            base.clone()
        } else {
            format!("{base}&page={page}")
        };
        let Some(v) = get(CiRead::CheckRuns, &path) else {
            break;
        };
        let pending = pending_check_runs(&v);
        if pending_exempts(&pending, now) {
            return CiState::Young;
        }
        stuck |= !pending.is_empty();
        seen.rows(&v, "check_runs", "name", "started_at");
        read += check_runs_listed(&v);
        if !more_check_runs(&v, read) {
            break;
        }
    }
    let status = format!("commits/{sha}/status?per_page={CI_PAGE}");
    if let Some(v) = get(CiRead::CommitStatus, &status) {
        let pending = pending_statuses(&v);
        if pending_exempts(&pending, now) {
            return CiState::Young;
        }
        stuck |= !pending.is_empty();
        seen.rows(&v, "statuses", "context", "created_at");
    }
    if seen.misses(required) {
        if pending_exempts(&seen.oldest(), now) {
            return CiState::Young;
        }
        stuck = true;
    }
    if stuck {
        CiState::Stuck
    } else {
        CiState::Settled
    }
}

/// The check names and stamps [`ci_state_required`] read, for the
/// required-context presence test.
#[derive(Default)]
struct Seen {
    names: std::collections::BTreeSet<String>,
    stamps: Vec<DateTime<Utc>>,
}

impl Seen {
    fn rows(&mut self, doc: &Value, list: &str, name: &str, at: &str) {
        for row in doc
            .get(list)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(n) = row.get(name).and_then(Value::as_str) {
                self.names.insert(n.to_string());
            }
            if let Ok(t) = DateTime::parse_from_rfc3339(stamp(row, at).trim()) {
                self.stamps.push(t.with_timezone(&Utc));
            }
        }
    }

    /// Whether some CI row was read and a required context is not among them.
    fn misses(&self, required: &[String]) -> bool {
        use crate::forge_merge_queue::authz::REQUIRED_CHECK_CONTEXT;
        !self.names.is_empty()
            && required
                .iter()
                .any(|c| c != REQUIRED_CHECK_CONTEXT && !self.names.contains(c))
    }

    /// The oldest stamp read, as [`pending_exempts`] takes it (none: empty).
    fn oldest(&self) -> Vec<String> {
        self.stamps
            .iter()
            .min()
            .map(DateTime::to_rfc3339)
            .into_iter()
            .collect()
    }
}

/// The label whose presence means "still waiting for a Judge".
pub const REVIEW_LABEL: &str = "loom:review-requested";

/// Verdict labels: either present means the pass produced a verdict.
const VERDICT_LABELS: [&str; 2] = ["loom:pr", "loom:changes-requested"];

/// Live-claim labels, left out of the digest: they come and go within a pass.
const CLAIM_LABELS: [&str; 2] = ["loom:reviewing", "loom:treating"];

/// Whether the backstop is on, given [`DISABLE_ENV`]'s value.
#[must_use]
pub fn enabled_from(value: Option<&str>) -> bool {
    !value.is_some_and(crate::env_flag::parse_falsy)
}

/// Whether the backstop is on in this process.
#[must_use]
pub fn enabled() -> bool {
    enabled_from(std::env::var(DISABLE_ENV).ok().as_deref())
}

/// The PR's `loom:*` labels, claim labels left out, sorted, `loom:` dropped,
/// comma-joined (`-` when there are none). Space-free by construction.
#[must_use]
pub fn label_digest<S: AsRef<str>>(labels: &[S]) -> String {
    let mut names: Vec<&str> = labels
        .iter()
        .map(AsRef::as_ref)
        .filter(|l| l.starts_with("loom:") && !CLAIM_LABELS.contains(l))
        .filter(|l| !l.contains(char::is_whitespace))
        .map(|l| l.trim_start_matches("loom:"))
        .collect();
    names.sort_unstable();
    names.dedup();
    if names.is_empty() {
        "-".into()
    } else {
        names.join(",")
    }
}

/// Whether a Judge pass releasing now left the PR without a verdict: open,
/// still asking for review, and carrying neither verdict label.
#[must_use]
pub fn ended_without_verdict<S: AsRef<str>>(open: bool, labels: &[S]) -> bool {
    let has = |name: &str| labels.iter().any(|l| l.as_ref() == name);
    open && has(REVIEW_LABEL) && !VERDICT_LABELS.iter().any(|v| has(v))
}

/// The label shape of a protected PR waiting for its independent second
/// review (#16709): approved, held, and asking for no other review — the
/// shape the dispatcher draws a Judge for on another runtime, and the one a
/// second-runtime approval leaves standing. Whether a pass on it still owed
/// the review is the two-runtime proof's answer
/// (`verdict_gate::independent::second_review_debt`).
#[must_use]
pub fn second_review_pending(open: bool, labels: &[String]) -> bool {
    open && crate::verdict_gate::independent::approved_hold_labels(labels)
}

/// Which of a PR's Judge reviews a no-verdict record counts (#17488).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Review {
    /// A review of a PR asking for one (`loom:review-requested`).
    #[default]
    First,
    /// The independent second review of a protected hold (#16709): the PR
    /// already carries one runtime's approval and waits for another's.
    Second,
}

/// The fields a no-verdict release appends to its marker (leading space).
#[must_use]
pub fn released_fields<S: AsRef<str>>(head: &str, labels: &[S]) -> String {
    format!(" head={head} verdict=none labels={}", label_digest(labels))
}

/// The fields a gate-refused release appends (#13135): the no-verdict record
/// plus `refused=<token>` (`token` from [`refusal_token`]).
#[must_use]
pub fn refused_fields<S: AsRef<str>>(head: &str, labels: &[S], token: &str) -> String {
    format!("{} refused={token}", released_fields(head, labels))
}

/// `reason` as a `reaped=` token: `[a-z0-9]` only, so it can never break the
/// marker; `unknown` when nothing is left.
#[must_use]
pub fn reaped_token(reason: &str) -> String {
    let reason: String = reason
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        .collect();
    if reason.is_empty() {
        "unknown".into()
    } else {
        reason
    }
}

/// The fields the daemon's reap of a terminated Judge appends (#11931): the
/// no-verdict record plus `reaped=<reason>`.
#[must_use]
pub fn reaped_fields<S: AsRef<str>>(head: &str, labels: &[S], reason: &str) -> String {
    format!("{} reaped={}", released_fields(head, labels), reaped_token(reason))
}

/// The fields a second review's no-verdict record appends (#17488): the
/// ordinary record with `review=second` added, so every reader can tell the
/// pass that kept a protected merge waiting from an ordinary one.
#[must_use]
pub fn second_review_fields<S: AsRef<str>>(head: &str, labels: &[S]) -> String {
    format!("{} review=second", released_fields(head, labels))
}

/// [`refused_fields`] for a second review (#17488).
#[must_use]
pub fn second_review_refused_fields<S: AsRef<str>>(
    head: &str,
    labels: &[S],
    token: &str,
) -> String {
    format!("{} refused={token} review=second", released_fields(head, labels))
}

/// [`reaped_fields`] for a second review (#17488).
#[must_use]
pub fn second_review_reaped_fields<S: AsRef<str>>(
    head: &str,
    labels: &[S],
    reason: &str,
) -> String {
    format!(
        "{} reaped={} review=second",
        released_fields(head, labels),
        reaped_token(reason)
    )
}

/// The fields a reap of a second review the session never reached appends
/// (#17488): the reason alone. No `verdict=none`, so [`parse`] reads no
/// record and no hold counts it; the PR still says why the lease ended.
#[must_use]
pub fn unattempted_fields(reason: &str) -> String {
    format!(" reaped={}", reaped_token(reason))
}

/// One no-change record: the head and label digest the pass left behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoVerdict {
    pub head: String,
    pub labels: String,
    /// The gate that refused the pass's verdict (`refused=<token>`, #13135);
    /// such a record only cools the PR down briefly.
    pub refused: Option<String>,
    /// Why the role runner ended the pass (`reaped=<reason>`, #11931), when
    /// it did.
    pub reaped: Option<String>,
    /// Whose pass this was. The windowed hold counts [`PassRole::Judge`] only;
    /// the per-head bound ([`no_change_passes`]) counts both.
    pub role: PassRole,
    /// Which Judge review the pass was (#17488); a Doctor's is always
    /// [`Review::First`].
    pub review: Review,
}

/// Parse a comment body's first line as a no-change release record: a Judge
/// no-verdict record or a Doctor no-change one.
#[must_use]
pub fn parse(body: &str) -> Option<NoVerdict> {
    let first = body.lines().next()?;
    let (rest, role) = if let Some(rest) = first.strip_prefix(RELEASED_JUDGE_PREFIX) {
        (rest, PassRole::Judge)
    } else {
        (first.strip_prefix(RELEASED_DOCTOR_PREFIX)?, PassRole::Doctor)
    };
    let rest = rest.trim_end().strip_suffix("-->")?;
    let field = |key: &str| {
        rest.split_whitespace()
            .find_map(|t| t.strip_prefix(key)?.strip_prefix('='))
            .filter(|v| !v.is_empty())
    };
    if field("verdict")? != "none" {
        return None;
    }
    let head = field("head")?;
    if !head.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(NoVerdict {
        head: head.to_ascii_lowercase(),
        labels: field("labels")?.to_string(),
        refused: field("refused").map(str::to_string),
        reaped: field("reaped").map(str::to_string),
        role,
        review: if field("review") == Some("second") {
            Review::Second
        } else {
            Review::First
        },
    })
}

/// Whether a Doctor pass releasing now changed nothing on the PR: open and
/// not parked. What makes a Doctor pass a fix is its **push**, which the
/// caller proves absent by comparing the PR's head with the lease's `head=`;
/// the labels are no evidence of it, because a Doctor that finds nothing to
/// repair may hand the PR straight back to review (`forge doctor-handback`)
/// at the same head. Such a pass is the "nothing to act on" hand-off the
/// per-head bound exists to count. A park (`loom:blocked`) is a real state
/// change — the PR leaves the review queue — and is not counted.
#[must_use]
pub fn doctor_ended_without_change<S: AsRef<str>>(open: bool, labels: &[S]) -> bool {
    open && !labels.iter().any(|l| l.as_ref() == "loom:blocked")
}

/// The fields a Doctor's no-change release appends to its marker: the same
/// shape as a Judge's no-verdict record ([`released_fields`]).
#[must_use]
pub fn doctor_released_fields<S: AsRef<str>>(head: &str, labels: &[S]) -> String {
    released_fields(head, labels)
}

/// The fields a reaped Doctor's no-change pass appends (#11931).
#[must_use]
pub fn doctor_reaped_fields<S: AsRef<str>>(head: &str, labels: &[S], reason: &str) -> String {
    reaped_fields(head, labels, reason)
}

/// Every pass at `head` the per-head bound counts, oldest first: Judge
/// no-verdict records (a gate-refused one excluded, as for the windowed
/// hold) and Doctor no-change records, at any label digest and any age.
#[must_use]
pub fn no_change_passes<'a>(
    records: &'a [(DateTime<Utc>, NoVerdict)],
    head: &str,
) -> Vec<&'a (DateTime<Utc>, NoVerdict)> {
    let head = head.to_ascii_lowercase();
    let mut passes: Vec<_> = records
        .iter()
        .filter(|(_, r)| {
            r.head == head
                && match r.role {
                    PassRole::Judge => r.refused.is_none(),
                    PassRole::Doctor => true,
                }
        })
        .collect();
    passes.sort_by_key(|(at, _)| *at);
    passes
}

/// Whether the per-head bound trips: `passes` already recorded at the head
/// plus the `more` this release writes reach `limit`.
#[must_use]
pub fn reaches_hold(passes: usize, more: usize, limit: usize) -> bool {
    limit > 0 && passes.saturating_add(more) >= limit
}

/// One counted pass, for the hold's evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pass {
    pub role: PassRole,
    /// `no verdict` (Judge) or `no change` (Doctor), with `reaped=<reason>`
    /// appended when the role runner ended the pass, and the review named
    /// when it was a protected hold's second one.
    pub outcome: String,
    pub at: DateTime<Utc>,
    /// The pass was a protected hold's independent second review (#17488).
    pub second_review: bool,
}

impl Pass {
    /// The counted pass a record describes.
    #[must_use]
    pub fn of(at: DateTime<Utc>, record: &NoVerdict) -> Self {
        Self::at(record.role, record.review, record.reaped.as_deref(), at)
    }

    /// The pass a release or a reap is writing: `reaped` names why the role
    /// runner ended it, when it did.
    #[must_use]
    pub fn now(role: PassRole, reaped: Option<&str>, at: DateTime<Utc>) -> Self {
        Self::at(role, Review::First, reaped, at)
    }

    fn at(role: PassRole, review: Review, reaped: Option<&str>, at: DateTime<Utc>) -> Self {
        let mut outcome = match role {
            PassRole::Judge => "no verdict",
            PassRole::Doctor => "no change",
        }
        .to_string();
        if role == PassRole::Judge && review == Review::Second {
            outcome.push_str(" (independent second review)");
        }
        if let Some(reason) = reaped {
            outcome.push_str(&format!(" (reaped={reason})"));
        }
        let second_review = role == PassRole::Judge && review == Review::Second;
        Self {
            role,
            outcome,
            at,
            second_review,
        }
    }
}

/// The rewrite `lease pr backstop-clear` makes to a no-verdict record
/// (#15096): the first line's `verdict=none` token becomes `verdict=cleared`
/// and nothing else changes — the whole first line and the body below it are
/// kept byte-for-byte, so the audit trail (`head=`, `labels=`, `reaped=`,
/// `refused=`) survives. [`parse`] answers `None` for the rewrite, which is
/// the point: every hold reader stops seeing the record. `None` unless
/// [`parse`] saw one (a plain release, an already-cleared record and a
/// non-Judge marker are all left alone).
#[must_use]
pub fn clear_record(body: &str) -> Option<String> {
    parse(body)?;
    let mut lines = body.lines();
    let first = lines.next()?;
    let mut cleared = String::with_capacity(body.len() + 4);
    let mut swapped = false;
    for (i, token) in first.split(' ').enumerate() {
        if i > 0 {
            cleared.push(' ');
        }
        if token == "verdict=none" {
            cleared.push_str("verdict=cleared");
            swapped = true;
        } else {
            cleared.push_str(token);
        }
    }
    if !swapped {
        return None;
    }
    for line in lines {
        cleared.push('\n');
        cleared.push_str(line);
    }
    if body.ends_with('\n') {
        cleared.push('\n');
    }
    Some(cleared)
}

/// The no-verdict record a [`clear_record`] rewrite was made from; `None` for
/// any other body. It holds nothing: it says which pass an operator cleared
/// (#18047).
#[must_use]
pub(crate) fn parse_cleared(body: &str) -> Option<NoVerdict> {
    let first = body.lines().next()?;
    first
        .contains(" verdict=cleared ")
        .then(|| parse(&first.replacen(" verdict=cleared ", " verdict=none ", 1)))?
}

/// When the hold on a PR at `head` with label digest `digest` ends, given its
/// `(when, record)` pairs; `None` when it is not held at `now`.
#[must_use]
pub fn hold_until(
    records: &[(DateTime<Utc>, NoVerdict)],
    head: &str,
    digest: &str,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    hold(records, head, digest, now).map(|(until, _)| until)
}

/// [`hold_until`] plus the refusal token of the record that set the hold,
/// when it is a gate-refusal cool-down (#13135). Gate-refused records are
/// ignored for the count and only hold for [`REFUSED_COOLDOWN_MINUTES`]
/// after the newest one; when both kinds hold, the later end wins (ties go
/// to the ordinary hold).
#[must_use]
pub fn hold(
    records: &[(DateTime<Utc>, NoVerdict)],
    head: &str,
    digest: &str,
    now: DateTime<Utc>,
) -> Option<(DateTime<Utc>, Option<String>)> {
    let window = Duration::hours(WINDOW_HOURS);
    let head = head.to_ascii_lowercase();
    let mut at: Vec<DateTime<Utc>> = Vec::new();
    let mut newest_refused: Option<(DateTime<Utc>, &str)> = None;
    for (when, r) in records {
        // A Doctor's no-change record feeds the per-head bound only
        // (`no_change_passes`); the windowed hold is a Judge's.
        if r.role != PassRole::Judge
            || r.head != head
            || r.labels != digest
            || now - *when >= window
        {
            continue;
        }
        match &r.refused {
            None => at.push(*when),
            Some(token) => {
                if newest_refused.is_none_or(|(w, _)| *when > w) {
                    newest_refused = Some((*when, token));
                }
            }
        }
    }
    at.sort_unstable_by(|a, b| b.cmp(a));
    let ordinary = match at.len() {
        0 => None,
        n if n >= MAX_PER_WINDOW => Some(at[MAX_PER_WINDOW - 1] + window),
        n => Some(at[0] + Duration::hours(COOLDOWN_HOURS[n - 1])),
    };
    let refused = newest_refused
        .map(|(w, t)| (w + Duration::minutes(REFUSED_COOLDOWN_MINUTES), t.to_string()));
    let best = match (ordinary, refused) {
        (Some(o), Some((r, t))) if r > o => (r, Some(t)),
        (Some(o), _) => (o, None),
        (None, Some((r, t))) => (r, Some(t)),
        (None, None) => return None,
    };
    (best.0 > now).then_some(best)
}

type CommentRow<'a> = (u64, DateTime<Utc>, &'a str);

/// The trusted lease and hold rows use the same timestamps and ids as the
/// full comment thread available to the dispatcher.
fn lease_comments(
    rows: &[crate::sweep_registry::step_lease_owner::RoleLeaseRow],
) -> impl Iterator<Item = CommentRow<'_>> + Clone {
    rows.iter()
        .map(|row| (row.id, row.updated_at, row.body.as_str()))
}

/// Read confirmed daemon Judge misses once per host, dispatch and head,
/// including records written before release began coalescing lease rows.
fn release_records<'a>(
    rows: impl Iterator<Item = CommentRow<'a>>,
) -> Vec<(u64, DateTime<Utc>, NoVerdict)> {
    use crate::sweep_registry::step_lease_owner::role_lease_fields;
    use crate::verdict_gate::independent::JUDGE_STEP_PREFIX;

    let mut records: Vec<_> = rows
        .filter_map(|(id, at, body)| Some((id, at, parse(body)?, body)))
        .collect();
    records.sort_unstable_by_key(|(id, at, _, _)| (*at, *id));

    let mut seen = std::collections::HashSet::new();
    records
        .into_iter()
        .filter_map(|(id, at, record, body)| {
            if record.role == PassRole::Judge && record.refused.is_none() {
                if let Some(fields) = role_lease_fields(body) {
                    if fields.sweep.starts_with(JUDGE_STEP_PREFIX)
                        && !seen.insert((fields.host, fields.sweep, record.head.clone()))
                    {
                        return None;
                    }
                }
            }
            Some((id, at, record))
        })
        .collect()
}

pub(crate) fn records_from_lease_rows(
    rows: &[crate::sweep_registry::step_lease_owner::RoleLeaseRow],
) -> Vec<(DateTime<Utc>, NoVerdict)> {
    release_records(lease_comments(rows))
        .into_iter()
        .map(|(_, at, record)| (at, record))
        .collect()
}

fn hold_from_rows<'a, S: AsRef<str>>(
    rows: impl Iterator<Item = CommentRow<'a>> + Clone,
    head: &str,
    labels: &[S],
    now: DateTime<Utc>,
) -> Option<(DateTime<Utc>, Option<String>)> {
    // Once the operator label is gone, the newest hold at this head buys one
    // more look. Earlier records still count toward the per-head bound; only
    // the windowed cooldown starts afresh. Use the id to break timestamp ties
    // when the last pass and the hold were written in the same forge second.
    let cutoff = if human_hold_in(labels).is_none() {
        rows.clone()
            .filter(|(_, _, body)| {
                parse_hold(body).is_some_and(|hold| {
                    head.eq_ignore_ascii_case(&hold.head)
                        && (hold.label_applied || hold.released.is_some())
                })
            })
            .max_by_key(|(id, _, _)| *id)
            .map(|(id, at, _)| (at, id))
    } else {
        None
    };
    let records: Vec<_> = release_records(rows)
        .into_iter()
        .filter(|(id, at, _)| cutoff.is_none_or(|cutoff| (*at, *id) > cutoff))
        .map(|(_, at, record)| (at, record))
        .collect();
    hold(&records, head, &label_digest(labels), now)
}

pub(crate) fn hold_from_lease_rows(
    rows: &[crate::sweep_registry::step_lease_owner::RoleLeaseRow],
    head: &str,
    labels: &[String],
    now: DateTime<Utc>,
) -> Option<(DateTime<Utc>, Option<String>)> {
    hold_from_rows(lease_comments(rows), head, labels, now)
}

/// [`hold_until`] over trusted REST comment objects (`id`, `body`, `updated_at`).
#[must_use]
pub fn hold_from_comments(
    comments: &[Value],
    head: &str,
    labels: &[&str],
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let rows = comments.iter().filter_map(|c| {
        let id = c.get("id").and_then(Value::as_u64).unwrap_or_default();
        let body = c.get("body")?.as_str()?;
        let when = DateTime::parse_from_rfc3339(c.get("updated_at")?.as_str()?).ok()?;
        Some((id, when.with_timezone(&Utc), body))
    });
    hold_from_rows(rows, head, labels, now).map(|(until, _)| until)
}

// ---------------------------------------------------------------------------
// The per-head bound's hold record, CI fingerprint and comment (#15967)
// ---------------------------------------------------------------------------

/// First-line prefix of the hold comment the trip posts.
pub const HOLD_PREFIX: &str = "<!-- loom:no-change-hold ";

/// The hold's `ci=` token when the head's CI could not be read at the trip:
/// only a new head releases such a hold.
pub const CI_UNREADABLE: &str = "-";

/// `released=` tokens: why the daemon (or the operator) lifted the hold.
pub mod released {
    /// The PR's head moved past the held one.
    pub const NEW_HEAD: &str = "new-head";
    /// The head's CI state changed (pending → concluded, or a different
    /// failing set).
    pub const CI_CHANGED: &str = "ci-changed";
    /// `lease pr backstop-clear` rewrote the records.
    pub const CLEARED: &str = "backstop-clear";
}

/// The `hold.transition` reason code of a trip, and the trigger token.
pub const HOLD_REASON_CODE: &str = "no-change-hold";
pub const HOLD_TRIGGER: &str = "lease_pr_release";

/// The hold record: the first line of the trip's comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hold {
    /// The head the passes were counted at.
    pub head: String,
    /// The head's CI fingerprint at the trip ([`HeadCi::fingerprint`]), or
    /// [`CI_UNREADABLE`].
    pub ci: String,
    /// How many passes had been counted when it tripped.
    pub count: usize,
    /// The role of the pass that made it trip.
    pub role: PassRole,
    /// The label write succeeded. Older hold comments predate this receipt.
    pub label_applied: bool,
    /// Set once the hold was lifted (`released=<token>`).
    pub released: Option<String>,
}

/// The marker line of [`Hold`].
#[must_use]
pub fn hold_marker(hold: &Hold) -> String {
    let mut line = format!(
        "{HOLD_PREFIX}head={} ci={}{} count={} role={}",
        hold.head,
        hold.ci,
        if hold.label_applied {
            " applied=true"
        } else {
            ""
        },
        hold.count,
        hold.role.as_str()
    );
    if let Some(why) = &hold.released {
        line.push_str(&format!(" released={why}"));
    }
    line.push_str(" -->");
    line
}

/// Parse a comment body as a hold record: the one line that opens with
/// [`HOLD_PREFIX`]. Unlike a release record the hold comment does not open
/// with its marker — an operator hold opens with its `Operator reason:` line
/// (`label-state-machine.md`) — so the marker is found wherever it stands
/// among the body's lines; the whole comment is a trusted author's, so
/// nothing below its first line can forge one.
#[must_use]
pub fn parse_hold(body: &str) -> Option<Hold> {
    let line = body.lines().find(|l| l.starts_with(HOLD_PREFIX))?;
    let rest = line
        .strip_prefix(HOLD_PREFIX)?
        .trim_end()
        .strip_suffix("-->")?;
    let field = |key: &str| {
        rest.split_whitespace()
            .find_map(|t| t.strip_prefix(key)?.strip_prefix('='))
            .filter(|v| !v.is_empty())
    };
    let head = field("head")?;
    if !head.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let count = field("count")?.parse::<usize>().ok()?;
    let role = match field("role")? {
        "judge" => PassRole::Judge,
        "doctor" => PassRole::Doctor,
        _ => return None,
    };
    Some(Hold {
        head: head.to_ascii_lowercase(),
        ci: field("ci")?.to_string(),
        count,
        role,
        label_applied: field("applied") == Some("true"),
        released: field("released").map(str::to_string),
    })
}

/// The rewrite that lifts a hold record: `released=<why>` is appended to the
/// marker line and nothing else changes. `None` unless [`parse_hold`] saw an
/// unreleased hold (an already-released one is left alone).
#[must_use]
pub fn release_hold(body: &str, why: &str) -> Option<String> {
    if parse_hold(body)?.released.is_some() {
        return None;
    }
    let mut out = String::with_capacity(body.len() + 24);
    let mut rewritten = false;
    for line in body.lines() {
        if !rewritten && line.starts_with(HOLD_PREFIX) {
            out.push_str(line.strip_suffix("-->")?.trim_end());
            out.push_str(&format!(" released={why} -->"));
            rewritten = true;
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    if !rewritten {
        return None;
    }
    if !body.ends_with('\n') {
        out.pop();
    }
    Some(out)
}

/// The daemon's hold that stands on a PR, if any: the newest hold record
/// (highest comment id) among `comments`' `(id, body)` pairs, when it is not
/// yet released — whatever head it names; the caller compares heads. A human
/// lifting the label leaves no trace on the record, so only the newest
/// record counts: an older unreleased one is a hold the daemon already
/// superseded.
#[must_use]
pub fn standing_hold<'a>(
    comments: impl IntoIterator<Item = (u64, &'a str)>,
) -> Option<(u64, Hold)> {
    comments
        .into_iter()
        .filter_map(|(id, body)| parse_hold(body).map(|hold| (id, hold)))
        .max_by_key(|(id, _)| *id)
        .filter(|(_, hold)| hold.released.is_none())
}

/// Why a hold no longer binds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldRelease {
    /// The PR's head moved: every record was counted at the old head.
    NewHead,
    /// The head's CI state changed since the trip: one more look.
    CiChanged,
}

impl HoldRelease {
    /// The `released=` token and the `hold.transition` trigger.
    #[must_use]
    pub fn token(self) -> &'static str {
        match self {
            Self::NewHead => released::NEW_HEAD,
            Self::CiChanged => released::CI_CHANGED,
        }
    }
}

/// Whether the daemon lifts `hold` given the PR's current `head` and the
/// head's CI fingerprint now (`None` when it could not be read: a read
/// failure releases nothing). A hold recorded with [`CI_UNREADABLE`] is
/// released by a new head only.
#[must_use]
pub fn hold_release(hold: &Hold, head: &str, ci: Option<&str>) -> Option<HoldRelease> {
    if hold.released.is_some() {
        return None;
    }
    if !head.eq_ignore_ascii_case(&hold.head) {
        return Some(HoldRelease::NewHead);
    }
    match ci {
        Some(now) if hold.ci != CI_UNREADABLE && now != hold.ci => Some(HoldRelease::CiChanged),
        _ => None,
    }
}

/// The failing check-run conclusions of the per-head bound's fingerprint:
/// a settled run fails unless it succeeded, was skipped or was neutral. A
/// `cancelled` or `timed_out` run (a batch that hit its time cap) is red.
const PASSING_CONCLUSIONS: [&str; 3] = ["success", "skipped", "neutral"];

/// The most failing checks a fingerprint lists.
pub const MAX_FAILING_CHECKS: usize = 20;

/// What the head's CI looked like when a hold tripped or was checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadCi {
    /// `p0`/`p1` (nothing pending / something pending) and a digest of the
    /// failing checks: equal exactly when the CI state is the same.
    pub fingerprint: String,
    /// Something at the head is still running or queued.
    pub pending: bool,
    /// The failing check runs (`name=conclusion`) and commit statuses
    /// (`status:<context>=<state>`), sorted, at most [`MAX_FAILING_CHECKS`].
    pub failing: Vec<String>,
}

impl HeadCi {
    /// The checks seen at the head, for the hold's comment.
    #[must_use]
    pub fn describe(&self) -> String {
        let mut out = if self.pending {
            "CI pending at this head".to_string()
        } else {
            "CI concluded at this head".to_string()
        };
        match self.failing.len() {
            0 => out.push_str("; nothing failing"),
            n => {
                out.push_str(&format!("; failing ({n}): "));
                out.push_str(
                    &self
                        .failing
                        .iter()
                        .map(|c| format!("`{c}`"))
                        .collect::<Vec<_>>()
                        .join(", "),
                );
            }
        }
        out
    }
}

/// `sha`'s CI as a [`HeadCi`], read through `get(kind, path)` like
/// [`ci_state`]: every check-run page up to [`MAX_CHECK_RUN_PAGES`], then the
/// legacy commit statuses. `None` when the first page cannot be read.
pub fn head_ci(sha: &str, mut get: impl FnMut(CiRead, &str) -> Option<Value>) -> Option<HeadCi> {
    let base = format!("commits/{sha}/check-runs?per_page={CI_PAGE}");
    let mut failing: Vec<String> = Vec::new();
    let mut pending = false;
    let mut read = 0;
    for page in 1..=MAX_CHECK_RUN_PAGES {
        let path = if page == 1 {
            base.clone()
        } else {
            format!("{base}&page={page}")
        };
        let v = get(CiRead::CheckRuns, &path)?;
        for run in v
            .get("check_runs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if !crate::merge_pr::check_runs_rollup::is_settled(run) {
                pending = true;
                continue;
            }
            let conclusion = stamp(run, "conclusion");
            if !PASSING_CONCLUSIONS.contains(&conclusion.as_str()) {
                failing.push(format!("{}={conclusion}", stamp(run, "name")));
            }
        }
        read += check_runs_listed(&v);
        if !more_check_runs(&v, read) {
            break;
        }
    }
    let status = format!("commits/{sha}/status?per_page={CI_PAGE}");
    if let Some(v) = get(CiRead::CommitStatus, &status) {
        for s in v
            .get("statuses")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            match s.get("state").and_then(Value::as_str) {
                Some("success") => {}
                Some("pending") => pending = true,
                Some(state) => failing.push(format!("status:{}={state}", stamp(s, "context"))),
                None => {}
            }
        }
    }
    failing.sort_unstable();
    failing.dedup();
    failing.truncate(MAX_FAILING_CHECKS);
    let digest = hex(&failing.join("\n"));
    Some(HeadCi {
        fingerprint: format!("p{}:{digest}", u8::from(pending)),
        pending,
        failing,
    })
}

/// The first 16 hex chars of `text`'s SHA-256 digest.
fn hex(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))[..16].to_string()
}

/// The operator's reason, posted before the label write. The same comment
/// receives the hold record and evidence when the write succeeds.
pub(crate) fn hold_reason(hold: &Hold) -> String {
    format!(
        "Operator reason: decision — {} review passes at head `{:.12}` changed nothing on this PR. \
         Requesting an operator decision before another review.",
        hold.count, hold.head
    )
}

/// The comment a trip posts: the operator's reason line first (a
/// `label-state-machine.md` "Routing to a human" hold), then the hold
/// record, then the evidence — the count, each pass's role, outcome and
/// time, and the checks seen at the head.
#[must_use]
pub fn hold_comment(hold: &Hold, passes: &[Pass], ci: Option<&HeadCi>, limit: usize) -> String {
    let short: String = hold.head.chars().take(12).collect();
    let mut out = format!("{}\n\n{}\n\n", hold_reason(hold), hold_marker(hold));
    out.push_str(&format!(
        "**Held for the operator (#15967).** {count} review {passes} at head `{short}` ended \
         without a change to this PR, so Judge and Doctor are not drawn for it again until \
         something changes.\n\n",
        count = passes.len(),
        passes = if passes.len() == 1 { "pass" } else { "passes" },
    ));
    out.push_str("| # | Role | Outcome | At |\n|---|---|---|---|\n");
    for (i, pass) in passes.iter().enumerate() {
        out.push_str(&format!(
            "| {} | {} | {} | {} |\n",
            i + 1,
            pass.role.as_str(),
            pass.outcome,
            pass.at.to_rfc3339()
        ));
    }
    if passes.iter().any(|p| p.second_review) {
        out.push_str(&format!(
            "\n**Independent second review stalled (#16709).** This PR is held for a protected \
             merge: head `{short}` carries one runtime's approval and needs another's before it \
             can merge. The passes above marked *independent second review* were drawn for that \
             second approval and ended without a verdict, so the merge keeps waiting. Check the \
             runtime that keeps failing — its session's `loom-daemon`, its provider — before \
             removing the hold; a bound approval from a second runtime ends the review on its \
             own.\n"
        ));
    }
    out.push_str(&format!(
        "\n{}\n\n",
        ci.map_or_else(
            || "CI at this head could not be read when the hold tripped.".to_string(),
            HeadCi::describe
        )
    ));
    out.push_str(&format!(
        "Options, best first:\n\n\
         1. **Fix the cause, then remove `loom:operator`.** The passes above name what they \
         saw (a red check on `main`, CI that never settles, a gate that cannot read): with the \
         cause fixed the next pass reaches a verdict.\n\
         2. **Push a change.** A new head releases this hold by itself, and the count starts \
         again at the new head.\n\
         3. **Remove `loom:operator` for one more look.** If that pass changes nothing again, \
         the hold returns.\n\n\
         The hold also lifts by itself when this head's CI state changes (pending to concluded, \
         or a different failing check set): that buys exactly one more look. Time alone never \
         releases it. Threshold: `hyperparameters.rework.noChangePassesPerHead` (default \
         {DEFAULT_NO_CHANGE_PASSES}; currently {limit}).\n",
    ));
    out
}

// ---------------------------------------------------------------------------
// Unreplaced cancellations (#17037)
// ---------------------------------------------------------------------------

/// First-line prefix of the record a Judge's `ci-pending` release posts as it
/// spends a head's one rerun ([`rerun_record`]).
pub const RERUN_PREFIX: &str = "<!-- loom:judge-ci-rerun ";

/// One check run that ended `cancelled` with nothing replacing it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Cancelled {
    /// The check's name.
    pub name: String,
    /// The Actions run the check belongs to, when its URL names one; `None`
    /// for a check no rerun can address.
    pub run_id: Option<String>,
}

/// The unreplaced completed cancellations on a head: `Some` only when every
/// check-run row in `pages` (one commit's check-run pages, in order) and
/// every legacy status in `status` is settled, none fails, and a `cancelled`
/// row names a check that no passing row of the same name replaced. Sorted.
///
/// Anything else is `None`: a queued or running row — a replacement for a
/// cancellation included — is the pending-CI handback; a failing one, the
/// literal `timed_out` conclusion too, is the red path; and a read that fell
/// short of the forge's `total_count` could hide either. An unreadable legacy
/// status (`None`) contributes nothing, as it does for [`ci_state`].
pub fn cancelled_only(pages: &[Value], status: Option<&Value>) -> Option<Vec<Cancelled>> {
    if pages.is_empty() {
        return None;
    }
    let mut read = 0usize;
    let mut passing: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut cancelled: Vec<Cancelled> = Vec::new();
    for page in pages {
        for row in page.get("check_runs").and_then(Value::as_array)? {
            if !crate::merge_pr::check_runs_rollup::is_settled(row) {
                return None;
            }
            let name = crate::forge_wait_checks::verdict::name_of(row);
            match row.get("conclusion").and_then(Value::as_str) {
                Some("cancelled") => cancelled.push(Cancelled {
                    name,
                    run_id: run_id_of(row),
                }),
                Some("success" | "neutral" | "skipped") => {
                    passing.insert(name);
                }
                _ => return None,
            }
        }
        read += check_runs_listed(page);
    }
    // A listing short of the forge's own `total_count` — a page that could
    // not be read, or the page cap — is no answer.
    let total = pages.last()?.get("total_count").and_then(Value::as_u64)?;
    if (read as u64) < total {
        return None;
    }
    if let Some(statuses) = status
        .and_then(|s| s.get("statuses"))
        .and_then(Value::as_array)
    {
        let listed = statuses.len() as u64;
        if status
            .and_then(|s| s.get("total_count"))
            .and_then(Value::as_u64)
            .is_some_and(|t| t > listed)
        {
            return None;
        }
        if statuses
            .iter()
            .any(|s| s.get("state").and_then(Value::as_str) != Some("success"))
        {
            return None;
        }
    }
    cancelled.retain(|c| !passing.contains(&c.name));
    cancelled.sort();
    cancelled.dedup();
    (!cancelled.is_empty()).then_some(cancelled)
}

/// The Actions run a check-run row belongs to, from its `details_url` or its
/// `html_url` (`…/actions/runs/<id>/job/<job>`).
fn run_id_of(row: &Value) -> Option<String> {
    ["details_url", "html_url"].iter().find_map(|key| {
        row.get(key)
            .and_then(Value::as_str)
            .and_then(crate::forge_wait_checks::verdict::actions_run_id)
    })
}

/// The record line a release posts as it spends `head`'s one rerun
/// ([`RERUN_PREFIX`]): the head, and the runs it asked for (`-` when no run
/// was addressable).
#[must_use]
pub fn rerun_record(head: &str, runs: &[String]) -> String {
    let runs = if runs.is_empty() {
        "-".to_string()
    } else {
        runs.join(",")
    };
    format!("{RERUN_PREFIX}sha={head} runs={runs} -->")
}

/// Whether a **trusted** comment body is the rerun record for `head`
/// ([`rerun_record`]). Only the comment's own first line counts.
#[must_use]
pub fn rerun_requested(body: &str, head: &str) -> bool {
    let sha = format!("sha={head}");
    body.lines().next().is_some_and(|line| {
        line.strip_prefix(RERUN_PREFIX)
            .and_then(|rest| rest.trim_end().strip_suffix("-->"))
            .is_some_and(|rest| {
                rest.split_whitespace()
                    .any(|t| t.eq_ignore_ascii_case(&sha))
            })
    })
}

#[cfg(test)]
#[path = "judge_backstop/tests.rs"]
mod tests;
