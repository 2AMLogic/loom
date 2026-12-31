//! What one key's session leaves on record beside its outcome (#18106): why it
//! ended with no posted review, and how long it ran. The same two facts go on
//! the key's `ratification_lane.key` span and on a counted attempt in the
//! ledger. A closed token and a duration — never a word of the review.
//!
//! Neither changes the accounting. A short session is not evidence of a host
//! fault, and nothing here reads one as such.

use super::no_verdict::NoVerdictFound;
use super::{Key, KeyPost, WithheldClass};
use crate::observability::lifecycle::ROLL_INTERRUPTED;
use crate::role_runner::ratification_dispatch::{AttemptFailure, Dispatched};
use crate::telemetry::trace::TraceAttributes;

/// Why the session ended with no posted review, on a `no_verdict` or
/// `invocation_failed` key alone: the [`NoVerdictFound::diagnostic`], or the
/// session's failure class.
pub const KEY_CAUSE: &str = "loom.ratification.cause";
/// How long the key's session ran, in milliseconds of wall time, on every key
/// whose session was invoked. The span itself is an instant.
pub const KEY_WALL_MS: &str = "loom.ratification.session.wall_ms";

/// The cause of a failed session the runner classed no further.
pub const CAUSE_UNCLASSIFIED: &str = "unclassified";
/// The cause of a session the role timeout stopped on a saturated host.
pub const CAUSE_HOST_LOAD: &str = "host-load";

/// One key's session, as the lane records it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KeySession {
    /// `None` where the withheld class is the whole cause, or nothing was
    /// withheld.
    pub cause: Option<String>,
    /// `None` when no session was invoked.
    pub wall_ms: Option<u64>,
    /// The parser's detail, on a `no_verdict` key.
    pub no_verdict: Option<NoVerdictFound>,
}

impl KeySession {
    /// What `key`'s session says about the outcome `post`.
    #[must_use]
    pub fn of(key: Key, post: &KeyPost, dispatched: &Dispatched) -> Self {
        let no_verdict = matches!(post, KeyPost::Withheld(WithheldClass::NoVerdict, _))
            .then(|| NoVerdictFound::of(key, dispatched));
        let cause = match post {
            KeyPost::Withheld(WithheldClass::InvocationFailed, _) => {
                Some(failure_cause(dispatched.failure(key)))
            }
            _ => no_verdict
                .as_ref()
                .map(|found| found.diagnostic.to_string()),
        };
        Self {
            cause,
            wall_ms: dispatched.session(key).and_then(|s| s.wall_ms),
            no_verdict,
        }
    }

    /// Put the facts on a key span.
    pub fn stamp(&self, attributes: &mut TraceAttributes) {
        if let Some(cause) = &self.cause {
            attributes.insert(KEY_CAUSE.into(), cause.clone());
        }
        if let Some(wall_ms) = self.wall_ms {
            attributes.insert(KEY_WALL_MS.into(), wall_ms.to_string());
        }
        if let Some(found) = &self.no_verdict {
            found.stamp(attributes);
        }
    }
}

/// The closed token for why a launched session did not succeed.
fn failure_cause(failure: Option<&AttemptFailure>) -> String {
    match failure {
        Some(AttemptFailure::Launched(Some(class))) => class.clone(),
        Some(AttemptFailure::Rolled) => ROLL_INTERRUPTED.to_string(),
        Some(AttemptFailure::HostLoad) => CAUSE_HOST_LOAD.to_string(),
        _ => CAUSE_UNCLASSIFIED.to_string(),
    }
}
