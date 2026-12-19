//! `loom-daemon ratification-lane status <PR>` — the read-only report that
//! names, for a PR's current head, the **effective** ee- and market-key
//! review markers and flags the superseded duplicates the pre-#14800 retry
//! bug piled up (#14834), then reads the **gate** off them (#15870, #16711):
//! whether both keys approve at this head. No operator sign-off is a gate
//! fact (#16708); a PASS names the post-merge veto instead. Only reads: no
//! dispatch, no post, no edit, no hold release. A HOLD is not an error (the
//! command exits non-zero only when the head or the comment history cannot
//! be read).
//!
//! It also prints this host's attempt bound for that head (#15315): per key,
//! the counted attempts in the trailing window from the workspace's attempt
//! ledger, and `CAPPED until <time>` for a key the lane will not dispatch
//! again until then. There is no verb to clear it: deleting the ledger file
//! the block names is the reset.
//!
//! When a key is missing it also prints what the **lane's selection** would
//! do with the head (#17492), by the rule a tick applies: `LANE: ELIGIBLE`
//! with the keys it would dispatch, or the one reason it passes the head
//! over — the ratification hold's detector is Clear, both keys are marked, a
//! read failed, the lane is off in this workspace. A `GATE: HOLD` is the two
//! keys' markers alone and is not a review obligation. The row states the
//! head's eligibility and never promises a launch: the attempt cap is this
//! host's, and a backoff and the settled verdicts are the lane daemon's own
//! memory.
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
use crate::role_runner::ratification_gate::{evaluate_gate, GateVerdict, WaitingOn};
use crate::role_runner::ratification_lane::{
    decide_pr, resolve_status, Config, Decision, GhPrSource, Key, KeyStatus, LaneStatus,
    MarkerLink, Outcome,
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
    /// printed as MISSING. Then the gate's answer — PASS when both keys
    /// approve this head (no operator sign-off is needed; the operator may
    /// veto after the merge), else HOLD with what it waits on. While a key
    /// is missing, what the lane's own selection would do with this head
    /// (#17492): dispatch the missing keys, or the reason it passes the
    /// head over. Then this host's attempt bound for that head (#15315):
    /// each key's counted attempts in the window, and CAPPED until the time
    /// the lane may dispatch it again. Exits non-zero when the PR head or
    /// the comment history cannot be read; an unreadable attempt ledger is
    /// reported, not an error.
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
    let status = resolve_status(&record.head_sha, nwo, pr, &comments);
    let gate = evaluate_gate(&status);
    let path = ledger_path(root);
    let ledger = crate::role_runner::ratification_attempts::load(&path);
    let view = AttemptsView {
        path: &path,
        nwo,
        pr,
        head: &status.head_sha,
        now: chrono::Utc::now(),
    };
    // What the lane's own selection would do with this head (#17492), by
    // the rule a tick applies, under this workspace's lane configuration.
    // Only a head a key is missing at needs it: with both marked the lane
    // has nothing to dispatch. The independence rule reads the lane
    // daemon's session id, which this process does not have.
    let lane = Config::from_effective(&crate::config_resolver::resolve_effective_config(root));
    let decision = (!gate.passes())
        .then(|| decide_pr(&lane, None, &source, pr, &status.head_sha))
        .flatten();
    Ok(report_text(
        &record.author,
        &status,
        &gate,
        decision.as_ref(),
        ledger.as_ref().map_err(String::as_str),
        &view,
    ))
}

/// The report's text from what its reads found; `view` names the PR.
fn report_text(
    author: &crate::comment_trust::Author,
    status: &LaneStatus,
    gate: &GateVerdict,
    decision: Option<&Decision>,
    ledger: Result<&Ledger, &str>,
    view: &AttemptsView<'_>,
) -> String {
    let mut out = format!("{}#{}\n", view.nwo, view.pr);
    out.push_str(&format!("Reviewed head: {}\n", status.head_sha));
    out.push_str(&format!("PR author: {}\n", author_label(author)));
    out.push_str(&key_row(&status.ee));
    out.push('\n');
    out.push_str(&key_row(&status.market));
    out.push('\n');
    out.push_str(&verdict_row(gate, status));
    out.push('\n');
    if !gate.passes() {
        out.push_str(&lane_row(decision, &capped_keys(ledger, view)));
        out.push('\n');
    }
    out.push_str(&attempts_block(ledger, view));
    out.push('\n');
    out
}

