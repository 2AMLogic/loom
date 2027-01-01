//! The Champion criteria that have an evaluator of their own, read live for a
//! merge batch (#17954, ADR-0029 §§4 and 6).
//!
//! A Champion pass runs `loom-daemon champion-hold recency`, `ratification`
//! and `classify` before it merges a PR. A batch asks the same verbs, as the
//! same binary, so the two cannot disagree about what a line means. A verb
//! that failed, or printed something else, gave no answer, and no answer is
//! never a pass.

/// The value of `key=` on `line`, when the line is `sentinel`'s and is about
/// `pr`.
fn token<'a>(line: &'a str, sentinel: &str, pr: u32, key: &str) -> Option<&'a str> {
    let rest = line.trim().strip_prefix(sentinel)?;
    let field = |key: &str| {
        rest.split_whitespace()
            .filter_map(|f| f.split_once('='))
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v)
    };
    (field("pr")?.parse::<u32>().ok()? == pr).then(|| field(key))?
}

/// `LOOM-CHAMPION-RECENCY state=<fresh|stale> pr=<N> ...`.
#[must_use]
pub fn recency(line: &str, pr: u32) -> Option<bool> {
    match token(line, "LOOM-CHAMPION-RECENCY ", pr, "state")? {
        "fresh" => Some(true),
        "stale" => Some(false),
        _ => None,
    }
}

/// `LOOM-CHAMPION-RATIFICATION verdict=.. action=.. pr=<N> head=<sha> ...`.
/// Only the actions under which Champion goes on to merge are a pass, and only
/// for the head asked about.
#[must_use]
pub fn ratification(line: &str, pr: u32, head: &str) -> Option<bool> {
    let sentinel = "LOOM-CHAMPION-RATIFICATION ";
    if token(line, sentinel, pr, "head")? != head {
        return None;
    }
    match token(line, sentinel, pr, "action")? {
        "none" | "release" | "keys" | "clear" => Some(true),
        "hold" | "stands" | "doctor" | "capped" | "routed" => Some(false),
        _ => None,
    }
}

/// `LOOM-CHAMPION-HOLD state=<s> pr=<N> detail=<d>`: whether no hold stands.
/// A `loom:sequenced` contradiction is not decided here. The member may carry
/// this batch's own reservation, and the label rule tells the two apart.
#[must_use]
pub fn unheld(line: &str, pr: u32) -> Option<bool> {
    let sentinel = "LOOM-CHAMPION-HOLD ";
    match token(line, sentinel, pr, "state")? {
        "clear" => Some(true),
        "contradiction" => {
            Some(token(line, sentinel, pr, "detail") == Some(crate::merge_pr::labels::SEQUENCED))
        }
        "champion-hold" | "foreign-park" | "stray-operator" | "stacked-on-loom-branch" => {
            Some(false)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{ratification, recency, unheld};

    #[test]
    fn only_a_positive_answer_about_this_pr_is_a_pass() {
        let fresh = "LOOM-CHAMPION-RECENCY state=fresh pr=7 last=2027-01-01T00:00:00Z age=5";
        assert_eq!(recency(fresh, 7), Some(true));
        assert_eq!(recency(&fresh.replace("fresh", "stale"), 7), Some(false));
        for unanswered in ["", "state=fresh pr=7", &fresh.replace("fresh", "odd")] {
            assert_eq!(recency(unanswered, 7), None, "{unanswered}");
        }
        assert_eq!(recency(fresh, 8), None, "another PR's answer");
    }

    #[test]
    fn ratification_is_bound_to_the_head_and_to_the_merging_actions() {
        let head = "a".repeat(40);
        let line = |action: &str| {
            format!(
                "LOOM-CHAMPION-RATIFICATION verdict=hold action={action} pr=7 head={head} keys=-"
            )
        };
        for action in ["none", "release", "keys", "clear"] {
            assert_eq!(ratification(&line(action), 7, &head), Some(true), "{action}");
        }
        for action in ["hold", "stands", "doctor", "capped", "routed"] {
            assert_eq!(ratification(&line(action), 7, &head), Some(false), "{action}");
        }
        assert_eq!(ratification(&line("new-action"), 7, &head), None);
        assert_eq!(ratification(&line("none"), 7, &"b".repeat(40)), None);
    }

    #[test]
    fn a_standing_hold_is_a_refusal_and_the_reservation_is_left_to_the_label_rule() {
        let line = |state: &str, detail: &str| {
            format!("LOOM-CHAMPION-HOLD state={state} pr=7 detail={detail}")
        };
        assert_eq!(unheld(&line("clear", "-"), 7), Some(true));
        assert_eq!(unheld(&line("champion-hold", "merge-risk"), 7), Some(false));
        assert_eq!(unheld(&line("contradiction", "loom:treating"), 7), Some(false));
        assert_eq!(unheld(&line("contradiction", "loom:sequenced"), 7), Some(true));
        assert_eq!(unheld("LOOM-CHAMPION-HOLD state=clear", 7), None);
    }
}
