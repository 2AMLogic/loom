//! `loom-daemon ratification-lane status <PR>` — the read-only report that
//! names, for a PR's current head, the **effective** ee- and market-key
//! review markers and flags the superseded duplicates the pre-#14800 retry
//! bug piled up (#14834), then reads the **gate** off them (#15870): whether
//! both keys approve at this head and an operator other than the author
//! approved it with a GitHub review — and, when the PR's author is an
//! operator, says so before anyone asks GitHub for a review it will refuse
//! (HTTP 422 on the author's own PR) and names the path to an independently
//! opened PR at the same commit. Only reads: no dispatch, no post, no edit,
//! no hold release. The report explains; the human retains the ratification
//! decision, and a HOLD is not an error (the command exits non-zero only
//! when the head, the comment history or the review history cannot be read).
//!
//! It also prints this host's attempt bound for that head (#15315): per key,
//! the counted attempts in the trailing window from the workspace's attempt
//! ledger, and `CAPPED until <time>` for a key the lane will not dispatch
//! again until then. There is no verb to clear it: deleting the ledger file
//! the block names is the reset.
//!
//! The sub-action enum lives here, not in `root.rs`, because that file is
//! frozen by the file-size ratchet — the same reason `cli::inflight` is
//! shaped this way.

use anyhow::{anyhow, Result};
use clap::Subcommand;
use std::path::{Path, PathBuf};

use crate::role_runner::ratification_attempts::{
    key_attempts, ledger_path, Ledger, ATTEMPT_WINDOW_HOURS, MAX_COUNTED_ATTEMPTS_PER_WINDOW,
};
use crate::role_runner::ratification_gate::{evaluate_gate, GateReport, GateVerdict, WaitingOn};
use crate::role_runner::ratification_lane::{
    resolve_status, GhPrSource, Key, KeyStatus, LaneStatus, MarkerLink,
};

#[derive(Subcommand)]
pub(crate) enum Action {
    /// Print the effective ee- and market-key review markers for a PR's
    /// current head, flagging superseded duplicates (#14834), and the gate
    /// they add up to (#15870). Read-only.
    ///
    /// Prints the reviewed head SHA and the PR's author, then one row per key
    /// linking the effective review (with its verdict and reviewer) and its
    /// superseded duplicates; a key a complete read finds no marker for is
    /// printed as MISSING. Then the operator approval the gate counts on
    /// this head (a GitHub review, never a comment), the gate's answer —
    /// PASS when both keys approve and an operator other than the author
    /// approved this head, else HOLD with what it waits on — and, when the
    /// author is an operator, the collision and the path to ratify the same
    /// commit through an independently opened PR. Then this host's attempt
    /// bound for that head (#15315): each key's counted attempts in the
    /// window, and CAPPED until the time the lane may dispatch it again.
    /// Exits non-zero when the PR head, the comment history or the review
    /// history cannot be read; an unreadable attempt ledger is reported, not
    /// an error.
    Status {
        /// The PR number.
        #[arg(value_name = "PR")]
        pr: u64,

        /// The `owner/name` repository. Defaults to the current directory's
        /// git remote.
        #[arg(long, value_name = "NWO")]
        repo: Option<String>,

        /// Workspace root for config and trust resolution. Defaults to the
        /// current directory.
        #[arg(long, value_name = "PATH")]
        root: Option<PathBuf>,
    },
}

pub(crate) fn handle(action: Action) -> Result<()> {
    let Action::Status { pr, repo, root } = action;
    let root = match root {
        Some(r) => r,
        None => std::env::current_dir()
            .map_err(|e| anyhow!("could not resolve the working directory: {e}"))?,
    };
    let nwo = match repo {
        Some(n) => n,
        None => crate::credential_preflight::nwo_from_git_remote(&root).ok_or_else(|| {
            anyhow!(
                "could not resolve the repository from {}; pass --repo owner/name",
                root.display()
            )
        })?,
    };
    print!("{}", status_report(&root, &nwo, pr)?);
    Ok(())
}

