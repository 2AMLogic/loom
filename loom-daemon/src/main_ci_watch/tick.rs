//! One step of every open watch: the state machine over the [`Forge`] seam.
//!
//! [`step`] is called once per tick for each non-terminal watch and does
//! exactly one step: it reads what it needs, decides, and persists the
//! decision before anything that could be repeated happens. That ordering is
//! what makes retries and restarts safe — a step that crashed after a
//! push, a PR creation or a merge is re-derived from the forge on the next
//! tick (`create` asks for the branch and the PR before building either, and
//! records the head it built before pushing it, so it adopts only a branch at
//! that head; `land_pr` reads the revert PR, and merges it only at that
//! head), and an action the record says completed is never done again.
//!
//! | state | reads | next |
//! |---|---|---|
//! | `Registered` | the PR | `Watching` once it merged at the registered head (`tie`); `Abandoned` if it will not |
//! | `Watching` | the landed commit's required CI | `Green`, `Reverting` on red, `Unresolved` past the window (`judge`) |
//! | `Reverting` | the revert branch / PR / its CI | `Reverted` once landed; `Unresolved` on a conflict, a refusal, or past the window |
//!
//! Every forge and git call goes through [`Forge`]; the live binding is
//! [`super::forge::GhForge`] and the tests script a fake.

use chrono::{DateTime, Utc};

use super::record::{Landed, Revert, Store, Watch, WatchState};
use super::revert::{self, ConstructError};
use super::telemetry::{self, Event};
use super::verdict::CiVerdict;
use crate::forge_wait_checks::requirements::RequiredCheck;

/// Consecutive failed required-context lookups before the watch gives up.
pub const MAX_REQUIRED_FAILURES: u32 = 5;
/// Failed construction, push and PR-creation attempts before the revert is
/// surfaced. Each is a tick, so a transient failure gets a real retry.
pub const MAX_REVERT_ATTEMPTS: u32 = 5;
/// Consecutive refused merge calls before the revert is surfaced.
pub const MAX_MERGE_REFUSALS: u32 = 3;
/// The label that puts the revert PR in front of a Judge, in a repository
/// whose merge queue requires one before anything lands.
pub const REVIEW_LABEL: &str = "loom:review-requested";
/// The opening text of the notice marker ([`notice_marker`] renders it).
pub const NOTICE_OPEN: &str = "<!-- loom:main-ci-watch ";

/// The hold labels a human uses to stop an agent from touching an item
/// (`label-state-machine.md`, "The three holds"): the watch never merges a
/// revert PR carrying one, nor one whose labels it could not read.
pub const HOLD_LABELS: &[&str] = &["loom:frozen", "loom:operator"];

/// Where a PR is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullState {
    Open,
    Merged,
    Closed,
}

/// What one read of a PR established.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullFacts {
    pub state: PullState,
    /// `head.sha`, lower-cased.
    pub head: String,
    /// `merge_commit_sha` once merged, else empty.
    pub merge_commit: String,
    /// `merged_at`, RFC 3339.
    pub merged_at: String,
    /// `base.ref`; empty when the document does not carry one, which no
    /// revert PR's base ever equals.
    pub base: String,
    /// The PR's label names; `None` when the document carries no readable
    /// label list, which no merge treats as "no holds".
    pub labels: Option<Vec<String>>,
}

impl PullFacts {
    /// Read one `GET repos/{o}/{r}/pulls/{n}` document. `None` when a field
    /// the tie depends on is missing or of another shape: a PR whose head
    /// or merged state cannot be read is not a fact.
    #[must_use]
    pub fn from_json(v: &serde_json::Value) -> Option<Self> {
        use serde_json::Value;
        let merged = v.get("merged").and_then(Value::as_bool)?;
        let head = v.pointer("/head/sha").and_then(Value::as_str)?;
        let state = if merged {
            PullState::Merged
        } else {
            match v.get("state").and_then(Value::as_str)? {
                "open" => PullState::Open,
                "closed" => PullState::Closed,
                _ => return None,
            }
        };
        Some(Self {
            state,
            head: head.to_ascii_lowercase(),
            merge_commit: v
                .get("merge_commit_sha")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase(),
            merged_at: v
                .get("merged_at")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            base: v
                .pointer("/base/ref")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            labels: v.get("labels").and_then(Value::as_array).and_then(|rows| {
                rows.iter()
                    .map(|l| l.get("name").and_then(Value::as_str).map(str::to_string))
                    .collect()
            }),
        })
    }

