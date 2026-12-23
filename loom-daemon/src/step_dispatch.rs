//! Item-first step dispatch (#11894): the inputs the step engine reads,
//! built ahead of the engine itself.
//!
//! - [`listing`]: every open issue and pull request of a repo, from the GitHub
//!   state mirror when it can vouch for the repo, else the shared ETag-cached
//!   REST walk (#11894 §4.2 step 1). Since #12306 this is the Direct backend
//!   of [`crate::discovery`]; the gather reads the tick's snapshot, not this.
//! - [`stage_entry`]: when an item entered its current stage, from the
//!   mirror's `labels_at`, then the issue's events, then its creation time
//!   (#11894 §4.3).
//!
//! - [`item_draw`]: the seeded weighted item draw over the one pool of every workspace's
//!   classified items, `actionable × priority × age` (#11894 §4.2 step 3,
//!   #11896).
//!
//! - [`outcome_ledger`]: what a finished step's outcome class does next, per
//!   `(item, step)`, and the cooldown query the draw reads (#11900).
//! - [`reeval_ladder`]: the Champion re-evaluation ladder, 1 h → 7 d, kept
//!   in the item's body on the forge (#11900). A PR's rung records the head
//!   it was written at and holds only there (#16798).
//!
//! - [`gather`]: one workspace's items, joined, classified and ready to
//!   weigh, with the forge facts the classifier reads (#11909).
//! - [`tick`]: the step tick: workspace draw, item draw, gates, claim and
//!   spawn, redrawing on a pass (#11909).
//! - [`step_end`]: a finished step's forge post-state, classified and
//!   recorded in the outcome ledger (#11909).
//! - [`conflict_rejection`]: a Champion merge step's `rejected`, settled
//!   against the PR: a base conflict goes to Doctor at once (#17691).
//! - [`gather_budget`]: which repos a tick gathers before its wall-clock
//!   deadline, and where the next tick resumes (#12074).
//! - [`hold_release`]: the per-head bound's own `loom:operator` hold, lifted
//!   on a new head or a CI state change so the PR gets one more look (#15967).
//! - [`review_lane_park`]: the repo-level breaker over those holds — once K
//!   PRs of a red repo are held for one cause, its Judge and Doctor steps
//!   are parked and one operator item names the cause (#15971).
//! - [`review_thrash`]: the multi-reviewer thrash bound's cap record (#17167)
//!   — a held PR whose last N reviewed heads each drew a blocking verdict
//!   gets the Doctor-cycle cap record, and Doctor is not drawn for it again.
//! - [`doctor_grant`]: the operator's one-cycle Doctor grant (#17447) — its
//!   consumption at the step spawn (what makes it single-use), the cap
//!   record and operator routing a blocked close restores, and its
//!   lifecycle spans.
//! - [`glm_escalation`]: the per-issue count of failed GLM-route Builder
//!   attempts that pins an issue's next Builder draw to Codex (#16802).
//! - [`rate_limit_retry`]: the relaunch a rate-limited step waits for, in
//!   the worktree its refused launch left (#16601).
//! - [`driver`]: the production tick the work-finder loop calls, over the
//!   live registries (#11909).
//!
//! This is the work finder's only item dispatch path (#11909): the
//! `loom:issue`-only sweep finder is no longer called.

pub mod conflict_rejection;
pub mod doctor_grant;
pub mod driver;
pub mod gather;
pub mod gather_budget;
pub mod glm_escalation;
pub mod hold_release;
pub mod input_fingerprint;
pub mod item_draw;
pub mod listing;
pub mod outcome_ledger;
pub mod rate_limit_retry;
pub mod reeval_ladder;
pub mod review_lane_park;
pub mod review_thrash;
pub mod session_ledger;
pub mod spawn_wait;
pub mod stage_entry;
pub mod state_rows;
pub mod step_end;
pub mod tick;