/// The whole report for `nwo#pr`: every forge read it needs, then the text.
/// Each line ends with a newline.
pub(crate) fn status_report(root: &Path, nwo: &str, pr: u64) -> Result<String> {
    let policy = crate::comment_trust::TrustPolicy::for_root(root);
    let source = GhPrSource::new(root, nwo, &policy);
    let record = source
        .pr_record(pr)
        .map_err(|why| anyhow!("{nwo}#{pr}: head could not be read: {why}"))?;
    let comments = source
        .marker_comments(pr)
        .map_err(|why| anyhow!("{nwo}#{pr}: {why}"))?;
    let reviews = source
        .pr_reviews(pr)
        .map_err(|why| anyhow!("{nwo}#{pr}: {why}"))?;
    let status = resolve_status(&record.head_sha, nwo, pr, &comments);
    let gate = evaluate_gate(&status, &record.author, &reviews, &policy);
    let path = ledger_path(root);
    let ledger = crate::role_runner::ratification_attempts::load(&path);
    let view = AttemptsView {
        path: &path,
        nwo,
        pr,
        head: &status.head_sha,
        now: chrono::Utc::now(),
    };
    let mut out = format!("{nwo}#{pr}\n");
    out.push_str(&format!("Reviewed head: {}\n", status.head_sha));
    out.push_str(&format!("PR author: {}\n", author_label(&record.author)));
    out.push_str(&key_row(&status.ee));
    out.push('\n');
    out.push_str(&key_row(&status.market));
    out.push('\n');
    out.push_str(&gate_block(&gate, &status, nwo, pr));
    out.push_str(&attempts_block(ledger.as_ref().map_err(String::as_str), &view));
    out.push('\n');
    Ok(out)
}

/// `@login`, or `unknown` when the forge's PR record named no author.
fn author_label(author: &crate::comment_trust::Author) -> String {
    author
        .login
        .as_deref()
        .map(|l| format!("@{}", l.trim()))
        .unwrap_or_else(|| "unknown (the PR record named no author)".to_string())
}

/// The operator approval, the gate's answer and — when the author is an
/// operator — the collision with its path, as one block.
fn gate_block(gate: &GateReport, status: &LaneStatus, nwo: &str, pr: u64) -> String {
    let mut out = String::new();
    out.push_str(&operator_row(gate));
    out.push('\n');
    out.push_str(&verdict_row(gate, status));
    out.push('\n');
    if let Some(collision) = &gate.collision {
        out.push_str(&collision_block(collision, &status.head_sha, nwo, pr));
    }
    out
}

/// Who approved: the review the gate counts, or why there is none. With a
/// collision the lack is explained as the collision it is, not left as a
/// silence the operator would break by asking GitHub for a review it
/// refuses.
fn operator_row(gate: &GateReport) -> String {
    match (&gate.operator, &gate.collision) {
        (Some(a), _) => {
            let link = a
                .url
                .as_deref()
                .map(|u| format!(" {u}"))
                .unwrap_or_default();
            format!(
                "Operator approval: @{} APPROVED this head{link}",
                a.login
            )
        }
        (None, Some(c)) => format!(
            "Operator approval: none on this head — @{author} is this PR's author and an operator, and GitHub \
             rejects an approving review on your own pull request (HTTP 422), so that account cannot record \
             it here.",
            author = c.author
        ),
        (None, None) => {
            "Operator approval: none on this head — no operator other than the author has a standing APPROVED \
             review here."
                .to_string()
        }
    }
}

/// The gate's answer, with what it waits on when it holds.
fn verdict_row(gate: &GateReport, status: &LaneStatus) -> String {
    match &gate.verdict {
        GateVerdict::Pass => {
            let who = gate
                .operator
                .as_ref()
                .map(|a| format!("@{}", a.login))
                .unwrap_or_default();
            format!("GATE: PASS — both keys approve and {who} approved this head.")
        }
        GateVerdict::Hold(waiting) => {
            let parts: Vec<String> = waiting.iter().map(|w| waiting_text(w, status)).collect();
            format!("GATE: HOLD — waiting on: {}.", parts.join(", "))
        }
    }
}