    /// The hold that stops a merge of this PR, if any: a `loom:frozen` or
    /// `loom:operator*` label, or a label list that could not be read.
    #[must_use]
    pub fn hold(&self) -> Option<String> {
        let Some(labels) = &self.labels else {
            return Some("its labels could not be read".to_string());
        };
        labels
            .iter()
            .find(|l| {
                HOLD_LABELS
                    .iter()
                    .any(|h| l.as_str() == *h || l.starts_with(&format!("{h}-")))
            })
            .map(|l| format!("it carries `{l}`"))
    }
}

/// What one merge call did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    /// The forge merged the PR.
    Merged { merged_at: String },
    /// The forge held the merge on a required check it has not accepted yet:
    /// try again on a later tick.
    Held(String),
    /// The PR's head is not the one about to merge.
    HeadMoved { current: String },
    /// Refused or failed for any other reason.
    Failed(String),
}

/// Every forge and git call a step makes.
pub trait Forge {
    /// `owner/repo`.
    fn nwo(&self) -> &str;
    /// The repository's default branch.
    fn default_branch(&mut self) -> Option<String>;
    /// Whether the repository lands merges through its merge queue.
    fn queue_mode(&self) -> Result<bool, String>;
    /// One PR's state; `None` when it could not be read.
    fn pull(&mut self, pr: u64) -> Option<PullFacts>;
    /// The base branch's required status-check contexts; `Err` when the
    /// lookup did not succeed — never "nothing required".
    fn required(&mut self, base: &str) -> Result<Vec<RequiredCheck>, String>;
    /// Required results on this SHA. For a landing, require evidence of CI
    /// triggered by the destination branch push.
    fn ci(
        &mut self,
        sha: &str,
        required: &[RequiredCheck],
        landing: Option<&Landed>,
    ) -> Option<CiVerdict>;
    /// The remote's live head for `branch`: `Ok(None)` when it has none.
    fn remote_branch(&mut self, branch: &str) -> Result<Option<String>, String>;
    /// Build the revert of `plan` in a scratch worktree and return its head.
    /// Publishes nothing.
    fn construct(
        &mut self,
        plan: &revert::Plan<'_>,
        message: &str,
    ) -> Result<String, ConstructError>;
    /// Publish `head` as the new branch `branch`, never forced.
    fn push_branch(&mut self, branch: &str, head: &str) -> Result<(), String>;
    /// The open PR on `branch` whose body carries `marker`: `Ok(Some(pr))`
    /// when there is one into `base`, `Ok(None)` when there is none or the PR
    /// on the branch is someone else's or targets another branch.
    fn adopt(&mut self, branch: &str, base: &str, marker: &str) -> Result<Option<u64>, String>;
    /// Open a PR from `branch` into `base`.
    fn open_pr(&mut self, branch: &str, base: &str, title: &str, body: &str)
        -> Result<u64, String>;
    /// Add [`REVIEW_LABEL`] to the PR; true when it is on.
    fn request_review(&mut self, pr: u64) -> bool;
    /// Whether merging `pr` at `head` widens a credential's, App's or token's
    /// grant (#16712's mechanical rule, `forge grant-widening`): `Ok(reasons)`
    /// names every widening (empty when there is none), `Err` when the
    /// evidence could not be read.
    fn grant_widening(&mut self, pr: u64, head: &str) -> Result<Vec<String>, String>;
    /// Merge `pr`, pinned to exactly `head`.
    fn merge_pr(&mut self, pr: u64, head: &str) -> MergeOutcome;
    /// Every comment on the PR; `None` when they could not be read.
    fn pr_comments(&mut self, pr: u64) -> Option<Vec<String>>;
    /// Post a comment on the PR.
    fn comment(&mut self, pr: u64, body: &str) -> bool;
}

/// Step every open watch of the store once.
pub fn run_pass(
    f: &mut dyn Forge,
    store: &Store,
    is_suppressed: impl Fn() -> bool,
    now: DateTime<Utc>,
) {
    for candidate in store.open() {
        if is_suppressed() {
            log::info!(
                "main_ci_watch: pass stopping early — shared GitHub API rate limit exhausted \
                 mid-pass; the remaining watches are read next tick"
            );
            break;
        }
        match store.try_lock(candidate.pr) {
            Ok(Some(_guard)) => {
                if let Some(mut w) = store.load(candidate.pr) {
                    if w.repo.eq_ignore_ascii_case(f.nwo()) {
                        step(f, store, &mut w, now);
                    }
                }
            }
            Ok(None) => {}
            Err(e) => log::warn!("main_ci_watch: could not lock PR #{}: {e}", candidate.pr),
        }
    }
}

/// What a registration did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Registered {
    /// Stored now: the watch is on disk for this `(pr, head)`.
    New(Watch),
    /// A watch for exactly this `(pr, head)` was already on disk; nothing
    /// changed.
    Already(Watch),
}

