//! One record per session image roll outcome (#17720).
//!
//! After a daemon roll the only trace of a private seat's move onto the new
//! release image was the daemon's local log: a deferral, a failed pull, a
//! replacement that was rolled back — none of it reached the store, and
//! `loom.codex_session.state` could not say which image a seat ran. This
//! module is the record: every path that decides a seat's image (the
//! reconciler's version-skew recreate of a host-mounted seat, a private
//! seat's image roll, the replacement, its rollback and the recovery of an
//! interrupted roll) emits exactly one `loom.codex_session.image_rolls` point
//! per outcome, labelled by the seat (`account`, `container`), the outcome
//! and a closed reason, the image version the seat ran (`version`) and the
//! one the roll targeted (`expected`), and what the seat kept (`volume`,
//! `profile`, `credential`).
//!
//! **Bounded.** A deferral, a backoff or a refusal that stands across
//! reconcile passes is one event: a standing record whose `(outcome, reason,
//! version, expected)` is the one already recorded for that container is
//! dropped, so nothing is emitted on every pass. A roll that changed the
//! seat, or failed at its stop boundary, is an event every time it happens.
//! The memory is the last key per container, process-wide in production; test
//! builds keep it per thread, so parallel tests never deduplicate each other.
//!
//! **No secret, path or login.** Image values are versions (a tag or a
//! digest), never a repository; the seat is its pool name and container name
//! as every `loom.codex_session.*` gauge already exports it; the credential
//! is an existence check.

use std::collections::HashMap;

use crate::telemetry::ops::{MetricName, MetricPoint};
use crate::tokens_pool::session_image::image_version;

/// Whether a seat kept something through a roll attempt. A check that could
/// not run reads `Unknown`, never `Present`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    Present,
    Absent,
    Unknown,
}

impl Check {
    /// `Present` or `Absent` for an answer, `Unknown` for none.
    #[must_use]
    pub fn of(answer: Option<bool>) -> Self {
        match answer {
            Some(true) => Self::Present,
            Some(false) => Self::Absent,
            None => Self::Unknown,
        }
    }

    /// The closed label vocabulary.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Present => "present",
            Self::Absent => "absent",
            Self::Unknown => "unknown",
        }
    }
}

/// What a seat kept through a roll attempt: its private volume, its profile
/// and its credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RollChecks {
    pub volume: Check,
    pub profile: Check,
    pub credential: Check,
}

impl RollChecks {
    /// Nothing was checked.
    pub const UNKNOWN: Self = Self {
        volume: Check::Unknown,
        profile: Check::Unknown,
        credential: Check::Unknown,
    };

    /// With the credential check: whether `profile` still holds its
    /// `auth.json` (by existence only).
    #[must_use]
    pub fn with_credential(mut self, profile: &std::path::Path) -> Self {
        self.credential =
            Check::of(crate::tokens_pool::account_lifecycle::auth_file_present(profile));
        self
    }
}

/// How a roll attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RollOutcome {
    /// The seat was recreated from the expected image.
    Rolled,
    /// Nothing was done this pass; the roll is re-checked on a later one.
    Deferred,
    /// The attempt errored. A replacement that failed is distinguishable by
    /// its reason: original restored, or rollback failed.
    Failed,
    /// Nothing will be done: the seat runs an image the roll never replaces.
    Kept,
}

impl RollOutcome {
    /// The closed `outcome` label vocabulary.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rolled => "rolled",
            Self::Deferred => "deferred",
            Self::Failed => "failed",
            Self::Kept => "kept",
        }
    }
}

/// Why a roll attempt ended as it did: the closed `reason` label vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RollReason {
    // ---- rolled -----------------------------------------------------------
    /// A private seat was recreated from the release image against its
    /// existing volume and profile (#14112).
    ImageRoll,
    /// A host-mounted seat was recreated from the image pinned to the host
    /// version because its in-container daemon was older (#11727).
    DaemonSkew,
    /// The verified replacement of an interrupted roll was committed.
    InterruptedFinished,
    // ---- deferred ---------------------------------------------------------
    /// A job, a worker or a lifecycle command is using the seat.
    Busy,
    /// The seat changed, or stopped being provably idle, between two looks.
    Changed,
    /// The dispatch lock could not be created, opened or queried.
    LockUnknown,
    /// The expected image is neither local nor pullable; the pull is retried
    /// on a backoff (#13493, #16053).
    ImageUnavailable,
    /// This pass's per-host limit of rolls onto the configured
    /// `accounts.session.image` was spent; re-checked next pass (#17632).
    HostLimit,
    // ---- failed -----------------------------------------------------------
    /// The replacement failed and the original was restored and verified
    /// running.
    ReplacementRestored,
    /// An interrupted roll was undone: its original restored and verified.
    InterruptedRestored,
    /// The replacement failed and restoring the original failed too: the
    /// seat is not verified.
    RollbackFailed,
    /// Restoring the original of an interrupted roll failed.
    InterruptedRestoreFailed,
    /// A host-mounted seat was stopped and removed for its roll, and its
    /// recreate failed: nothing restores it, the next pass recreates it.
    RecreateFailed,
    /// An error before the seat was touched (validation, a Docker read, a
    /// refused extra mount or mirror bind).
    PreflightFailed,
    // ---- kept -------------------------------------------------------------
    /// The seat runs a recorded override image (#14019, #14451).
    OverrideImage,
    /// The seat runs an image outside the stock repositories.
    ExplicitImage,
    /// The seat runs a newer release than the target: never downgraded.
    NewerRelease,
    /// A recreate against the seat's workspace would be refused.
    RecreateRefused,
    /// The pinned image would carry an older daemon than the seat's.
    DowngradeRefused,
}

