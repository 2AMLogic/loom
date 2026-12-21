//! A role invocation whose caller owes it a close pass (#15911).
//!
//! The role runner closes an invocation's `loom.runtime.run` span when its
//! child exits and its `loom.role_attempt` root when the invocation returns.
//! The usage read — the `loom.runtime.usage` span, or the
//! `loom.runtime.usage_missing` span saying why there is none — comes after,
//! in the caller's close pass. Between the two the journal holds nothing
//! open: a daemon that stops there leaves a run recovery never looks at, and
//! backfill retires the journal with no usage record of either kind.
//!
//! A caller that runs that close pass itself says so with [`note`] before it
//! invokes: the ratification lane's key sessions, and every ordinary tick —
//! idle, interval and roll-resume — through the one place those build their
//! invocation (#17552, `InvocationOutcome::invoke` in `role_runner`). The
//! invocation then journals the debt with
//! [`Journal::owe_usage`](crate::telemetry::trace::journal::Journal::owe_usage) before its root closes: the
//! `usage_missing` span recovery would write, reason `run_interrupted`, as an
//! open entry this daemon owns. Its life:
//!
//! - **Written and synced first.** One journal line, `fsync`ed, before the
//!   root's close is appended.
//! - **Paid by the record that satisfies it.** A completed usage or
//!   `usage_missing` span under the root pays it; the close pass's
//!   `usage_missing` span even carries the marker's own span id. That append
//!   is the only clearing write, so no crash can fall between the two.
//! - **Paid by recovery when the daemon is gone.** Recovery completes the
//!   marker as it stands, under the journal lock and the same ownership
//!   check that guards closing a span. A live daemon's debt is never touched,
//!   and two recoveries pay it once.
//! - **Keeps the journal.** Neither drain-time retirement nor the stale
//!   quarantine removes a journal that still owes.
//! - **Owed only where a close pass pays.** That pass reads usage for a
//!   launched outcome (`RoleTickResult::spawned`) and writes one of the two
//!   spans for each; an invocation that closes with any other outcome owes
//!   nothing (#17552), so no live daemon holds a debt it will never pay.
//!
//! A journal an earlier daemon wrote holds no such entry and behaves as it
//! did.

use std::cell::Cell;

use super::{RoleTrace, Span};
use crate::observability::runtime_usage::missing::UsageMissing;

thread_local! {
    static NOTED: Cell<bool> = const { Cell::new(false) };
}

/// The next role invocation on this thread is one whose caller runs the
/// close pass, so it journals the usage it owes before its root closes.
pub fn note() {
    NOTED.with(|slot| slot.set(true));
}

/// Take this thread's [`note`], so it never reaches a later invocation. The
/// invocation takes it as it starts; a caller takes it again after, for a
/// runner that never reached the invocation.
pub fn take() -> bool {
    NOTED.with(Cell::take)
}

/// Journal the usage `span` (the invocation's root) is owed, before it closes.
/// Best-effort like every other trace write: a failure leaves the run as it
/// was before #15911 and says so.
pub(super) fn owe(span: &Span, trace: &RoleTrace, role: &str) {
    let runtime = span
        .active
        .record
        .attributes
        .get("loom.runtime")
        .map(String::as_str)
        .filter(|runtime| !runtime.is_empty());
    let marker = crate::role_tick_telemetry::usage::missing_span(
        trace,
        role,
        chrono::Utc::now(),
        runtime,
        UsageMissing::RunInterrupted,
    );
    if let Err(error) = span.journal.owe_usage(marker) {
        log::warn!(
            "observability: {role} usage debt not journalled (#15911); a stop before its close \
             pass leaves the run unmarked: {error}"
        );
    }
}
