//! What the parser saw in a review it classed `no_verdict`, and where that
//! session's output is kept (#18088): the extra attributes of the key's
//! `ratification_lane.key` span. Closed tokens, a line count and two
//! daemon-minted identifiers — never a word of the review, which may be about
//! the thing the reviewer stopped for.

use super::{
    first_word, is_placeholder_verdict, normalize_verdict_token, review_region, verdict_label, Key,
};
use crate::role_runner::ratification_dispatch::{Dispatched, SessionRef};
use crate::telemetry::trace::TraceAttributes;

/// What the parser detected: one of the four `DIAGNOSTIC_*` tokens. Each
/// means no recognized verdict line was in the region the parser read; none
/// says what the reviewer meant to do.
pub const KEY_DIAGNOSTIC: &str = "loom.ratification.no_verdict.diagnostic";
/// How many lines the parser read as the review, heading included.
pub const KEY_REVIEW_LINES: &str = "loom.ratification.no_verdict.review_lines";
/// The session's `loom.role_attempt` `loom.sweep_id`.
pub const KEY_EXECUTION: &str = "loom.ratification.no_verdict.execution";
/// The timestamp in the header that opens the session's section of its role
/// log on the host that ran it ([`SessionRef::log_anchor`]).
pub const KEY_LOG_ANCHOR: &str = "loom.ratification.no_verdict.log_anchor";

/// No filled verdict line anywhere in the captured output.
pub const DIAGNOSTIC_MISSING: &str = "verdict_line_missing";
/// A filled verdict line sits after the wrapper line that ended the region.
/// Wins over [`DIAGNOSTIC_BEFORE_HEADING`] when both hold.
pub const DIAGNOSTIC_AFTER_BOUNDARY: &str = "filled_verdict_after_boundary";
/// A filled verdict line sits above the last heading, where the region starts.
pub const DIAGNOSTIC_BEFORE_HEADING: &str = "filled_verdict_before_heading";
/// The captured output could not be re-read as a region. Not reachable for a
/// `no_verdict` outcome, which the parser only returns under a heading.
const DIAGNOSTIC_NO_REGION: &str = "region_unavailable";

/// The `no_verdict` detail of one key's session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoVerdictFound {
    pub diagnostic: &'static str,
    pub review_lines: usize,
    pub session: SessionRef,
}

impl NoVerdictFound {
    /// Look at `key`'s captured output again, around the region
    /// [`super::parse_review`] read.
    #[must_use]
    pub fn of(key: Key, dispatched: &Dispatched) -> Self {
        let session = dispatched.session(key).cloned().unwrap_or_default();
        let output = dispatched.output(key).unwrap_or_default();
        let Some((at, lines, end)) = review_region(key.review_heading(), output) else {
            return Self {
                diagnostic: DIAGNOSTIC_NO_REGION,
                review_lines: 0,
                session,
            };
        };
        let filled = |line: &str| {
            verdict_label(line).is_some_and(|(_, rest)| {
                !is_placeholder_verdict(key, rest)
                    && key
                        .allowed_tokens()
                        .contains(&normalize_verdict_token(first_word(rest)).as_str())
            })
        };
        let diagnostic = if lines[end..].iter().any(|line| filled(line)) {
            DIAGNOSTIC_AFTER_BOUNDARY
        } else if output[..at].lines().any(filled) {
            DIAGNOSTIC_BEFORE_HEADING
        } else {
            DIAGNOSTIC_MISSING
        };
        Self {
            diagnostic,
            review_lines: lines[..end].join("\n").trim_end().lines().count(),
            session,
        }
    }

    /// Put the detail on a key span. A correlation value the runner did not
    /// report is left off rather than invented.
    pub fn stamp(&self, attributes: &mut TraceAttributes) {
        attributes.insert(KEY_DIAGNOSTIC.into(), self.diagnostic.to_string());
        attributes.insert(KEY_REVIEW_LINES.into(), self.review_lines.to_string());
        if let Some(execution) = &self.session.execution {
            attributes.insert(KEY_EXECUTION.into(), execution.clone());
        }
        if let Some(anchor) = &self.session.log_anchor {
            attributes.insert(KEY_LOG_ANCHOR.into(), anchor.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADING: &str = "## EE-key review: rng-256";
    const FILLED: &str = "**Overall verdict:** approve, why";

    fn found(output: String) -> NoVerdictFound {
        let dispatched = Dispatched {
            ee_output: Some(output),
            ..Dispatched::default()
        };
        NoVerdictFound::of(Key::Ee, &dispatched)
    }

    /// The parser returns `no_verdict` for every one of these, and the
    /// diagnostic says whether a filled verdict line sat outside what it read.
    #[test]
    fn the_diagnostic_says_where_a_filled_verdict_line_was() {
        let template = "**Overall verdict:** <approve | request-changes>, why";
        for (output, diagnostic, review_lines) in [
            (format!("{HEADING}\nwhy not\n"), DIAGNOSTIC_MISSING, 2),
            // The template echoed outside the region is not a filled line.
            (format!("{template}\n{HEADING}\n"), DIAGNOSTIC_MISSING, 1),
            (
                format!("{HEADING}\n{FILLED}\nas the {HEADING} says\n"),
                DIAGNOSTIC_BEFORE_HEADING,
                1,
            ),
            (format!("{HEADING}\nwhy\ntokens used\n{FILLED}\n"), DIAGNOSTIC_AFTER_BOUNDARY, 2),
            (
                format!("{FILLED}\n{HEADING}\ntokens used\n{FILLED}\n"),
                DIAGNOSTIC_AFTER_BOUNDARY,
                1,
            ),
        ] {
            assert!(
                matches!(
                    super::super::parse_review(Key::Ee, &output),
                    Err(super::super::ReviewError::NoVerdict(_))
                ),
                "{output:?}"
            );
            let found = found(output.clone());
            assert_eq!(
                (found.diagnostic, found.review_lines),
                (diagnostic, review_lines),
                "{output:?}"
            );
        }
    }

    /// A runner that reported no identifiers leaves them off the span.
    #[test]
    fn an_unreported_identifier_is_not_invented() {
        let mut attributes = TraceAttributes::new();
        found(format!("{HEADING}\n")).stamp(&mut attributes);
        let keys: Vec<&str> = attributes.keys().map(String::as_str).collect();
        assert_eq!(keys, [KEY_DIAGNOSTIC, KEY_REVIEW_LINES]);
    }
}