impl RollReason {
    /// The closed `reason` label vocabulary.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ImageRoll => "image_roll",
            Self::DaemonSkew => "daemon_skew",
            Self::InterruptedFinished => "interrupted_finished",
            Self::Busy => "busy",
            Self::Changed => "changed",
            Self::LockUnknown => "lock_unknown",
            Self::ImageUnavailable => "image_unavailable",
            Self::HostLimit => "host_limit",
            Self::ReplacementRestored => "replacement_restored",
            Self::InterruptedRestored => "interrupted_restored",
            Self::RollbackFailed => "rollback_failed",
            Self::InterruptedRestoreFailed => "interrupted_restore_failed",
            Self::RecreateFailed => "recreate_failed",
            Self::PreflightFailed => "preflight_failed",
            Self::OverrideImage => "override_image",
            Self::ExplicitImage => "explicit_image",
            Self::NewerRelease => "newer_release",
            Self::RecreateRefused => "recreate_refused",
            Self::DowngradeRefused => "downgrade_refused",
        }
    }
}

/// One roll outcome, as it is exported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollRecord {
    pub account: String,
    pub container: String,
    pub outcome: RollOutcome,
    pub reason: RollReason,
    /// The image version the seat ran; `unknown` when it was not read.
    pub version: String,
    /// The image version the roll targeted.
    pub expected: String,
    pub checks: RollChecks,
}

impl RollRecord {
    /// The `loom.codex_session.image_rolls` point of this record. Pure.
    #[must_use]
    pub fn point(&self) -> MetricPoint {
        MetricPoint::int(MetricName::CodexSessionImageRolls, 1)
            .label("account", self.account.clone())
            .label("container", self.container.clone())
            .label("outcome", self.outcome.as_str())
            .label("reason", self.reason.as_str())
            .label("version", self.version.clone())
            .label("expected", self.expected.clone())
            .label("volume", self.checks.volume.as_str())
            .label("profile", self.checks.profile.as_str())
            .label("credential", self.checks.credential.as_str())
    }

    /// Whether the same record on a later pass would say nothing new: a
    /// standing deferral or a kept seat, or a failure that recurs before the
    /// seat is touched. A roll or a failure at the stop boundary happens once
    /// per image pair, and is recorded each time it happens.
    fn recurring(&self) -> bool {
        matches!(self.outcome, RollOutcome::Deferred | RollOutcome::Kept)
            || matches!(
                self.reason,
                RollReason::PreflightFailed | RollReason::InterruptedRestoreFailed
            )
    }

    fn key(&self) -> Key {
        (self.outcome, self.reason, self.version.clone(), self.expected.clone())
    }
}

/// What makes a record a repeat of the last one for the same container.
type Key = (RollOutcome, RollReason, String, String);

/// The last recorded key per container (see the module docs).
#[cfg(not(test))]
static LAST: std::sync::OnceLock<std::sync::Mutex<HashMap<String, Key>>> =
    std::sync::OnceLock::new();
#[cfg(test)]
thread_local! {
    static LAST: std::cell::RefCell<HashMap<String, Key>> =
        std::cell::RefCell::new(HashMap::new());
}