fn waiting_text(w: &WaitingOn, status: &LaneStatus) -> String {
    match w {
        WaitingOn::Key {
            key,
            verdict: Some(v),
        } => format!("{} key (verdict {v})", key.wire()),
        WaitingOn::Key { key, verdict: None } if status.key(*key).effective.is_some() => {
            format!("{} key (its marker is legacy and carries no verdict)", key.wire())
        }
        WaitingOn::Key { key, verdict: None } => format!("{} key", key.wire()),
        WaitingOn::OperatorApproval => "operator approval".to_string(),
    }
}

/// The collision, and the audited path to ratify the same commit without
/// it. Nothing here touches the original PR: it stays open, unedited, as the
/// evidence trail, and the operator's approval stays a GitHub review on the
/// companion's head.
fn collision_block(
    c: &crate::role_runner::ratification_gate::IdentityCollision,
    head: &str,
    nwo: &str,
    pr: u64,
) -> String {
    let author = &c.author;
    format!(
        "Author/operator collision: this PR was opened by @{author}, who is an operator. GitHub refuses an\n\
         approving review on the author's own pull request (HTTP 422), so @{author} can never record the\n\
         operator approval on this PR, whatever the keys say. Another operator may approve this head here\n\
         instead. With a sole operator, ratify the same commit through a companion PR:\n\
         \x20 1. Open a companion PR at the same commit {head} from a non-operator identity — the Builder\n\
         \x20    lane opens PRs as the fleet App. Name {nwo}#{pr} and {head} in its body, and keep this PR\n\
         \x20    open and unedited as the evidence trail.\n\
         \x20 2. Let the lane apply both keys on the companion: a marker is bound to its PR by block=, so\n\
         \x20    this PR's keys do not carry over.\n\
         \x20 3. Approve the companion's head with a GitHub review (Approve), not a comment. The gate counts\n\
         \x20    it only while it names {head}: a new commit invalidates the keys and the approval alike.\n"
    )
}

/// What the attempt block reports on.
struct AttemptsView<'a> {
    path: &'a Path,
    nwo: &'a str,
    pr: u64,
    head: &'a str,
    now: chrono::DateTime<chrono::Utc>,
}

/// This host's attempt bound for the head (#15315), from the same
/// [`key_attempts`] the lane gates on: per key, its counted attempts in the
/// window (one line each) and, when capped, the release time. An unreadable
/// ledger is named, with what the lane does about it.
fn attempts_block(ledger: Result<&Ledger, &str>, v: &AttemptsView<'_>) -> String {
    let mut out = format!("Attempts on this host ({}):", v.path.display());
    let ledger = match ledger {
        Ok(l) => l,
        Err(why) => {
            out.push_str(&format!(
                "\n  ledger unreadable ({why}); the lane treats it as empty and caps nothing"
            ));
            return out;
        }
    };
    for key in [Key::Ee, Key::Market] {
        let k = key_attempts(ledger, v.nwo, v.pr, v.head, key, v.now);
        let n = k.counted.len();
        let counted = format!(
            "{n}/{MAX_COUNTED_ATTEMPTS_PER_WINDOW} counted withheld at this head in the last {ATTEMPT_WINDOW_HOURS}h"
        );
        out.push_str(&match k.capped_until {
            Some(until) => format!(
                "\n  {}: CAPPED until {} — {counted}",
                key.wire(),
                until.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
            ),
            None => format!("\n  {}: {counted}", key.wire()),
        });
        for a in &k.counted {
            out.push_str(&format!(
                "\n    {} {}",
                a.at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                a.class
            ));
        }
    }
    out.push_str(
        "\n  (launch refusals and host failures are not counted; see \
         loom.ratification.<key>.pre_launch_failed. Delete the file to reset.)",
    );
    out
}

