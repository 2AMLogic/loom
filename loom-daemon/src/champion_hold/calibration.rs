//! Calibration of Champion's merge-risk self-releases (#12952): the pure half
//! of `loom-daemon champion-hold self-release-calibration`. It parses the
//! recorded confidence out of a trusted self-release comment, applies the
//! maturity (7-day revert window) filter, recognises revert evidence and
//! buckets the rows by confidence. All forge/git I/O lives in
//! `cli/champion_hold_cmd.rs`.
//!
//! Revert detection is a heuristic (a `This reverts commit <sha>` message or a
//! `Reverts owner/repo#N` PR body); the verb's header says so.

use chrono::{DateTime, Duration, Utc};
use regex::Regex;
use std::sync::LazyLock;

use super::MERGE_RISK_SELF_RELEASE_MARKER;

/// The revert window a row must have fully elapsed before it is reported.
pub const REVERT_WINDOW_DAYS: i64 = 7;

/// Lower edges of the confidence buckets; the first is the 0.9 default
/// threshold, so a self-release at exactly 0.9 lands in the first bucket.
pub const BUCKET_EDGES: [f64; 2] = [0.90, 0.95];

/// The confidence in the last self-release record among `trusted` comment
/// bodies (oldest first) that carries the standalone marker.
/// With several records (one per head) the last one is the one on the merged
/// head. `Err` when a marker is present but no confidence parses.
pub fn recorded_confidence(trusted: &[String]) -> Result<Option<f64>, String> {
    let mut found: Option<Result<f64, String>> = None;
    for body in trusted {
        // The marker sits on its own line, but mid-comment in live Champion
        // pre-merge posts (after the merge-criteria bullets, #14093) — not
        // necessarily at the top.
        if !body
            .lines()
            .any(|l| l.trim() == MERGE_RISK_SELF_RELEASE_MARKER)
        {
            continue;
        }
        found = Some(parse_confidence(body));
    }
    found.transpose()
}

/// Prefer the canonical bullet when present. In prose, read the value next to
/// "confidence" so a threshold elsewhere in the sentence cannot supply it.
pub fn parse_confidence(body: &str) -> Result<f64, String> {
    static LABEL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?:\*\*)?\bconfidence\b(?:\.?\*\*)?").expect("confidence label regex")
    });
    let mut prose = Err("missing confidence".to_string());
    let paragraphs = join_soft_wraps(body);
    for line in paragraphs.lines() {
        for label in LABEL.find_iter(line) {
            let Some(token) = prose_score_token(&line[..label.start()], &line[label.end()..])
            else {
                continue;
            };
            if line[..label.start()].trim() == "-"
                && line[label.start()..].starts_with("**Confidence**:")
            {
                return parse_value(token);
            }
            if prose.is_err() {
                prose = parse_value(token);
            }
        }
    }
    prose
}

/// Join continuation lines of release prose, including within a single list item.
fn join_soft_wraps(body: &str) -> String {
    static LIST_ITEM: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:[-*+]|[0-9]{1,9}[.)])(?:[ \t]|$)").expect("list item regex")
    });
    let mut text = String::with_capacity(body.len());
    let mut can_continue = false;
    for raw in body.lines() {
        let line = raw.trim();
        // A blank line, marker, heading, quote, table or fence separates fields.
        let separate = line.is_empty()
            || line.starts_with("<!--")
            || line.starts_with(['#', '>', '|'])
            || line.starts_with("```")
            || line.starts_with("~~~");
        if can_continue && !separate && !LIST_ITEM.is_match(line) {
            text.push(' ');
        } else {
            text.push('\n');
        }
        text.push_str(line);
        can_continue = !separate && !raw.ends_with("  ") && !raw.ends_with('\\');
    }
    text
}