/// Whether `key` is the record already last emitted for `container`, and
/// make it the last one either way.
fn repeated(container: &str, key: &Key) -> bool {
    let repeated = |previous: Option<Key>| previous.as_ref() == Some(key);
    #[cfg(not(test))]
    {
        let mut last = LAST
            .get_or_init(|| std::sync::Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        repeated(last.insert(container.to_owned(), key.clone()))
    }
    #[cfg(test)]
    {
        LAST.with(|last| repeated(last.borrow_mut().insert(container.to_owned(), key.clone())))
    }
}

/// Export one roll outcome: one `loom.codex_session.image_rolls` point. An
/// outcome that can stand across passes (a deferral, a kept seat, or a
/// failure that recurs before the seat is touched) repeats nothing while it
/// is unchanged; a roll that changed the seat, or failed at its stop
/// boundary, is an event every time.
pub fn record(rec: RollRecord) {
    if rec.recurring() && repeated(&rec.container, &rec.key()) {
        return;
    }
    super::emit_metrics(vec![rec.point()]);
}

/// A host-mounted seat's checks: it has no private volume (unknown, never
/// present); its profile is its account's directory, its credential the
/// `auth.json` in it.
#[must_use]
pub fn host_mounted_checks(profile: &std::path::Path) -> RollChecks {
    RollChecks {
        volume: Check::Unknown,
        profile: Check::of(std::fs::metadata(profile).ok().map(|meta| meta.is_dir())),
        credential: Check::of(crate::tokens_pool::account_lifecycle::auth_file_present(profile)),
    }
}

/// The records of one roll attempt on one seat: what the seat was last seen
/// running and keeping, and whether an outcome was already recorded.
#[derive(Debug)]
pub struct RollNotes {
    account: String,
    container: String,
    /// The image version the roll targets.
    expected: String,
    /// The image version the seat was last seen on.
    version: Option<String>,
    checks: RollChecks,
    recorded: bool,
}

impl RollNotes {
    /// Notes for a roll of `container` (`account`'s seat) onto `expected`.
    pub fn new(account: &str, container: &str, expected: &str) -> Self {
        Self {
            account: account.to_owned(),
            container: container.to_owned(),
            expected: image_version(expected).to_owned(),
            version: None,
            checks: RollChecks::UNKNOWN,
            recorded: false,
        }
    }

    /// The seat was seen running `image`, keeping `checks`.
    pub fn on(&mut self, image: &str, checks: RollChecks) {
        self.version = Some(image_version(image).to_owned());
        self.checks = checks;
    }

    /// Record a deferral with what the seat was last seen keeping.
    pub fn deferred(&mut self, reason: RollReason) {
        self.emit(RollOutcome::Deferred, reason, self.checks);
    }

    /// Record that the seat is kept on the image it runs.
    pub fn kept(&mut self, reason: RollReason) {
        self.emit(RollOutcome::Kept, reason, self.checks);
    }

    /// Record an error with what the seat was last seen keeping.
    pub fn failed(&mut self, reason: RollReason) {
        self.emit(RollOutcome::Failed, reason, self.checks);
    }

    /// Record a completed roll: the seat now keeps `checks`.
    pub fn rolled(&mut self, reason: RollReason, checks: RollChecks) {
        self.emit(RollOutcome::Rolled, reason, checks);
    }

    /// Record an outcome with explicit checks (a rollback that failed
    /// verifies nothing).
    pub fn emit(&mut self, outcome: RollOutcome, reason: RollReason, checks: RollChecks) {
        self.recorded = true;
        record(RollRecord {
            account: self.account.clone(),
            container: self.container.clone(),
            outcome,
            reason,
            version: self.version.clone().unwrap_or_else(|| "unknown".to_owned()),
            expected: self.expected.clone(),
            checks,
        });
    }

    /// Whether this attempt already recorded an outcome, so a caller folding
    /// its error records no second one.
    #[must_use]
    pub fn recorded(&self) -> bool {
        self.recorded
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::observability::ops::capture::capture;

    fn rec(outcome: RollOutcome, reason: RollReason, version: &str) -> RollRecord {
        RollRecord {
            account: "alice".into(),
            container: "loom-codex-session-alice".into(),
            outcome,
            reason,
            version: version.into(),
            expected: "0.20.160".into(),
            checks: RollChecks {
                volume: Check::Present,
                profile: Check::Present,
                credential: Check::Unknown,
            },
        }
    }

    #[test]
    fn a_point_carries_the_seat_the_outcome_both_versions_and_the_checks() {
        let point = rec(RollOutcome::Rolled, RollReason::ImageRoll, "latest").point();
        assert_eq!(point.name, MetricName::CodexSessionImageRolls);
        assert_eq!(point.name.as_str(), "loom.codex_session.image_rolls");
        let labels: std::collections::BTreeMap<&str, &str> = point
            .labels
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        assert_eq!(
            labels,
            [
                ("account", "alice"),
                ("container", "loom-codex-session-alice"),
                ("outcome", "rolled"),
                ("reason", "image_roll"),
                ("version", "latest"),
                ("expected", "0.20.160"),
                ("volume", "present"),
                ("profile", "present"),
                ("credential", "unknown"),
            ]
            .into_iter()
            .collect()
        );
        assert_eq!(point.value, crate::telemetry::ops::MetricValue::Int(1));
        assert!(point
            .labels
            .keys()
            .all(|k| crate::telemetry::ops::OPS_METRIC_LABEL_KEYS.contains(&k.as_str())));
        assert_eq!(point.labels.len(), 9);
    }

    #[test]
    fn every_outcome_and_reason_is_a_snake_case_token() {
        for token in [
            RollOutcome::Rolled.as_str(),
            RollOutcome::Deferred.as_str(),
            RollOutcome::Failed.as_str(),
            RollOutcome::Kept.as_str(),
        ] {
            assert!(token.chars().all(|c| c.is_ascii_lowercase() || c == '_'), "{token}");
        }
        for token in [
            RollReason::ImageRoll,
            RollReason::DaemonSkew,
            RollReason::InterruptedFinished,
            RollReason::InterruptedRestored,
            RollReason::Busy,
            RollReason::Changed,
            RollReason::LockUnknown,
            RollReason::ImageUnavailable,
            RollReason::HostLimit,
            RollReason::ReplacementRestored,
            RollReason::RollbackFailed,
            RollReason::InterruptedRestoreFailed,
            RollReason::RecreateFailed,
            RollReason::PreflightFailed,
            RollReason::OverrideImage,
            RollReason::ExplicitImage,
            RollReason::NewerRelease,
            RollReason::RecreateRefused,
            RollReason::DowngradeRefused,
        ]
        .iter()
        .map(|reason| reason.as_str())
        {
            assert!(token.chars().all(|c| c.is_ascii_lowercase() || c == '_'), "{token}");
        }
        for token in [Check::Present, Check::Absent, Check::Unknown] {
            assert!(token.as_str().chars().all(|c| c.is_ascii_lowercase()));
        }
    }

    #[test]
    fn a_standing_outcome_is_recorded_once_and_a_new_one_again() {
        let mut notes = RollNotes::new("alice", "loom-codex-session-alice", RELEASE);
        notes.on(":latest", RollChecks::UNKNOWN);
        let (_, first) = capture(|| notes.deferred(RollReason::Busy));
        assert_eq!(first.metrics.len(), 1, "the first deferral is one event");
        let (_, again) = capture(|| notes.deferred(RollReason::Busy));
        assert!(again.metrics.is_empty(), "the same deferral on a later pass is not a new event");
        let (_, changed) = capture(|| notes.deferred(RollReason::Changed));
        assert_eq!(changed.metrics.len(), 1, "a new reason is a new event");
        let (_, rolled) = capture(|| {
            notes.rolled(RollReason::ImageRoll, RollChecks::UNKNOWN);
        });
        assert_eq!(rolled.metrics.len(), 1);
        assert_eq!(rolled.metrics[0].labels["outcome"], "rolled");
        assert_eq!(rolled.metrics[0].labels["version"], "latest");
        assert!(notes.recorded());
    }

    #[test]
    fn a_roll_is_an_event_every_time_it_happens() {
        let mut notes = RollNotes::new("alice", "loom-codex-session-alice", RELEASE);
        notes.on(LATEST, RollChecks::UNKNOWN);
        for _ in 0..2 {
            let (_, captured) =
                capture(|| notes.rolled(RollReason::ImageRoll, RollChecks::UNKNOWN));
            assert_eq!(captured.metrics.len(), 1, "a roll is never deduplicated");
        }
        // A failure at the stop boundary is an event too, each time.
        for _ in 0..2 {
            let (_, captured) = capture(|| notes.failed(RollReason::RollbackFailed));
            assert_eq!(captured.metrics.len(), 1);
        }
        // A failure before the seat is touched recurs every pass: once.
        let (_, first) = capture(|| notes.failed(RollReason::PreflightFailed));
        assert_eq!(first.metrics.len(), 1);
        let (_, again) = capture(|| notes.failed(RollReason::PreflightFailed));
        assert!(again.metrics.is_empty());
    }

    #[test]
    fn an_unread_running_image_reads_unknown() {
        let mut notes = RollNotes::new("alice", "loom-codex-session-alice", RELEASE);
        let (_, captured) = capture(|| notes.kept(RollReason::OverrideImage));
        assert_eq!(captured.metrics[0].labels["version"], "unknown");
        assert_eq!(captured.metrics[0].labels["expected"], "0.20.160");
        assert_eq!(captured.metrics[0].labels["volume"], "unknown");
        assert_eq!(captured.metrics[0].labels["credential"], "unknown");
    }

    const RELEASE: &str = "ghcr.io/2amlogic/loom-worker-session:0.20.160";
    const LATEST: &str = "ghcr.io/2amlogic/loom-worker-session:latest";
}