/// The keys this host's ledger holds at the attempt cap for the head.
fn capped_keys(ledger: Result<&Ledger, &str>, v: &AttemptsView<'_>) -> Vec<Key> {
    let Ok(ledger) = ledger else {
        return Vec::new();
    };
    [Key::Ee, Key::Market]
        .into_iter()
        .filter(|key| {
            key_attempts(ledger, v.nwo, v.pr, v.head, *key, v.now)
                .capped_until
                .is_some()
        })
        .collect()
}

fn key_list(keys: &[Key]) -> String {
    keys.iter().map(|k| k.wire()).collect::<Vec<_>>().join(", ")
}

/// The lane's selection decision for the head (#17492): whether the lane's
/// own policy — the ratification hold's detector on the change list, then
/// the trusted markers — would dispatch the missing keys here and, when it
/// would not, the one reason. It states the head's eligibility and nothing
/// more: the attempt cap on the next block is this host's, and a backoff
/// and the settled verdicts are the lane daemon's own memory, which no
/// other process reads. It never promises a launch.
fn lane_row(decision: Option<&Decision>, capped: &[Key]) -> String {
    let Some(d) = decision else {
        return "LANE: off — the ratification lane is not enabled for this workspace \
                (ratificationLane.enabled, with both instruction pins), so no lane dispatches \
                a key for this PR from here."
            .to_string();
    };
    match &d.outcome {
        Outcome::Eligible { missing } => {
            let mut row = format!(
                "LANE: ELIGIBLE — {}: ratification-by-merge is declared at this head; the lane's \
                 selection would dispatch: {}.",
                d.files.join(", "),
                key_list(missing)
            );
            if !capped.is_empty() {
                row.push_str(&format!(
                    " On this host {} at the attempt cap (below).",
                    key_list(capped)
                ));
            }
            row.push_str(
                " That is the head's eligibility: a backoff and the settled verdicts are the \
                 lane daemon's own memory and cannot be read from here.",
            );
            row
        }
        Outcome::Clear => {
            "LANE: not eligible — the ratification hold's detector is Clear: no changed \
             candidate file declares ratification-by-merge, so the lane passes this head \
             over. GATE: HOLD above is the two keys' markers alone; it is not a review \
             obligation."
                .to_string()
        }
        Outcome::Complete => {
            "LANE: settled — both keys are marked at this head; the lane dispatches nothing."
                .to_string()
        }
        Outcome::Unreadable(read) => format!(
            "LANE: unknown — the {} could not be read ({}); the lane selects nothing it could \
             not read and reads again on its next tick.",
            read.label(),
            d.why
        ),
        Outcome::Refused { .. } => {
            "LANE: refused — the lane session that built this PR is the one asking; another \
             session's lane dispatches the keys."
                .to_string()
        }
    }
}

/// `@login`, or `unknown` when the forge's PR record named no author.
fn author_label(author: &crate::comment_trust::Author) -> String {
    author
        .login
        .as_deref()
        .map(|l| format!("@{}", l.trim()))
        .unwrap_or_else(|| "unknown (the PR record named no author)".to_string())
}