/// Read an adjacent score in either order, unless the label describes a limit.
fn prose_score_token<'a>(prefix: &'a str, suffix: &'a str) -> Option<&'a str> {
    static VALUE_AFTER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:[ \t]+is\b)?(?:[ \t]*[:=—][ \t]*|[ \t]+)([^\s—(]+)")
            .expect("confidence value regex")
    });
    static LIMIT_BEFORE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?ix)(?:
                \b(?:minimum|min|require[sd]?|requirement|needs?|threshold|policy|at\s+(?:least|most))\b
                [*\s:=—]* (?:(?:is|of|a)\b\s*)?
                | [<>≤≥]=?\s*
            )$",
        )
        .expect("preceding threshold qualifier regex")
    });
    static LIMIT_AFTER: LazyLock<Regex> = LazyLock::new(|| {
        // A parenthetical can qualify this value (minimum) or supply a
        // separate value (threshold 0.90). Only the former makes it a limit.
        Regex::new(
            r"(?ix)^ (?:(?:is|was)\s+)? (?:the\s+)? \** (?:
                (?:minimum|min|required|threshold|at\s+least)\b
                | \( [\s*]* (?:(?:minimum|min|required|threshold)\b[\s*]*)+
                     (?:(?:for|by|to)\b [^\d()]*)? \)
            )",
        )
        .expect("following threshold qualifier regex")
    });
    let after_label = suffix.trim_start_matches([' ', '\t', ':', '=', '—']);
    if LIMIT_BEFORE.is_match(prefix) || LIMIT_AFTER.is_match(after_label) {
        return None;
    }
    if let Some(value) = VALUE_AFTER.captures(suffix).and_then(|c| c.get(1)) {
        let word = value.as_str();
        let explicit = !suffix[..value.start()].trim().is_empty();
        // Without a separator or "is", an ordinary word ("confidence was
        // not recorded", "0.97 confidence against ...") is prose.
        let token = word.trim_end_matches([',', ';', '.']).trim_matches('*');
        if token.starts_with(['<', '>', '≤', '≥']) {
            return None;
        }
        if explicit || !token.starts_with(char::is_alphabetic) || token.parse::<f64>().is_ok() {
            // A comma or sentence boundary can introduce a separate limit,
            // as in "confidence 0.98, threshold 0.90".
            let rest = &suffix[value.end()..];
            if !word.ends_with([',', ';', '.']) && LIMIT_AFTER.is_match(rest.trim_start()) {
                return None;
            }
            return Some(word);
        }
    }

    let prefix = prefix.trim_end();
    let (before, word) = prefix
        .rsplit_once(char::is_whitespace)
        .unwrap_or(("", prefix));
    let score = word.trim_start_matches('(').trim_matches('*');
    // A trailing period ends a sentence or a Markdown list marker ("1.").
    (!score.ends_with('.') && score.parse::<f64>().is_ok() && !LIMIT_BEFORE.is_match(before))
        .then_some(score)
}

fn parse_value(field: &str) -> Result<f64, String> {
    let tok = field
        .trim_start()
        .split(|c: char| c.is_whitespace() || c == '—')
        .next()
        .filter(|s| !s.is_empty())
        .ok_or("missing confidence")?;
    let tok = tok.trim_end_matches([',', ';']);
    let tok = tok.strip_suffix('.').unwrap_or(tok).trim_matches('*');
    let v: f64 = tok
        .parse()
        .map_err(|_| format!("confidence {tok:?} is not a number"))?;
    if v.is_finite() && (0.0..=1.0).contains(&v) {
        Ok(v)
    } else {
        Err(format!("confidence {v} is outside [0,1]"))
    }
}

/// Whether the PR merged at `merged_at` has had its whole revert window by `now`.
pub fn is_mature(merged_at: DateTime<Utc>, now: DateTime<Utc>, min_age_days: i64) -> bool {
    now - merged_at >= Duration::days(min_age_days)
}

/// Whether `text` (a commit message or PR body) reverts `sha` / `pr`.
pub fn reverts(text: &str, sha: &str, repo: &str, pr: u64) -> bool {
    let lower = text.to_ascii_lowercase();
    let sha = sha.to_ascii_lowercase();
    if !sha.is_empty() && lower.contains(&format!("this reverts commit {sha}")) {
        return true;
    }
    let repo = repo.to_ascii_lowercase();
    lower
        .match_indices(&format!("reverts {repo}#{pr}"))
        .any(|(i, m)| {
            !lower[i + m.len()..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit())
        })
}

/// The bucket label a confidence falls in.
pub fn bucket(conf: f64) -> &'static str {
    if conf >= BUCKET_EDGES[1] {
        "[0.95,1.00]"
    } else {
        "[0.90,0.95)"
    }
}

/// Bucket labels in report order.
pub const BUCKETS: [&str; 2] = ["[0.90,0.95)", "[0.95,1.00]"];