/// Register `(repo, pr, head)` — the one call Champion makes before a
/// protected merge (#16710). The PR is read first, so a stale head is
/// refused here, while there is still time to re-register, rather than
/// discovered after the merge; and a head that moved past its registration
/// is never re-tied to the commit it became.
///
/// # Errors
///
/// Refused, with the reason, when `head` is not a commit SHA, the PR cannot
/// be read, the PR is at another head or closed, or a live watch for the PR
/// already names a different head. Nothing is written on a refusal.
pub fn register(
    f: &mut dyn Forge,
    store: &Store,
    repo: &str,
    pr: u64,
    head: &str,
    by: &str,
    now: DateTime<Utc>,
) -> Result<Registered, String> {
    let watch = Watch::registered(repo, pr, head, by, &stamp(now))?;
    let _guard = store
        .try_lock(pr)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("watch for PR #{pr} is busy; retry registration"))?;
    match store.load(pr) {
        Some(existing)
            if existing.state != WatchState::Abandoned
                && existing.repo == watch.repo
                && existing.head == watch.head =>
        {
            return Ok(Registered::Already(existing));
        }
        // A registration that already ended without a merge (the PR moved on
        // or expired) may be replaced, whatever head it named.
        Some(existing) if existing.state == WatchState::Abandoned && existing.landed.is_none() => {}
        Some(existing) => {
            return Err(format!(
                "PR #{pr} already has a watch for head {} in state `{}`; a landed commit is \
                 tied to one head",
                existing.head,
                existing.state.token()
            ));
        }
        None => {}
    }
    let Some(p) = f.pull(pr) else {
        return Err(format!("PR #{pr} could not be read"));
    };
    match p.state {
        PullState::Closed => return Err(format!("PR #{pr} is closed without merging")),
        PullState::Open | PullState::Merged => {
            if p.head != watch.head {
                return Err(format!(
                    "PR #{pr} is at head {}, not {head}; register the exact head about to merge",
                    p.head
                ));
            }
        }
    }
    store
        .store(&watch)
        .map_err(|e| format!("the watch could not be persisted: {e}"))?;
    Ok(Registered::New(watch))
}

/// One step of one watch, then whatever notice it owes the PR.
fn step(f: &mut dyn Forge, store: &Store, w: &mut Watch, now: DateTime<Utc>) {
    match w.state {
        WatchState::Registered => tie(f, store, w, now),
        WatchState::Watching => judge(f, store, w, now),
        WatchState::Reverting => land(f, store, w, now),
        WatchState::Green
        | WatchState::Reverted
        | WatchState::Unresolved
        | WatchState::Abandoned => {}
    }
    if w.notify.is_some() || !w.pending_events.is_empty() {
        // Side effects and their receipts belong to a committed transition.
        if store.load(w.pr).as_ref() == Some(w) {
            telemetry::deliver(store, w);
            notify(f, store, w, now);
        }
    }
}

// ---------------------------------------------------------------------------
// Registered → tied
// ---------------------------------------------------------------------------

