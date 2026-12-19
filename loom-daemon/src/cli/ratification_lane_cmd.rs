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
//! the block names is the reset. And it prints the operator's key requests
//! on the thread (#17493): pending, consumed, or ignored and why.
//!
//! `loom-daemon ratification-lane request <PR> [--key ee|market]` (#17493)
//! posts an operator's request for the lane to run the keys at the PR's
//! current head, from the account this process's `gh` is authenticated as.
//! The lane honours a request only from an operator — a human account, never
//! an App — so the verb reads that account first and refuses to post as a
//! bot, rather than leave a comment the lane ignores.
//!
//! The sub-action enum lives here, not in `root.rs`, because that file is
//! frozen by the file-size ratchet — the same reason `cli::inflight` is
//! shaped this way.

use anyhow::{anyhow, bail, Result};
use clap::Subcommand;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::role_runner::ratification_attempts::{
    key_attempts, ledger_path, Ledger, ATTEMPT_WINDOW_HOURS, MAX_COUNTED_ATTEMPTS_PER_WINDOW,
};
use crate::role_runner::ratification_gate::{evaluate_gate, GateVerdict, WaitingOn};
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
    /// printed as MISSING. Then the gate's answer — PASS when both keys
    /// approve this head (no operator sign-off is needed; the operator may
    /// veto after the merge), else HOLD with what it waits on. Then this
    /// host's attempt bound for that head (#15315): each key's counted
    /// attempts in the window, and CAPPED until the time the lane may
    /// dispatch it again. Exits non-zero when the PR head or the comment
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

    /// Post an operator's request for the lane to run the ratification keys
    /// at a PR's current head (#17493).
    ///
    /// Reads the PR's head and posts one comment whose first line is
    /// `<!-- loom:ratification-key-request head=<sha> -->` (or with
    /// `key=<ee|market>`, for one key). On its next tick the lane dispatches
    /// the named keys that are still missing at that head — on a PR its own
    /// selection would have passed over — and lifts the attempt cap for one
    /// dispatch per key; it records the consumption on the PR before the
    /// sessions launch. A request from anyone but an operator (a human
    /// account with authority over the repository) is ignored, so the verb
    /// reads the account it would post as and refuses a bot. `--dry-run`
    /// prints the comment and posts nothing.
    Request {
        /// The PR number.
        #[arg(value_name = "PR")]
        pr: u64,

        /// The key to run: `ee` or `market`. Omit it for both.
        #[arg(long, value_name = "KEY")]
        key: Option<String>,

        /// The `owner/name` repository. Defaults to the current directory's
        /// git remote.
        #[arg(long, value_name = "NWO")]
        repo: Option<String>,

        /// Workspace root for config and trust resolution. Defaults to the
        /// current directory.
        #[arg(long, value_name = "PATH")]
        root: Option<PathBuf>,

        /// Print the comment to post and post nothing.
        #[arg(long)]
        dry_run: bool,
    },
}

pub(crate) fn handle(action: Action) -> Result<()> {
    let (root, nwo) = match &action {
        Action::Status { repo, root, .. } | Action::Request { repo, root, .. } => {
            resolve(repo.as_deref(), root.as_deref())?
        }
    };
    match action {
        Action::Status { pr, .. } => {
            print!("{}", status_report(&root, &nwo, pr)?);
            Ok(())
        }
        Action::Request {
            pr, key, dry_run, ..
        } => request(&root, &nwo, pr, key.as_deref(), dry_run),
    }
}

/// The workspace root and the `owner/name` repository a verb acts on.
fn resolve(repo: Option<&str>, root: Option<&Path>) -> Result<(PathBuf, String)> {
    let root = match root {
        Some(r) => r.to_path_buf(),
        None => std::env::current_dir()
            .map_err(|e| anyhow!("could not resolve the working directory: {e}"))?,
    };
    let nwo = match repo {
        Some(n) => n.to_string(),
        None => crate::credential_preflight::nwo_from_git_remote(&root).ok_or_else(|| {
            anyhow!(
                "could not resolve the repository from {}; pass --repo owner/name",
                root.display()
            )
        })?,
    };
    Ok((root, nwo))
}