/// The gate's answer, with what it waits on when it holds.
fn verdict_row(gate: &GateVerdict, status: &LaneStatus) -> String {
    match gate {
        GateVerdict::Pass => {
            "GATE: PASS — both keys approve this head. No operator sign-off is needed \
                              (#16708): the operator may veto within 24 hours of the merge \
                              (ratification-lane.md, \"The post-merge veto\")."
                .to_string()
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
    }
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
    use crate::champion_hold::ratification::{ChangedFile, Comment};
    use crate::role_runner::ratification_lane::{
        decide_pr, Key, MarkerFormat, MarkerLink, OpenPr, PrSource,
    };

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
    fn verdict_row_names_what_it_waits_on_and_the_veto_on_a_pass() {
        // EE approves; market's only marker is legacy, so it carries no verdict.
        let status = status(
            Some(ratify_key(1, "2026-11-28T10:00:00", "approve", "ratification-ee")),
            Some(link(2, "2026-11-28T10:01:00")),
        );
        let hold = GateVerdict::Hold(vec![WaitingOn::Key {
            key: Key::Market,
            verdict: None,
        }]);
        let row = verdict_row(&hold, &status);
        assert_eq!(
            row,
            "GATE: HOLD — waiting on: market key (its marker is legacy and carries no verdict)."
        );
        assert!(!row.contains("operator"), "{row}");

        // #16711: a pass needs no operator sign-off and names the veto.
        let row = verdict_row(&GateVerdict::Pass, &status);
        assert!(row.starts_with("GATE: PASS — both keys approve this head."), "{row}");
        assert!(row.contains("No operator sign-off is needed"), "{row}");
        assert!(row.contains("veto within 24 hours of the merge"), "{row}");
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

    /// A forge with one open PR, PR 7 at [`HEAD`], whose reads the test sets.
    struct Forge {
        files: Result<Vec<ChangedFile>, String>,
        comments: Result<Vec<Comment>, String>,
        /// Why a candidate file's head content could not be read.
        failure: Option<String>,
    }

    impl Default for Forge {
        fn default() -> Self {
            Self {
                files: Ok(Vec::new()),
                comments: Ok(Vec::new()),
                failure: None,
            }
        }
    }

    impl PrSource for Forge {
        fn open_prs(&self) -> Vec<OpenPr> {
            vec![OpenPr {
                number: 7,
                author: "alice".into(),
                head_sha: HEAD.into(),
                base_ref: Some("main".into()),
            }]
        }
        fn files(
            &self,
            _pr: u64,
            _hold: &crate::champion_hold::ratification::Config,
        ) -> Result<Vec<ChangedFile>, String> {
            self.files.clone()
        }
        fn trusted_comments(&self, _pr: u64) -> Result<Vec<Comment>, String> {
            self.comments.clone()
        }
        fn read_failure(&self, _pr: u64, _path: &str) -> Option<String> {
            self.failure.clone()
        }
    }

    fn lane() -> Config {
        Config::from_effective(&serde_json::json!({"ratificationLane": {
            "enabled": true,
            "ee": {"repo": "o/ee", "path": "i.md", "commit": "abc"},
            "market": {"repo": "o/mk", "path": "i.md", "commit": "def"}
        }}))
    }

    fn changed(name: &str, content: Option<&str>) -> ChangedFile {
        ChangedFile {
            filename: name.into(),
            previous_filename: None,
            status: "modified".into(),
            head_content: content.map(str::to_string),
        }
    }

    fn legacy(key: &str) -> Comment {
        Comment::new("loom[bot]", &format!("<!-- ratify:key={key} sha={HEAD} -->"))
    }

    /// The report for PR 7 with both keys missing, assembled as
    /// [`status_report`] assembles it: the lane's own decision by the rule a
    /// tick applies, with this host's ledger capped for EE or not.
    fn report_with(cfg: &Config, forge: &Forge, capped: bool) -> String {
        let mut ledger = Ledger::default();
        if capped {
            ledger.attempts = ["10:00:00", "11:00:00", "12:00:00"]
                .map(|clock| attempt(Key::Ee, &format!("2026-11-22T{clock}Z")))
                .to_vec();
        }
        let status = status(None, None);
        let gate = GateVerdict::Hold(
            [Key::Ee, Key::Market]
                .map(|key| WaitingOn::Key { key, verdict: None })
                .to_vec(),
        );
        let decision = decide_pr(cfg, None, forge, 7, HEAD);
        report_text(
            &Default::default(),
            &status,
            &gate,
            decision.as_ref(),
            Ok(&ledger),
            &view("2026-11-22T13:00:00Z"),
        )
    }

    /// #17492: a head the gate holds for both keys is one the lane's own
    /// selection — read by the rule a tick applies, under the workspace's
    /// lane configuration — says it would dispatch. The row is the head's
    /// eligibility: what this host adds is named beside it, never promised.
    #[test]
    fn the_report_says_the_lane_would_dispatch_for_an_eligible_partial_record() {
        let record = "- **Status**: PARTIALLY RATIFIED — row 1 is ratified; rows 2–8 stay **proposed**.\nThe ratification act is the EE and market review recorded on that head, the operator's ratification, and the merge commit.";
        let forge = Forge {
            files: Ok(vec![
                changed("spec/README.md", Some("Status: row 1 ratified; rows 2–8 proposed.")),
                changed("spec/decision-records/DR-0001-target-spec.md", Some(record)),
            ]),
            ..Forge::default()
        };
        let text = report_with(&lane(), &forge, false);
        assert!(text.contains("GATE: HOLD — waiting on: ee key, market key.\n"), "{text}");
        assert!(
            text.contains(
                "LANE: ELIGIBLE — spec/decision-records/DR-0001-target-spec.md: \
                 ratification-by-merge is declared at this head; the lane's selection would \
                 dispatch: ee, market."
            ),
            "{text}"
        );
        assert!(text.contains("cannot be read from here"), "{text}");
        assert!(!text.contains("attempt cap"), "{text}");
        let (gate_at, lane_at, attempts_at) = (
            text.find("GATE:").unwrap(),
            text.find("LANE:").unwrap(),
            text.find("Attempts on this host").unwrap(),
        );
        assert!(gate_at < lane_at && lane_at < attempts_at, "{text}");
        // The marker, gate and attempt blocks read as they did.
        assert!(text.contains("ee: MISSING — no trusted ee marker names this head"), "{text}");
        assert!(
            text.contains("\n  ee: 0/3 counted withheld at this head in the last 24h"),
            "{text}"
        );

        // A key this host holds at its attempt cap is named, not promised.
        let text = report_with(&lane(), &forge, true);
        assert!(text.contains(" On this host ee at the attempt cap (below)."), "{text}");
        assert!(text.contains("ee: CAPPED until"), "{text}");
    }

    /// #17492: an ordinary PR shows the same `GATE: HOLD` as a ratification
    /// PR — the gate is the markers alone — and the row says why no lane
    /// will work on it; an input the lane could not read says so too.
    #[test]
    fn the_report_names_a_clear_detector_for_an_ordinary_pr_and_an_unreadable_input() {
        let code = Forge {
            files: Ok(vec![changed("src/lib.rs", Some("fn main(){}"))]),
            ..Forge::default()
        };
        let text = report_with(&lane(), &code, false);
        assert!(text.contains("GATE: HOLD — waiting on: ee key, market key."), "{text}");
        assert!(
            text.contains(
                "LANE: not eligible — the ratification hold's detector is Clear: no changed \
                 candidate file declares ratification-by-merge, so the lane passes this head \
                 over. GATE: HOLD above is the two keys' markers alone; it is not a review \
                 obligation."
            ),
            "{text}"
        );

        // Each read that can fail names itself and why.
        let blind = Forge {
            files: Err("exit 1: HTTP 502".into()),
            ..Forge::default()
        };
        let text = report_with(&lane(), &blind, false);
        assert!(
            text.contains(
                "LANE: unknown — the change list could not be read (exit 1: HTTP 502); the lane \
                 selects nothing it could not read and reads again on its next tick."
            ),
            "{text}"
        );
        let torn = Forge {
            files: Ok(vec![changed("spec/target-spec.md", None)]),
            failure: Some("exit 1: HTTP 404".into()),
            ..Forge::default()
        };
        let text = report_with(&lane(), &torn, false);
        assert!(
            text.contains(
                "LANE: unknown — the head content could not be read (spec/target-spec.md \
                 (exit 1: HTTP 404)); the lane selects nothing it could not read and reads \
                 again on its next tick."
            ),
            "{text}"
        );
        let deaf = Forge {
            files: Ok(vec![changed(
                "ratification/requests/x.md",
                Some("Ratified on merge."),
            )]),
            comments: Err("exit 1: HTTP 503".into()),
            ..Forge::default()
        };
        let text = report_with(&lane(), &deaf, false);
        assert!(
            text.contains(
                "LANE: unknown — the trusted comment history could not be read (exit 1: \
                 HTTP 503); the lane selects nothing it could not read and reads again on its \
                 next tick."
            ),
            "{text}"
        );
    }

    /// #17492: a lane that is off in this workspace says so; a PR with both
    /// keys marked is settled for the lane even while the gate holds on a
    /// verdict; a passing gate prints no lane row at all.
    #[test]
    fn the_report_says_off_and_settled_and_prints_no_lane_row_on_a_pass() {
        let forge = Forge {
            files: Ok(vec![changed(
                "ratification/requests/x.md",
                Some("Ratified on merge."),
            )]),
            ..Forge::default()
        };
        let text = report_with(&Config::disabled(), &forge, false);
        assert!(
            text.contains(
                "LANE: off — the ratification lane is not enabled for this workspace \
                 (ratificationLane.enabled, with both instruction pins), so no lane dispatches \
                 a key for this PR from here."
            ),
            "{text}"
        );

        // Legacy markers carry no verdict, so the gate holds — and both keys
        // are marked, so the lane has nothing to dispatch.
        let marked = Forge {
            comments: Ok(vec![legacy("ee"), legacy("market")]),
            ..forge
        };
        let text = report_with(&lane(), &marked, false);
        assert!(text.contains("GATE: HOLD"), "{text}");
        assert!(
            text.contains(
                "LANE: settled — both keys are marked at this head; the lane dispatches nothing."
            ),
            "{text}"
        );

        let passing = status(
            Some(ratify_key(1, "2026-11-28T10:00:00", "approve", "ratification-ee")),
            Some(ratify_key(2, "2026-11-28T10:01:00", "competitive", "ratification-market")),
        );
        let ledger = Ledger::default();
        let text = report_text(
            &Default::default(),
            &passing,
            &GateVerdict::Pass,
            None,
            Ok(&ledger),
            &view("2026-11-22T13:00:00Z"),
        );
        assert!(text.contains("GATE: PASS"), "{text}");
        assert!(!text.contains("LANE:"), "{text}");
        assert!(text.contains("Attempts on this host"), "{text}");
    }
}