/// One mature self-released PR.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub pr: u64,
    pub confidence: f64,
    pub merged_at: DateTime<Utc>,
    pub reverted: bool,
}

/// Summary of one bucket. `hit_rate` is the share NOT reverted (the release
/// call was right); `None` when the bucket is empty.
#[derive(Debug, Clone, PartialEq)]
pub struct BucketSummary {
    pub bucket: &'static str,
    pub n: usize,
    pub reverted: usize,
    pub hit_rate: Option<f64>,
}

/// Per-bucket counts and hit rates, in [`BUCKETS`] order. Confidences below
/// the first edge (a lowered threshold) fall in the first bucket.
pub fn summarize(rows: &[Row]) -> Vec<BucketSummary> {
    BUCKETS
        .iter()
        .map(|b| {
            let in_b: Vec<&Row> = rows.iter().filter(|r| bucket(r.confidence) == *b).collect();
            let n = in_b.len();
            let reverted = in_b.iter().filter(|r| r.reverted).count();
            BucketSummary {
                bucket: b,
                n,
                reverted,
                hit_rate: (n > 0).then(|| (n - reverted) as f64 / n as f64),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(conf: &str) -> String {
        format!(
            "{MERGE_RISK_SELF_RELEASE_MARKER}\n**Champion self-release** (head abc):\n\n- **Axis**: x\n- **Confidence**: {conf} (threshold 0.9)\n- **Evidence**: y\n"
        )
    }

    #[test]
    fn confidence_valid_and_invalid() {
        assert_eq!(parse_confidence(&rec("0.93")), Ok(0.93));
        assert!(parse_confidence(&rec("abc")).is_err());
        assert!(parse_confidence(&rec("1.5")).is_err());
        assert!(parse_confidence(&rec("-0.1")).is_err());
        assert!(parse_confidence(MERGE_RISK_SELF_RELEASE_MARKER).is_err());
    }

    #[test]
    fn prose_confidence_is_distinct_from_the_threshold() {
        for text in [
            "Confidence 0.97 against the 0.90 threshold.",
            "Threshold 0.90 — confidence: 0.97.",
            "**Confidence** — 0.97—threshold 0.90",
            "Reviewed option 1. Confidence is 0.97.",
            "1. Confidence: 0.97.",
            "Confidence 0.97, threshold 0.90.",
            "Confidence 0.97 (minimum 0.90).",
            "Confidence: 0.97 >= 0.90 threshold.",
            "Assessed at 0.97 confidence (threshold 0.90).",
            "Threshold: **0.90** confidence. Actual confidence: 0.97.",
            "- **Confidence**: 0.90 minimum. Actual confidence: 0.97.",
            "Confidence 0.91 in prose.\n- **Confidence**: 0.97 (threshold 0.90)",
        ] {
            assert_eq!(parse_confidence(text), Ok(0.97), "{text}");
        }
        for text in [
            "Confidence threshold: 0.90",
            "(minimum confidence: 0.90)",
            "Required 0.90 confidence",
            "Self-release requires confidence: 0.90.",
            "Self-release requires at least 0.90 confidence.",
            "Confidence must be at least 0.90.",
            "Confidence >= 0.90.",
            "Policy: ≥ 0.90 confidence.",
            "0.90 confidence (minimum required).",
            "Confidence: 0.90(minimum).",
            "Confidence: 0.90 (minimum for self-release).",
            "0.90 confidence is required.",
            "Threshold: 0.90 confidence.",
            "The threshold is 0.90 confidence.",
            "Confidence: 0.90 minimum.",
            "Confidence 0.90 was the minimum.",
            "- **Confidence**: threshold 0.90.",
            "1. Confidence was not recorded.",
            "2) **Confidence** was not recorded.",
        ] {
            assert_eq!(parse_confidence(text), Err("missing confidence".into()), "{text}");
        }
        for token in ["unknown", "NaN", "-0.2", "1.3", "0.97oops", "0.9.7"] {
            assert!(
                parse_confidence(&format!("Confidence {token} against threshold 0.90")).is_err()
            );
        }
    }

    #[test]
    fn wrapped_confidence_respects_record_boundaries() {
        let record = "Confidence 0.91.\n- **Confidence**:\r\n  0.97 against the threshold.";
        assert_eq!(parse_confidence(record), Ok(0.97));
        for record in [
            "Confidence\n \t\n0.97",
            "Confidence  \n0.97",
            "Confidence\n- 0.97",
            "Confidence\n1. 0.97",
            "Confidence\n<!-- champion:merge-risk-self-release -->\n0.97",
        ] {
            assert_eq!(parse_confidence(record), Err("missing confidence".into()), "{record}");
        }
    }

    #[test]
    fn confidence_from_november_release_records() {
        for (text, score) in [
            // sky130-ldo#710, loom-ui#6962, gf180-gate-driver#564, klayout-tools#7851
            ("My confidence is 0.96 against the 0.90 threshold.", 0.96),
            ("- **Confidence** is 0.99 against the effective 0.9 threshold.", 0.99),
            ("I assessed review depth at 0.97 confidence against the 0.90 threshold.", 0.97),
            (
                "- **Confidence.** 0.97 against the repository's effective 0.90 threshold.",
                0.97,
            ),
        ] {
            let record = format!("{MERGE_RISK_SELF_RELEASE_MARKER}\n{text}");
            assert_eq!(recorded_confidence(&[record]), Ok(Some(score)), "{text}");
        }
    }

    #[test]
    fn recorded_confidence_uses_marker_and_last_record() {
        assert_eq!(recorded_confidence(&["hello".into()]), Ok(None));
        let v = vec![rec("0.91"), "noise".into(), rec("0.97")];
        assert_eq!(recorded_confidence(&v), Ok(Some(0.97)));
        assert!(recorded_confidence(&[rec("nan")]).is_err());
    }

    #[test]
    fn recorded_confidence_matches_marker_mid_body() {
        // The live Champion pre-merge comment shape (#13846): merge-criteria
        // prose first, the self-release marker embedded after it, then the
        // Confidence bullet. The record must still be recognised.
        let live = format!(
            "Champion Auto-Merge: merging.\n\n\
             - All CI checks passing\n- Updated recently (0 hours ago)\n\n\
             {MERGE_RISK_SELF_RELEASE_MARKER}\n\
             **Champion self-release** (head 7743de6f):\n\n\
             - **Axis**: Judge review depth\n\
             - **Confidence**: 0.93 (threshold 0.9)\n\
             - **Evidence**: revertability: git revert -m 1 fully undoes it\n"
        );
        assert_eq!(recorded_confidence(&[live]), Ok(Some(0.93)));
        // A marker quoted inside a prose line is not a record.
        let quoted = format!("As the notice says, {MERGE_RISK_SELF_RELEASE_MARKER} applies.");
        assert_eq!(recorded_confidence(&[quoted]), Ok(None));
    }

    #[test]
    fn maturity_at_exactly_seven_days() {
        let now: DateTime<Utc> = "2026-10-31T00:00:00Z".parse().unwrap();
        assert!(is_mature("2026-10-24T00:00:00Z".parse().unwrap(), now, 7));
        assert!(!is_mature("2026-10-24T00:00:01Z".parse().unwrap(), now, 7));
    }

    #[test]
    fn revert_matching() {
        let sha = "deadbeef";
        assert!(reverts("Revert x\n\nThis reverts commit DEADBEEF.", sha, "o/r", 5));
        assert!(!reverts("This reverts commit cafe", sha, "o/r", 5));
        assert!(reverts("Reverts o/r#5", sha, "o/r", 5));
        assert!(!reverts("Reverts o/r#55", sha, "o/r", 5));
        assert!(!reverts("unrelated", sha, "o/r", 5));
    }

    #[test]
    fn buckets_and_hit_rate() {
        let t: DateTime<Utc> = "2026-10-01T00:00:00Z".parse().unwrap();
        let row = |pr, confidence, reverted| Row {
            pr,
            confidence,
            merged_at: t,
            reverted,
        };
        assert_eq!(bucket(0.90), "[0.90,0.95)");
        assert_eq!(bucket(0.95), "[0.95,1.00]");
        assert_eq!(bucket(1.0), "[0.95,1.00]");
        let s = summarize(&[row(1, 0.9, true), row(2, 0.92, false), row(3, 0.99, false)]);
        assert_eq!((s[0].n, s[0].reverted, s[0].hit_rate), (2, 1, Some(0.5)));
        assert_eq!((s[1].n, s[1].reverted, s[1].hit_rate), (1, 0, Some(1.0)));
        let z = summarize(&[]);
        assert_eq!((z[0].n, z[0].hit_rate), (0, None));
    }
}