/// The keys `request` was asked for: one well-formed `--key`, or both.
pub(crate) fn requested_keys(key: Option<&str>) -> Result<Vec<Key>, String> {
    match key {
        None => Ok(vec![Key::Ee, Key::Market]),
        Some(name) => crate::role_runner::ratification_request::key_named(name)
            .map(|key| vec![key])
            .ok_or_else(|| {
                format!("--key must be `ee` or `market`, not {name:?}; omit it for both keys")
            }),
    }
}

/// `ratification-lane request <PR>` (#17493).
fn request(root: &Path, nwo: &str, pr: u64, key: Option<&str>, dry_run: bool) -> Result<()> {
    let keys = requested_keys(key).map_err(|why| anyhow!("{why}"))?;
    let policy = crate::comment_trust::TrustPolicy::for_root(root);
    let source = GhPrSource::new(root, nwo, &policy);
    let record = source
        .pr_record(pr)
        .map_err(|why| anyhow!("{nwo}#{pr}: head could not be read: {why}"))?;
    let body = crate::role_runner::ratification_request::request_body(&record.head_sha, &keys);
    if dry_run {
        println!("{body}\n");
        println!(
            "Post it from a human account with authority over {nwo}:\n  \
             gh pr comment {pr} --repo {nwo} --body-file <file>"
        );
        return Ok(());
    }
    // The lane honours an operator's request only. Read who would post
    // before posting, so a fleet App's `gh` leaves no comment the lane
    // would ignore.
    let gh = PathBuf::from(crate::gh_invocation::gh_bin());
    let (login, kind) = posting_account(&gh, root)
        .map_err(|why| anyhow!("{nwo}#{pr}: the posting account could not be read: {why}"))?;
    if kind != "User" || crate::comment_trust::is_app_login(&login) {
        bail!(
            "not posted: this `gh` is authenticated as `{login}` ({kind}), and the lane honours \
             an operator's request only — never a bot's, however trusted. Run it under your \
             own account, or post the request yourself:\n  gh pr comment {pr} --repo {nwo} \
             --body \"{first}\"",
            first = body.lines().next().unwrap_or_default(),
        );
    }
    let posted = crate::forge_comment::post_comment(&gh, Some(root), nwo, pr, true, &body)
        .map_err(|why| anyhow!("{nwo}#{pr}: the request could not be posted: {why}"))?;
    let url = serde_json::from_str::<serde_json::Value>(&posted)
        .ok()
        .and_then(|v| {
            v.get("html_url")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default();
    println!(
        "Request posted as @{login} for the {} key{} at {}{}. The lane dispatches it on its \
         next tick, and `ratification-lane status {pr}` shows it pending, then consumed.",
        crate::role_runner::ratification_request::keys_wire(&keys),
        if keys.len() == 1 { "" } else { "s" },
        record.head_sha,
        if url.is_empty() {
            String::new()
        } else {
            format!(" ({url})")
        }
    );
    Ok(())
}

/// The account this process's `gh` is authenticated as: `(login, type)`.
///
/// `/user` answers for whoever asks, so the read is pinned to the writer
/// (the credential the post itself carries); a reader App would answer for
/// itself. It runs under `root`, as the post does, so the account read is
/// the account that posts.
fn posting_account(gh: &Path, root: &Path) -> Result<(String, String), String> {
    use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation};
    let inv = GhInvocation::new(
        Operation::new("api.user"),
        AccessIntent::Read,
        GhTarget::None,
        Duration::from_secs(30),
    )
    // Asker-dependent (W4-C): `/user` is whoever asks (#17493).
    .writer_identity()
    .program(gh)
    .current_dir(root)
    .args(["api", "user", "--jq", "[.login, .type] | @tsv"]);
    let crate::cmd_out::CmdOutcome::Ran(output) = inv.run() else {
        return Err("`gh api user` did not run".to_string());
    };
    if !output.status.success() {
        return Err(format!(
            "`gh api user` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let answer = String::from_utf8_lossy(&output.stdout);
    let mut fields = answer.trim().split('\t');
    let (Some(login), Some(kind)) = (fields.next(), fields.next()) else {
        return Err(format!("`gh api user` answered no login and type: {answer:?}"));
    };
    Ok((login.trim().to_string(), kind.trim().to_string()))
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
    let requests = crate::role_runner::ratification_request::read(
        comments.iter().map(|c| (c.operator, c.body.as_str())),
        &record.head_sha,
    );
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
    out.push_str(&verdict_row(&gate, &status));
    out.push('\n');
    out.push_str(&request_block(&requests, &comments));
    out.push('\n');
    out.push_str(&attempts_block(ledger.as_ref().map_err(String::as_str), &view));
    out.push('\n');
    Ok(out)
}

/// The operator's key requests on the thread (#17493): each one with the
/// key list it names, in the order the lane reads them — pending first (a
/// request standing at this head), then consumed (the record that spent
/// it), then the ones that dispatch nothing and why. The lane reads the
/// same rule ([`crate::role_runner::ratification_request::read`]), so a
/// request this report calls pending is one the lane honours.
fn request_block(
    reading: &crate::role_runner::ratification_request::Reading,
    comments: &[crate::role_runner::ratification_lane::MarkerComment],
) -> String {
    use crate::role_runner::ratification_request::{keys_wire, Reading};
    if *reading == Reading::default() {
        return "Operator key requests: none.\n".to_string();
    }
    let link = |at: usize| {
        comments
            .get(at)
            .map(|c| c.url.as_str())
            .unwrap_or("(comment unread)")
    };
    let login = |at: usize| {
        comments
            .get(at)
            .map(|c| format!(" @{}", c.author))
            .unwrap_or_default()
    };
    let mut out = String::from("Operator key requests (#17493):\n");
    for s in &reading.standing {
        out.push_str(&format!(
            "  pending{} {} — {}: the lane dispatches {} at this head and lifts the attempt \
             cap for one dispatch per key\n",
            login(s.at),
            link(s.at),
            keys_wire(&s.keys),
            if s.keys.len() == 1 { "it" } else { "them" }
        ));
    }
    for c in &reading.consumed {
        out.push_str(&format!(
            "  consumed {} — {}{}\n",
            link(c.at),
            keys_wire(&c.keys),
            c.by.as_deref()
                .map(|by| format!(" (requested by @{by})"))
                .unwrap_or_default()
        ));
    }
    for (s, head) in &reading.stale {
        out.push_str(&format!(
            "  ignored{} {} — it names head {head}, not the current head: dispatches nothing\n",
            login(s.at),
            link(s.at)
        ));
    }
    for s in &reading.untrusted {
        out.push_str(&format!(
            "  ignored{} {} — its author is not an operator: dispatches nothing\n",
            login(s.at),
            link(s.at)
        ));
    }
    out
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
    use crate::role_runner::ratification_lane::{Key, MarkerComment, MarkerFormat, MarkerLink};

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

    /// A trusted comment as the report reads it: `operator` is what the
    /// trust policy judged its author.
    fn note(id: u64, author: &str, operator: bool, body: &str) -> MarkerComment {
        MarkerComment {
            id,
            created_at: at("2026-12-18T10:00:00Z"),
            url: format!("https://example/pull/7#issuecomment-{id}"),
            author: author.into(),
            body: body.into(),
            operator,
        }
    }

    fn requests(comments: &[MarkerComment]) -> crate::role_runner::ratification_request::Reading {
        crate::role_runner::ratification_request::read(
            comments.iter().map(|c| (c.operator, c.body.as_str())),
            HEAD,
        )
    }

    #[test]
    fn request_block_shows_a_request_pending_and_then_consumed() {
        use crate::role_runner::ratification_request::{consumed_body, request_body, Reading};
        assert_eq!(request_block(&Reading::default(), &[]), "Operator key requests: none.\n");

        // Pending: the operator's request stands at the current head.
        let pending = vec![note(
            1,
            "alice",
            true,
            &request_body(HEAD, &[Key::Ee, Key::Market]),
        )];
        assert_eq!(
            request_block(&requests(&pending), &pending),
            "Operator key requests (#17493):\n  \
             pending @alice https://example/pull/7#issuecomment-1 — ee,market: the lane \
             dispatches them at this head and lifts the attempt cap for one dispatch per key\n"
        );

        // Consumed: the lane's record follows it, and the request is spent.
        let consumed = vec![
            pending[0].clone(),
            note(2, "loom[bot]", false, &consumed_body(HEAD, &[Key::Ee, Key::Market], "alice")),
        ];
        let block = request_block(&requests(&consumed), &consumed);
        assert_eq!(
            block,
            "Operator key requests (#17493):\n  \
             consumed https://example/pull/7#issuecomment-2 — ee,market (requested by @alice)\n"
        );
        assert!(!block.contains("pending"), "{block}");
    }

    #[test]
    fn request_block_names_why_a_request_dispatches_nothing() {
        let stale = "f".repeat(40);
        let comments = vec![
            note(
                1,
                "alice",
                true,
                &format!("<!-- loom:ratification-key-request head={stale} -->"),
            ),
            note(
                2,
                "loom-fleet-dispatch[bot]",
                false,
                &format!("<!-- loom:ratification-key-request head={HEAD} key=ee -->"),
            ),
            note(3, "bob", false, "an ordinary trusted comment"),
        ];
        let block = request_block(&requests(&comments), &comments);
        assert!(
            block.contains(&format!(
                "  ignored @alice https://example/pull/7#issuecomment-1 — it names head {stale}, \
                 not the current head: dispatches nothing\n"
            )),
            "{block}"
        );
        assert!(
            block.contains(
                "  ignored @loom-fleet-dispatch[bot] https://example/pull/7#issuecomment-2 — its \
                 author is not an operator: dispatches nothing\n"
            ),
            "{block}"
        );
        assert!(!block.contains("issuecomment-3"), "{block}");
    }

    #[test]
    fn request_takes_one_well_formed_key_or_both() {
        use crate::role_runner::ratification_request::request_body;
        assert_eq!(requested_keys(None), Ok(vec![Key::Ee, Key::Market]));
        assert_eq!(requested_keys(Some("ee")), Ok(vec![Key::Ee]));
        assert_eq!(requested_keys(Some("market")), Ok(vec![Key::Market]));
        for other in ["EE", "both", "", "ee,market"] {
            assert!(requested_keys(Some(other)).is_err(), "{other:?}: not a key the lane reads");
        }
        // The composed comment is the request the lane parses, first line
        // and all.
        for (key, expected) in [
            (None, format!("<!-- loom:ratification-key-request head={HEAD} -->")),
            (
                Some("market"),
                format!("<!-- loom:ratification-key-request head={HEAD} key=market -->"),
            ),
        ] {
            let keys = requested_keys(key).unwrap();
            assert_eq!(request_body(HEAD, &keys).lines().next(), Some(expected.as_str()));
        }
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

        let request = crate::cli::whole_cli_parse::try_parse_cli(&[
            "loom-daemon",
            "ratification-lane",
            "request",
            "98",
            "--key",
            "ee",
            "--repo",
            "o/r",
            "--dry-run",
        ])
        .unwrap();
        assert!(matches!(
            request.command,
            Some(crate::cli::Commands::RatificationLane {
                action: Action::Request {
                    pr: 98,
                    key: Some(_),
                    dry_run: true,
                    ..
                }
            })
        ));
        let request = crate::cli::whole_cli_parse::try_parse_cli(&[
            "loom-daemon",
            "ratification-lane",
            "request",
            "98",
        ])
        .unwrap();
        assert!(matches!(
            request.command,
            Some(crate::cli::Commands::RatificationLane {
                action: Action::Request {
                    pr: 98,
                    key: None,
                    dry_run: false,
                    ..
                }
            })
        ));
    }
}