fn tie(f: &mut dyn Forge, store: &Store, w: &mut Watch, now: DateTime<Utc>) {
    let Some(p) = f.pull(w.pr) else {
        return;
    };
    match p.state {
        PullState::Open => {
            if p.head != w.head {
                conclude(
                    store,
                    w,
                    now,
                    WatchState::Abandoned,
                    format!(
                        "head_moved: PR #{} moved from the registered head {} to {} before it \
                         merged; that head never landed",
                        w.pr, w.head, p.head
                    ),
                );
            }
            // Open at exactly the admitted head: that head can still land
            // (a queue entry, a delayed merge), so the registration stands
            // however old it is. It ends only when the PR moves, closes or
            // merges.
        }
        PullState::Closed => conclude(
            store,
            w,
            now,
            WatchState::Abandoned,
            format!("pr_closed: PR #{} was closed without merging", w.pr),
        ),
        PullState::Merged => {
            if p.head != w.head {
                // The authorization was for one exact head. A merge at
                // another head is not covered by it, and no CI result read
                // through this watch may be taken as that merge's verdict.
                conclude(
                    store,
                    w,
                    now,
                    WatchState::Unresolved,
                    format!(
                        "landed_head_mismatch: PR #{} merged at {}, not the registered head {}; \
                         the merge is not covered by this watch",
                        w.pr, p.head, w.head
                    ),
                );
                return;
            }
            // A merged PR always has a merge commit; an empty one is a read
            // that raced the merge, and the next tick reads again.
            if !revert::is_sha40(&p.merge_commit) {
                return;
            }
            let Some(base) = f.default_branch() else {
                return;
            };
            if p.base.is_empty() {
                return;
            }
            if p.base != base {
                conclude(
                    store,
                    w,
                    now,
                    WatchState::Unresolved,
                    format!(
                        "landed_base_mismatch: PR #{} landed on {} instead of {base}",
                        w.pr, p.base
                    ),
                );
                return;
            }
            w.landed = Some(Landed {
                commit: p.merge_commit.clone(),
                merged_at: p.merged_at,
                tied_at: stamp(now),
                base,
                required: None,
                required_failures: 0,
                failed: Vec::new(),
            });
            w.state = WatchState::Watching;
            w.detail = None;
            telemetry::enqueue(w, Event::Landed, now);
            save(store, w, now);
            log::info!(
                "main_ci_watch: tied PR #{} in {} to landed commit {} (merged at {}); watching \
                 the required checks of `{}`",
                w.pr,
                w.repo,
                p.merge_commit,
                w.landed.as_ref().map_or("-", |l| l.merged_at.as_str()),
                w.landed.as_ref().map_or("-", |l| l.base.as_str())
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Watching → green / reverting
// ---------------------------------------------------------------------------

fn judge(f: &mut dyn Forge, store: &Store, w: &mut Watch, now: DateTime<Utc>) {
    let Some(mut l) = w.landed.clone() else {
        return;
    };
    // The deadline is classified only after the evidence is read: a result
    // that concluded while the daemon was down is a verdict, not a timeout.
    let past_deadline = expired(&l.tied_at, now);
    let req = match &l.required {
        Some(r) => r.clone(),
        None => match f.required(&l.base) {
            Ok(r) => {
                l.required = Some(r.clone());
                w.landed = Some(l.clone());
                save(store, w, now);
                r
            }
            Err(why) => {
                let base = l.base.clone();
                l.required_failures += 1;
                let failures = l.required_failures;
                w.landed = Some(l);
                if past_deadline {
                    never_settled(store, w, now);
                } else if failures >= MAX_REQUIRED_FAILURES {
                    conclude(
                        store,
                        w,
                        now,
                        WatchState::Unresolved,
                        format!(
                            "required_lookup_failed: the required checks of `{base}` could not be \
                             read ({why}); no verdict could be drawn and no revert was made"
                        ),
                    );
                } else {
                    save(store, w, now);
                }
                return;
            }
        },
    };
    if req.is_empty() {
        conclude(store, w, now, WatchState::Unresolved, no_required_checks(&l));
        return;
    }
    let Some(verdict) = f.ci(&l.commit, &req, Some(&l)) else {
        // Unreadable today: not a verdict, and the window still bounds it.
        if past_deadline {
            never_settled(store, w, now);
        }
        return;
    };
    match verdict {
        CiVerdict::Green => {
            w.state = WatchState::Green;
            w.detail = None;
            save(store, w, now);
            log::info!(
                "main_ci_watch: PR #{} in {} is green — every required check succeeded on {}",
                w.pr,
                w.repo,
                l.commit
            );
        }
        CiVerdict::Red(failed) => {
            l.failed = failed;
            w.landed = Some(l.clone());
            w.revert = Some(Revert::new(revert::branch_name(w.pr, &l.commit), stamp(now)));
            w.state = WatchState::Reverting;
            save(store, w, now);
            log::warn!(
                "main_ci_watch: PR #{} in {} is red — {} failed on {}; reverting",
                w.pr,
                w.repo,
                names(&l.failed),
                l.commit
            );
        }
        CiVerdict::Unsettled(_) | CiVerdict::Unknown(_) if past_deadline => {
            never_settled(store, w, now);
        }
        CiVerdict::Unsettled(detail) | CiVerdict::Unknown(detail) => {
            log::debug!(
                "main_ci_watch: PR #{} in {} still unsettled on {}: {detail}",
                w.pr,
                w.repo,
                l.commit
            );
        }
        CiVerdict::NoRequired => {
            conclude(store, w, now, WatchState::Unresolved, no_required_checks(&l))
        }
    }
}

/// The landed commit's required CI did not conclude within the window.
fn never_settled(store: &Store, w: &mut Watch, now: DateTime<Utc>) {
    let detail = format!(
        "ci_never_settled: the required CI on {} did not conclude within the watch window; no \
         revert was made",
        w.landed.as_ref().map_or("-", |l| l.commit.as_str())
    );
    conclude(store, w, now, WatchState::Unresolved, detail);
}

fn no_required_checks(l: &Landed) -> String {
    format!(
        "no_required_checks: `{}` requires no status-check context, so no CI result on {} can \
         turn this watch red or green",
        l.base, l.commit
    )
}

// ---------------------------------------------------------------------------
// Reverting → reverted
// ---------------------------------------------------------------------------

fn land(f: &mut dyn Forge, store: &Store, w: &mut Watch, now: DateTime<Utc>) {
    let Some(mut r) = w.revert.clone() else {
        return;
    };
    if expired(&r.started_at, now) {
        // Read any landing receipt before classifying the timeout: a revert
        // that merged while the daemon was down has landed. No new write is
        // made past the window, and an unreadable receipt is read again next
        // tick rather than reported missing.
        if let Some(pr) = r.pr {
            let Some(p) = f.pull(pr) else {
                return;
            };
            if p.state == PullState::Merged {
                verify_revert(store, w, &mut r, pr, &p, now);
                // Still reverting: a receipt that raced the merge (no merge
                // commit yet) is read again.
                return;
            }
        }
        w.revert = Some(r);
        conclude(
            store,
            w,
            now,
            WatchState::Unresolved,
            format!(
                "revert_not_landed: the revert of {} did not land within the watch window",
                w.landed.as_ref().map_or("-", |l| l.commit.as_str())
            ),
        );
        return;
    }
    match r.pr {
        Some(pr) => land_pr(f, store, w, now, &mut r, pr),
        None => create(f, store, w, now, &mut r),
    }
}

/// Make sure the revert branch and its PR exist, adopting what an earlier
/// attempt already published.
fn create(f: &mut dyn Forge, store: &Store, w: &mut Watch, now: DateTime<Utc>, r: &mut Revert) {
    let Some(l) = w.landed.clone() else {
        return;
    };
    let plan = revert::Plan {
        base: &l.base,
        landed: &l.commit,
        pr: w.pr,
        head: &w.head,
        branch: &r.branch,
    };
    // 1. The branch: build and push it, or adopt the one an earlier attempt
    //    of this watch pushed. The built head is recorded on disk BEFORE the
    //    push, so a branch this watch published always matches `built`, and
    //    any other head on that predictable name is foreign: it is left for
    //    a human, never opened, adopted or merged. A conflict here is final;
    //    anything else is a retry.
    match f.remote_branch(&r.branch) {
        Err(why) => {
            attempt_failed(
                store,
                w,
                r,
                now,
                format!("the revert branch could not be checked: {why}"),
            );
            return;
        }
        Ok(None) => {
            let message = revert::commit_message(&plan, &l.failed);
            match f.construct(&plan, &message) {
                Ok(head) => {
                    // Record first, push second. A crash after this save and
                    // before the push leaves no branch, so the next tick
                    // rebuilds and overwrites `built`; a crash after the push
                    // finds the branch at `built` and adopts it. A save that
                    // fails publishes nothing.
                    r.built = Some(head.clone());
                    w.revert = Some(r.clone());
                    w.updated_at = stamp(now);
                    if let Err(e) = store.store(w) {
                        attempt_failed(
                            store,
                            w,
                            r,
                            now,
                            format!(
                                "the built revert head {head} could not be recorded before its \
                                 push ({e}); nothing was published"
                            ),
                        );
                        return;
                    }
                    if let Err(why) = f.push_branch(&r.branch, &head) {
                        attempt_failed(
                            store,
                            w,
                            r,
                            now,
                            format!("the revert branch `{}` could not be pushed: {why}", r.branch),
                        );
                        return;
                    }
                }
                Err(ConstructError::Conflict(paths)) => {
                    conclude(
                        store,
                        w,
                        now,
                        WatchState::Unresolved,
                        format!(
                            "revert_conflict: the reverse of PR #{}'s diff conflicts with later \
                             changes in {}; nothing was published",
                            w.pr,
                            names(&paths)
                        ),
                    );
                    return;
                }
                // Git's own final answers: nothing a retry would change.
                Err(
                    e @ (ConstructError::NothingToRevert
                    | ConstructError::NotOnBase
                    | ConstructError::ContributionUnclear(_)),
                ) => {
                    let token = match e {
                        ConstructError::NothingToRevert => "nothing_to_revert",
                        ConstructError::NotOnBase => "revert_not_on_branch",
                        _ => "revert_contribution_unclear",
                    };
                    conclude(store, w, now, WatchState::Unresolved, format!("{token}: {e}"));
                    return;
                }
                Err(e) => {
                    attempt_failed(
                        store,
                        w,
                        r,
                        now,
                        format!("the revert of {} could not be built: {e}", l.commit),
                    );
                    return;
                }
            }
        }
        Ok(Some(tip)) => {
            if !r
                .built
                .as_deref()
                .is_some_and(|built| built.eq_ignore_ascii_case(&tip))
            {
                // The branch name is a pure function of public facts, so
                // anyone with push access can stage it. A head this watch did
                // not record building is not Loom's, whatever PR or marker
                // sits on it.
                w.revert = Some(r.clone());
                let built = r.built.as_deref().unwrap_or("nothing");
                conclude(
                    store,
                    w,
                    now,
                    WatchState::Unresolved,
                    format!(
                        "revert_branch_foreign: the revert branch `{}` already exists at {tip}, \
                         which this watch did not build (it recorded {built}); it was not opened, \
                         adopted or merged and is left for a human",
                        r.branch
                    ),
                );
                return;
            }
        }
    }
    // 2. The PR: adopt one carrying this revert's marker, else open it.
    let marker = revert::marker(w.pr, &l.commit, &w.head);
    match f.adopt(&r.branch, &l.base, &marker) {
        Err(why) => {
            attempt_failed(
                store,
                w,
                r,
                now,
                format!("an existing PR on `{}` could not be read: {why}", r.branch),
            );
            return;
        }
        Ok(Some(pr)) => r.pr = Some(pr),
        Ok(None) => {
            let body = revert::pr_body(&plan, &l.failed);
            match f.open_pr(&r.branch, &l.base, &revert::pr_title(w.pr), &body) {
                Ok(pr) => {
                    r.pr = Some(pr);
                    if f.queue_mode() == Ok(true) && f.request_review(pr) {
                        r.review_requested = true;
                    }
                }
                Err(why) => {
                    attempt_failed(
                        store,
                        w,
                        r,
                        now,
                        format!("the revert PR for `{}` could not be opened: {why}", r.branch),
                    );
                    return;
                }
            }
        }
    }
    w.revert = Some(r.clone());
    save(store, w, now);
    log::info!(
        "main_ci_watch: PR #{} in {} — the revert of {} is PR #{} on `{}`",
        w.pr,
        w.repo,
        l.commit,
        r.pr.unwrap_or_default(),
        r.branch
    );
}

/// Land the revert PR: in a queue repository the queue lands it once a Judge
/// authorizes it; otherwise its own required checks must be green before the
/// merge call, which is pinned to the head that was just read.
fn land_pr(
    f: &mut dyn Forge,
    store: &Store,
    w: &mut Watch,
    now: DateTime<Utc>,
    r: &mut Revert,
    pr: u64,
) {
    let Some(p) = f.pull(pr) else {
        return;
    };
    if p.state == PullState::Closed {
        conclude(
            store,
            w,
            now,
            WatchState::Unresolved,
            format!("revert_pr_closed: the revert PR #{pr} was closed without merging"),
        );
        return;
    }
    if !verify_revert(store, w, r, pr, &p, now) || r.awaiting_receipt {
        return;
    }
    r.head = Some(p.head.clone());
    w.revert = Some(r.clone());
    let queue = match f.queue_mode() {
        Ok(queue) => queue,
        Err(why) => {
            log::warn!("main_ci_watch: holding revert PR #{pr}: {why}");
            return;
        }
    };
    if queue {
        if !r.review_requested && f.request_review(pr) {
            r.review_requested = true;
            w.revert = Some(r.clone());
            save(store, w, now);
        }
        return;
    }
    let Some(l) = w.landed.clone() else {
        return;
    };
    let required = match &l.required {
        Some(req) => req.clone(),
        None => match f.required(&l.base) {
            Ok(req) => req,
            Err(_) => return,
        },
    };
    if required.is_empty() {
        conclude(store, w, now, WatchState::Unresolved, no_required_checks(&l));
        return;
    }
    let Some(verdict) = f.ci(&p.head, &required, None) else {
        return;
    };
    match verdict {
        CiVerdict::Green => {}
        CiVerdict::Red(failed) => {
            conclude(
                store,
                w,
                now,
                WatchState::Unresolved,
                format!(
                    "revert_ci_red: {} failed on the revert head {}; the revert is left open as \
                     PR #{pr} for a human",
                    names(&failed),
                    p.head
                ),
            );
            return;
        }
        CiVerdict::Unsettled(_) | CiVerdict::Unknown(_) => return,
        CiVerdict::NoRequired => {
            conclude(store, w, now, WatchState::Unresolved, no_required_checks(&l));
            return;
        }
    }
    // The revert is a change like any other: undoing a permission reduction
    // can restore a broader grant, the one class #16708 reserves for a human.
    match f.grant_widening(pr, &p.head) {
        Err(why) => {
            log::info!(
                "main_ci_watch: holding revert PR #{pr}: whether it widens a grant could not be \
                 established ({why}); trying again next tick"
            );
            return;
        }
        Ok(reasons) if !reasons.is_empty() => {
            conclude(
                store,
                w,
                now,
                WatchState::Unresolved,
                format!(
                    "revert_widens_grant: merging revert PR #{pr} would widen a grant ({}); a \
                     human decides, and it is left open",
                    reasons.join("; ")
                ),
            );
            return;
        }
        Ok(_) => {}
    }
    // Re-read the revert PR immediately before the merge call: the labels a
    // human may have added while CI ran, and the destination and head every
    // earlier read established. The merge API pins the head only, so this
    // read is the last point the destination is checked before the write.
    let Some(current) = f.pull(pr) else {
        return;
    };
    if !verify_revert(store, w, r, pr, &current, now) {
        return;
    }
    if let Some(hold) = current.hold() {
        log::info!(
            "main_ci_watch: not merging revert PR #{pr}: {hold}; the watch stays pending until a \
             human releases it or the window ends"
        );
        return;
    }
    match f.merge_pr(pr, &p.head) {
        MergeOutcome::Merged { .. } => {
            r.awaiting_receipt = true;
            w.revert = Some(r.clone());
            save(store, w, now);
            if let Some(observed) = f.pull(pr) {
                verify_revert(store, w, r, pr, &observed, now);
            }
        }
        MergeOutcome::Held(why) => {
            log::info!(
                "main_ci_watch: the merge of revert PR #{pr} is held on a required check ({why}); \
                 trying again next tick"
            );
        }
        MergeOutcome::HeadMoved { current } => {
            w.revert = Some(r.clone());
            conclude(
                store,
                w,
                now,
                WatchState::Unresolved,
                format!(
                    "revert_head_moved: the revert PR #{pr} moved from {} to {current} before it \
                     merged; it is left for a human",
                    p.head
                ),
            );
        }
        MergeOutcome::Failed(why) => {
            r.merge_refusals += 1;
            let refusals = r.merge_refusals;
            w.revert = Some(r.clone());
            if refusals >= MAX_MERGE_REFUSALS {
                conclude(
                    store,
                    w,
                    now,
                    WatchState::Unresolved,
                    format!(
                        "revert_merge_refused: the forge refused the merge of revert PR #{pr} \
                         {refusals} times ({why}); it is left open for a human"
                    ),
                );
            } else {
                log::warn!(
                    "main_ci_watch: the merge of revert PR #{pr} was refused ({why}); retrying \
                     next tick"
                );
                save(store, w, now);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Conclusions, persistence and notices
// ---------------------------------------------------------------------------

/// Returns true only for the open PR at the expected destination and built head.
fn verify_revert(
    store: &Store,
    w: &mut Watch,
    r: &mut Revert,
    pr: u64,
    p: &PullFacts,
    now: DateTime<Utc>,
) -> bool {
    let Some(landed) = &w.landed else {
        return false;
    };
    if p.base.is_empty() || !revert::is_sha40(&p.head) {
        return false;
    }
    let mismatch = if p.base != landed.base {
        Some(format!(
            "revert_branch_foreign: PR #{pr} targets {} instead of {}",
            p.base, landed.base
        ))
    } else {
        match &r.built {
            None => {
                Some(format!("revert_branch_foreign: this watch recorded no build for PR #{pr}"))
            }
            Some(built) if built != &p.head => {
                Some(format!("revert_head_moved: PR #{pr} moved from {built} to {}", p.head))
            }
            Some(_) => None,
        }
    };
    if let Some(detail) = mismatch {
        conclude(store, w, now, WatchState::Unresolved, detail);
        return false;
    }
    if p.state == PullState::Merged && revert::is_sha40(&p.merge_commit) {
        r.commit = Some(p.merge_commit.clone());
        r.awaiting_receipt = false;
        w.revert = Some(r.clone());
        reverted(store, w, now);
    }
    p.state == PullState::Open
}

fn reverted(store: &Store, w: &mut Watch, now: DateTime<Utc>) {
    w.state = WatchState::Reverted;
    w.detail = None;
    w.notify = Some(notice(w));
    telemetry::enqueue(w, Event::Reverted, now);
    save(store, w, now);
    log::warn!(
        "main_ci_watch: PR #{} in {} — the revert of {} landed as {}",
        w.pr,
        w.repo,
        w.landed.as_ref().map_or("-", |l| l.commit.as_str()),
        w.revert
            .as_ref()
            .and_then(|r| r.commit.as_deref())
            .unwrap_or("-")
    );
}

/// End the watch in `state`, record why, and queue the PR notice an
/// `Unresolved` watch owes a human.
fn conclude(store: &Store, w: &mut Watch, now: DateTime<Utc>, state: WatchState, detail: String) {
    w.state = state;
    w.detail = Some(detail);
    if state == WatchState::Unresolved {
        w.notify = Some(notice(w));
        log::warn!(
            "main_ci_watch: PR #{} in {} is unresolved — {}",
            w.pr,
            w.repo,
            w.detail.as_deref().unwrap_or_default()
        );
        telemetry::enqueue(w, Event::Unresolved, now);
    } else {
        log::info!(
            "main_ci_watch: PR #{} in {} is {} — {}",
            w.pr,
            w.repo,
            state.token(),
            w.detail.as_deref().unwrap_or_default()
        );
    }
    save(store, w, now);
}

/// A revert attempt that failed for a reason worth retrying; surfaced only
/// once the retries are spent.
fn attempt_failed(store: &Store, w: &mut Watch, r: &mut Revert, now: DateTime<Utc>, why: String) {
    r.attempts += 1;
    let attempts = r.attempts;
    w.revert = Some(r.clone());
    if attempts >= MAX_REVERT_ATTEMPTS {
        conclude(store, w, now, WatchState::Unresolved, format!("revert_failed: {why}"));
    } else {
        log::warn!(
            "main_ci_watch: PR #{} in {} — revert attempt {attempts} did not finish ({why}); \
             retrying next tick",
            w.pr,
            w.repo
        );
        save(store, w, now);
    }
}

fn save(store: &Store, w: &mut Watch, now: DateTime<Utc>) {
    w.updated_at = stamp(now);
    if let Err(e) = store.store(w) {
        log::warn!(
            "main_ci_watch: could not persist the watch for PR #{}: {e} — the step is retried \
             next tick",
            w.pr
        );
    }
}

/// Post whatever notice the watch owes the PR, once: an identical marker on
/// the PR means an earlier tick already posted it (a crash after the post,
/// before the record was saved). An unreadable comment stream leaves the
/// notice pending rather than risking a duplicate.
fn notify(f: &mut dyn Forge, store: &Store, w: &mut Watch, now: DateTime<Utc>) {
    let Some(body) = w.notify.clone() else {
        return;
    };
    let marker = notice_marker(w);
    let Some(bodies) = f.pr_comments(w.pr) else {
        return;
    };
    if bodies
        .iter()
        .any(|b| b.lines().next() == Some(marker.as_str()))
        || (!body.is_empty() && f.comment(w.pr, &body))
    {
        w.notify = None;
        save(store, w, now);
    }
}

/// The comment a concluded watch posts on the original PR.
#[must_use]
pub fn notice(w: &Watch) -> String {
    let landed = w.landed.as_ref().map(|l| l.commit.as_str()).unwrap_or("");
    let failed = w
        .landed
        .as_ref()
        .map(|l| names(&l.failed))
        .unwrap_or_default();
    let revert_pr = w.revert.as_ref().and_then(|r| r.pr).unwrap_or_default();
    let tail = "\n\n*Automated by the loom-daemon main-CI watch (#16710).*";
    match w.state {
        WatchState::Reverted => {
            let commit = w
                .revert
                .as_ref()
                .and_then(|r| r.commit.as_deref())
                .unwrap_or("-");
            format!(
                "{}\n**Reverted automatically.** The required main-branch check(s) {failed} failed \
                 on `{landed}`, the commit this PR's protected merge landed as. The revert landed \
                 as `{commit}` (PR #{revert_pr}).{tail}",
                notice_marker(w)
            )
        }
        WatchState::Unresolved => {
            let where_ = if revert_pr > 0 {
                format!("The revert is open as PR #{revert_pr}: merge it by hand, or rework it.")
            } else {
                "No revert PR was created.".to_string()
            };
            format!(
                "{}\n**Automatic revert unresolved — a human needs to decide.** {}\n\n{where_}{tail}",
                notice_marker(w),
                w.detail.as_deref().unwrap_or("unresolved")
            )
        }
        WatchState::Green
        | WatchState::Registered
        | WatchState::Watching
        | WatchState::Reverting
        | WatchState::Abandoned => String::new(),
    }
}

/// The marker line that makes a notice idempotent: one per (PR, landed
/// commit, outcome).
#[must_use]
pub fn notice_marker(w: &Watch) -> String {
    format!(
        "{NOTICE_OPEN}pr={} landed={} outcome={} -->",
        w.pr,
        w.landed.as_ref().map_or("", |l| l.commit.as_str()),
        w.state.token()
    )
}

fn names(list: &[String]) -> String {
    if list.is_empty() {
        "nothing".to_string()
    } else {
        list.iter()
            .map(|n| format!("`{n}`"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn stamp(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn older_than(at: &str, now: DateTime<Utc>, window_secs: i64) -> bool {
    // An unreadable stamp was written by this module and is therefore
    // corrupt: it counts as expired, or the watch could never age out.
    let Some(at) = DateTime::parse_from_rfc3339(at).ok() else {
        return true;
    };
    (now - at.with_timezone(&Utc)).num_seconds() > window_secs
}

/// Whether `now` is past the settle window measured from `since`.
fn expired(since: &str, now: DateTime<Utc>) -> bool {
    older_than(since, now, super::settle_window_secs())
}

#[cfg(test)]
#[path = "tick_tests.rs"]
mod tests;