/// One key's block: the effective link (or the explicit missing-key line)
/// with the marker's verdict and reviewer when it carries them, then one
/// indented line per superseded duplicate.
fn key_row(k: &KeyStatus) -> String {
    let mut out = match &k.effective {
        Some(m) => format!(
            "{}: effective {} {} ({}){}",
            k.key.wire(),
            stamp(m),
            m.url,
            m.format.label(),
            marker_fields(m)
        ),
        None => format!(
            "{}: MISSING — no trusted {} marker names this head",
            k.key.wire(),
            k.key.wire()
        ),
    };
    for s in &k.superseded {
        out.push_str(&format!(
            "\n  superseded {} {} ({}){}",
            stamp(s),
            s.url,
            s.format.label(),
            marker_fields(s)
        ));
    }
    out
}

/// ` verdict=<v> reviewer=<r>`, the marker's own fields; nothing for a
/// legacy marker, which carries neither.
fn marker_fields(m: &MarkerLink) -> String {
    match (&m.verdict, &m.reviewer) {
        (Some(v), Some(r)) => format!(" verdict={v} reviewer={r}"),
        (Some(v), None) => format!(" verdict={v}"),
        (None, _) => String::new(),
    }
}

/// RFC 3339, second precision — the forge's own comment-creation stamp.
fn stamp(m: &crate::role_runner::ratification_lane::MarkerLink) -> String {
    m.created_at
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::role_runner::ratification_gate::{GateReport, IdentityCollision};
    use crate::role_runner::ratification_lane::{Key, MarkerFormat, MarkerLink};

    fn link(id: u64, at: &str) -> MarkerLink {
        MarkerLink {
            comment_id: id,
            created_at: chrono::NaiveDateTime::parse_from_str(at, "%Y-%m-%dT%H:%M:%S")
                .unwrap()
                .and_utc(),
            url: format!("https://example/pull/7#issuecomment-{id}"),
            format: MarkerFormat::Legacy,
            verdict: None,
            reviewer: None,
        }
    }

    /// A canonical marker's link, with the fields it carries.
    fn ratify_key(id: u64, at: &str, verdict: &str, reviewer: &str) -> MarkerLink {
        MarkerLink {
            format: MarkerFormat::RatifyKey,
            verdict: Some(verdict.into()),
            reviewer: Some(reviewer.into()),
            ..link(id, at)
        }
    }

    #[test]
    fn key_row_names_the_effective_marker_then_superseded_links() {
        let k = KeyStatus {
            key: Key::Market,
            effective: Some(ratify_key(
                30,
                "2026-11-20T19:14:25",
                "adequate-for-catalog",
                "ratification-market",
            )),
            superseded: vec![
                link(20, "2026-11-20T19:00:37"),
                link(25, "2026-11-20T19:05:00"),
            ],
        };
        let row = key_row(&k);
        assert!(row.starts_with("market: effective 2026-11-20T19:14:25Z "), "{row}");
        assert!(
            row.contains("#issuecomment-30 (RATIFY-KEY) verdict=adequate-for-catalog reviewer=ratification-market"),
            "{row}"
        );
        assert!(row.contains("\n  superseded 2026-11-20T19:00:37Z "), "{row}");
        assert!(row.contains("\n  superseded 2026-11-20T19:05:00Z "), "{row}");
        // A legacy marker has no verdict to show and says which format it is.
        assert!(row.contains("(ratify:key, legacy)"), "{row}");
        assert_eq!(row.matches("verdict=").count(), 1, "{row}");
    }

    #[test]
    fn key_row_says_missing_explicitly() {
        let k = KeyStatus {
            key: Key::Ee,
            effective: None,
            superseded: Vec::new(),
        };
        let row = key_row(&k);
        assert!(row.starts_with("ee: MISSING"), "{row}");
        assert!(row.contains("no trusted ee marker"), "{row}");
    }

    fn status(ee: Option<MarkerLink>, market: Option<MarkerLink>) -> LaneStatus {
        LaneStatus {
            head_sha: HEAD.into(),
            ee: KeyStatus {
                key: Key::Ee,
                effective: ee,
                superseded: Vec::new(),
            },
            market: KeyStatus {
                key: Key::Market,
                effective: market,
                superseded: Vec::new(),
            },
        }
    }

    #[test]
    fn gate_block_explains_the_collision_and_the_path_to_a_companion_pr() {
        let status = status(
            Some(ratify_key(1, "2026-11-28T10:00:00", "approve", "ratification-ee")),
            Some(ratify_key(2, "2026-11-28T10:01:00", "competitive", "ratification-market")),
        );
        let gate = GateReport {
            operator: None,
            collision: Some(IdentityCollision {
                author: "rjwalters".into(),
            }),
            verdict: GateVerdict::Hold(vec![WaitingOn::OperatorApproval]),
        };
        let block = gate_block(&gate, &status, "o/r", 9);
        assert!(
            block.starts_with(
                "Operator approval: none on this head — @rjwalters is this PR's author and an operator, \
                 and GitHub rejects an approving review on your own pull request (HTTP 422), so that \
                 account cannot record it here.\n"
            ),
            "{block}"
        );
        assert!(block.contains("GATE: HOLD — waiting on: operator approval.\n"), "{block}");
        assert!(
            block.contains(
                "Author/operator collision: this PR was opened by @rjwalters, who is an operator."
            ),
            "{block}"
        );
        // Actionable and audited: the same commit, from a non-operator
        // identity, this PR named and kept as evidence, approval as a review.
        assert!(
            block.contains(&format!(
                "companion PR at the same commit {HEAD} from a non-operator identity"
            )),
            "{block}"
        );
        assert!(block.contains("Builder"), "{block}");
        assert!(block.contains("o/r#9"), "{block}");
        assert!(block.contains("keep this PR"), "{block}");
        assert!(block.contains("do not carry over"), "{block}");
        assert!(
            block.contains(
                "Approve the companion's head with a GitHub review (Approve), not a comment"
            ),
            "{block}"
        );
        assert!(
            block.contains("a new commit invalidates the keys and the approval alike"),
            "{block}"
        );
        assert!(block.ends_with('\n'), "{block}");
        assert_eq!(block.matches("Author/operator collision").count(), 1, "{block}");
    }

    #[test]
    fn gate_block_without_a_collision_names_what_it_waits_on() {
        use crate::role_runner::ratification_gate::OperatorApproval;
        // EE approves; market's only marker is legacy, so it carries no verdict.
        let status = status(
            Some(ratify_key(1, "2026-11-28T10:00:00", "approve", "ratification-ee")),
            Some(link(2, "2026-11-28T10:01:00")),
        );
        let hold = GateReport {
            operator: None,
            collision: None,
            verdict: GateVerdict::Hold(vec![
                WaitingOn::Key {
                    key: Key::Market,
                    verdict: None,
                },
                WaitingOn::OperatorApproval,
            ]),
        };
        let block = gate_block(&hold, &status, "o/r", 10);
        assert!(
            block.starts_with(
                "Operator approval: none on this head — no operator other than the author has a standing \
                 APPROVED review here.\n"
            ),
            "{block}"
        );
        assert!(
            block.contains(
                "GATE: HOLD — waiting on: market key (its marker is legacy and carries no verdict), \
                 operator approval.\n"
            ),
            "{block}"
        );
        assert!(!block.contains("collision"), "{block}");
        assert!(block.ends_with('\n'), "{block}");

        let pass = GateReport {
            operator: Some(OperatorApproval {
                login: "rjwalters".into(),
                review_id: Some(5),
                url: Some("https://example/pull/10#pullrequestreview-5".into()),
            }),
            collision: None,
            verdict: GateVerdict::Pass,
        };
        let block = gate_block(&pass, &status, "o/r", 10);
        assert!(
            block.contains(
                "Operator approval: @rjwalters APPROVED this head https://example/pull/10#pullrequestreview-5\n"
            ),
            "{block}"
        );
        assert!(
            block.contains("GATE: PASS — both keys approve and @rjwalters approved this head.\n"),
            "{block}"
        );
        assert!(!block.contains("HOLD"), "{block}");
    }

    fn at(s: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(s)
            .unwrap()
            .with_timezone(&chrono::Utc)
    }

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

    fn attempt(key: Key, stamp: &str) -> crate::role_runner::ratification_attempts::AttemptRecord {
        crate::role_runner::ratification_attempts::AttemptRecord {
            repo: "o/r".into(),
            pr: 7,
            head_sha: HEAD.into(),
            key: key.wire().into(),
            class: "verdict_placeholder".into(),
            at: at(stamp),
        }
    }

    fn view(now: &str) -> AttemptsView<'static> {
        AttemptsView {
            path: Path::new("/w/.loom/state/ratification-lane/attempts.json"),
            nwo: "o/r",
            pr: 7,
            head: HEAD,
            now: at(now),
        }
    }

    #[test]
    fn status_shows_attempts_and_capped_line() {
        let ledger = Ledger {
            attempts: vec![
                attempt(Key::Ee, "2026-11-22T10:00:00Z"),
                attempt(Key::Ee, "2026-11-22T11:00:00Z"),
                attempt(Key::Ee, "2026-11-22T12:00:00Z"),
                attempt(Key::Market, "2026-11-22T12:30:00Z"),
                // Another head is never counted here.
                crate::role_runner::ratification_attempts::AttemptRecord {
                    head_sha: "f".repeat(40),
                    ..attempt(Key::Market, "2026-11-22T12:31:00Z")
                },
            ],
            ..Ledger::default()
        };
        let block = attempts_block(Ok(&ledger), &view("2026-11-22T13:00:00Z"));
        assert!(
            block.starts_with(
                "Attempts on this host (/w/.loom/state/ratification-lane/attempts.json):"
            ),
            "{block}"
        );
        assert!(
            block.contains(
                "\n  ee: CAPPED until 2026-11-23T10:00:00Z — 3/3 counted withheld at this head in the last 24h"
            ),
            "{block}"
        );
        assert!(block.contains("\n    2026-11-22T11:00:00Z verdict_placeholder"), "{block}");
        assert!(
            block.contains("\n  market: 1/3 counted withheld at this head in the last 24h\n"),
            "{block}"
        );
        assert!(!block.contains("12:31"), "{block}");
        assert!(block.contains("launch refusals and host failures are not counted"), "{block}");
        assert!(block.contains("pre_launch_failed"), "{block}");

        // A day later the window holds nothing: no cap, no lines.
        let block = attempts_block(Ok(&ledger), &view("2026-11-23T13:00:00Z"));
        assert!(block.contains("\n  ee: 0/3 counted"), "{block}");
        assert!(!block.contains("CAPPED"), "{block}");
    }

    #[test]
    fn attempts_block_reports_an_unreadable_ledger_without_failing() {
        let block = attempts_block(Err("did not parse: EOF"), &view("2026-11-22T13:00:00Z"));
        assert!(block.contains("ledger unreadable (did not parse: EOF)"), "{block}");
        assert!(block.contains("caps nothing"), "{block}");
        assert!(!block.contains("ee:"), "{block}");
    }

    #[test]
    fn documented_invocation_parses_through_the_cli_entry_point() {
        let cli = crate::cli::whole_cli_parse::try_parse_cli(&[
            "loom-daemon",
            "ratification-lane",
            "status",
            "98",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(crate::cli::Commands::RatificationLane {
                action: Action::Status { pr: 98, .. }
            })
        ));
        let with_flags = crate::cli::whole_cli_parse::try_parse_cli(&[
            "loom-daemon",
            "ratification-lane",
            "status",
            "7",
            "--repo",
            "o/r",
            "--root",
            "/tmp/x",
        ])
        .unwrap();
        assert!(matches!(
            with_flags.command,
            Some(crate::cli::Commands::RatificationLane {
                action: Action::Status { pr: 7, .. }
            })
        ));
    }
}
