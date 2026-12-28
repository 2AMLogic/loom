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
//! A key whose review at the head ended without a verdict (#17687) is said
//! so in its row — the lane's notice on the thread, linked, whichever host
//! posted it — and in the attempt block when this host's ledger is what
//! holds the key: `NO VERDICT — held until <time>`. A key with a review
//! kept on this host (#17855), waiting for a pass whose forge reads are
//! served, is said so under its attempt line; the review's text is never
//! printed.
//!
//! `loom-daemon ratification-lane request <PR> [--key ee|market]` (#17493)
//! posts an operator's request for the lane to run the keys at the PR's
//! current head, from the account this process's `gh` is authenticated as.
//! The lane honours a request only from an operator — a human account, never
//! an App — so the verb reads that account first and refuses to post as a
//! bot, rather than leave a comment the lane ignores.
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

use anyhow::{anyhow, bail, Result};
use clap::Subcommand;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::role_runner::ratification_attempts::{
    key_attempts, ledger_path, Ledger, ATTEMPT_WINDOW_HOURS, MAX_COUNTED_ATTEMPTS_PER_WINDOW,
};
use crate::role_runner::ratification_gate::{evaluate_gate, GateVerdict, WaitingOn};
use crate::role_runner::ratification_lane::{
    decide_with_thread, resolve_status_in_forms, reviews_for, Config, Decision, Form, GhPrSource,
    HeadThread, Key, KeyStatus, LaneStatus, MarkerComment, MarkerForm, MarkerLink, Outcome,
    PrRecord, PrSource, ReviewApps, WithheldClass,
};
use crate::role_runner::ratification_settled::PrAt;

#[derive(Subcommand)]
pub(crate) enum Action {
    /// Print the effective ee- and market-key review markers for a PR's
    /// current head, flagging superseded duplicates (#14834), and the gate
    /// they add up to (#15870). Read-only.
    ///
    /// Prints the reviewed head SHA and the PR's author, then one row per key
    /// linking the effective review (with its verdict and reviewer) and its
    /// superseded duplicates, with an indented `no verdict` line under a key
    /// whose review at this head ended without a verdict (#17687); a key a
    /// complete read finds no marker for is printed as MISSING. Then the
    /// gate's answer — PASS when both keys
    /// approve this head (no operator sign-off is needed; the operator may
    /// veto after the merge), else HOLD with what it waits on. While a key
    /// is missing, what the lane's own selection would do with this head
    /// (#17492): dispatch the missing keys, or the reason it passes the
    /// head over. Then this host's attempt bound for that head (#15315):
    /// each key's counted attempts in the window, and CAPPED until the time
    /// the lane may dispatch it again; a key with a review kept on this host
    /// (#17855) says so under its line. Exits non-zero when the PR head or
    /// the comment history cannot be read; an unreadable attempt ledger or
    /// kept-reviews file is reported, not an error.
    Status {
        /// The PR number.
        #[arg(value_name = "PR")]
        pr: u64,

        /// The `owner/name` repository. Defaults to the current directory's
        /// git remote.
        #[arg(long, value_name = "NWO")]
        repo: Option<String>,

        /// Workspace for the repository's config, trust and attempts.
        /// Defaults to its primary checkout or a matching registered workspace.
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
    /// dispatch per key. The lane reserves each key before launching and
    /// records consumption once it knows the session ran. A request from anyone but an operator (a human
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
    match action {
        Action::Status { pr, repo, root } => {
            let cwd = root.map_or_else(std::env::current_dir, Ok)?;
            let report = status_from_cwd(&cwd, repo.as_deref(), pr)?;
            print!("{report}");
            Ok(())
        }
        Action::Request {
            pr,
            key,
            repo,
            root,
            dry_run,
        } => request(&workspace_root(root)?, repo.as_deref(), pr, key.as_deref(), dry_run),
    }
}

fn workspace_root(root: Option<PathBuf>) -> Result<PathBuf> {
    // Without --root: the enclosing Git workspace, so a subdirectory reads the
    // same configuration the daemon does (#17500).
    root.map_or_else(
        || {
            let cwd = std::env::current_dir()?;
            Ok(crate::session_scratch::repo_root_for(&cwd).unwrap_or(cwd))
        },
        Ok,
    )
}

/// Resolve the target from the invoking checkout and read the daemon's
/// shared workspace state from the primary checkout.
pub(crate) fn status_from_cwd(cwd: &Path, repo: Option<&str>, pr: u64) -> Result<String> {
    let nwo = resolve_repo(repo, cwd)?;
    let root = crate::forge_cmd::canonical_repo_root(Some(cwd));
    status_report(&root, &nwo, pr)
}

fn resolve_repo(repo: Option<&str>, root: &Path) -> Result<String> {
    let nwo = match repo {
        Some(n) => n.to_string(),
        None => crate::credential_preflight::nwo_from_git_remote(root).ok_or_else(|| {
            anyhow!(
                "could not resolve the repository from {}; pass --repo owner/name",
                root.display()
            )
        })?,
    };
    Ok(nwo)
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
fn request(
    root: &Path,
    repo: Option<&str>,
    pr: u64,
    key: Option<&str>,
    dry_run: bool,
) -> Result<()> {
    let keys = requested_keys(key).map_err(|why| anyhow!("{why}"))?;
    if crate::forge_cmd::detect_forge(Some(root)) != crate::forge_cmd::ForgeType::GitHub {
        bail!("ratification-lane request requires a GitHub workspace");
    }
    if dry_run {
        let nwo = resolve_repo(repo, root)?;
        let policy = crate::comment_trust::TrustPolicy::for_root(root);
        let head = GhPrSource::new(root, &nwo, &policy)
            .pr_head(pr)
            .map_err(anyhow::Error::msg)?;
        println!("{}", crate::role_runner::ratification_request::request_body(&head, &keys));
        return Ok(());
    }
    let (verdict, connection) = crate::write_scope::may_write_from_with_connection(root, repo);
    let crate::write_scope::Verdict::Allow(nwo) = verdict else {
        bail!("request refused by repository write scope: {verdict:?}");
    };
    if connection.is_some() {
        bail!("ratification-lane request requires a GitHub workspace");
    }
    let gh = PathBuf::from(crate::gh_invocation::gh_bin());
    let (login, head) = request_context(&gh, root, &nwo, pr)?;
    let body = crate::role_runner::ratification_request::request_body(&head, &keys);
    let posted = crate::forge_comment::post_comment_authorized(
        &gh,
        Some(root),
        &nwo,
        pr,
        true,
        &body,
        connection,
    )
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
        "Request posted as @{login} for the {} key{} at {}{}. See `ratification-lane status {pr}` for each key.",
        crate::role_runner::ratification_request::keys_wire(&keys),
        if keys.len() == 1 { "" } else { "s" },
        head,
        if url.is_empty() {
            String::new()
        } else {
            format!(" ({url})")
        }
    );
    Ok(())
}

/// Resolve the viewer's permission and the PR under the exact repository
/// credential that will POST. The operator and head come from one response.
fn request_context(gh: &Path, root: &Path, nwo: &str, pr: u64) -> Result<(String, String)> {
    use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation};
    let target = GhTarget::repo(nwo).map_err(anyhow::Error::msg)?;
    let (owner, repo) = nwo
        .split_once('/')
        .ok_or_else(|| anyhow!("missing repository owner"))?;
    let query = "query($owner:String!,$repo:String!,$pr:Int!){viewer{login __typename} repository(owner:$owner,name:$repo){viewerPermission pullRequest(number:$pr){state headRefOid}}}";
    let inv = GhInvocation::new(
        Operation::new("ratification.request_context"),
        AccessIntent::Read,
        target,
        Duration::from_secs(30),
    )
    .forge_op(crate::forge_call_stats::ops::PR_VIEW_STATE)
    .writer_identity()
    .program(gh)
    .current_dir(root)
    .args([
        "api",
        "graphql",
        "-f",
        &format!("query={query}"),
        "-f",
        &format!("owner={owner}"),
        "-f",
        &format!("repo={repo}"),
        "-F",
        &format!("pr={pr}"),
    ]);
    let output = crate::claim_reconciliation::gh_call::output(inv)?;
    if !output.status.success() {
        bail!("{nwo}#{pr}: could not verify the posting account and PR head");
    }
    checked_context(&serde_json::from_slice(&output.stdout)?)
}

fn checked_context(response: &serde_json::Value) -> Result<(String, String)> {
    let data = &response["data"];
    let viewer = &data["viewer"];
    let login = viewer["login"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow!("GitHub returned no viewer"))?;
    let repository = &data["repository"];
    if response.get("errors").is_some()
        || viewer["__typename"] != "User"
        || crate::comment_trust::is_app_login(login)
        || !matches!(repository["viewerPermission"].as_str(), Some("WRITE" | "MAINTAIN" | "ADMIN"))
    {
        bail!("the posting account must be a human writer on the requested repository");
    }
    let pr = &repository["pullRequest"];
    let head = pr["headRefOid"]
        .as_str()
        .filter(|sha| crate::role_runner::ratification_request::is_lower_head(sha))
        .ok_or_else(|| anyhow!("GitHub returned no valid PR head"))?;
    if pr["state"] != "OPEN" {
        bail!("the PR must be open");
    }
    Ok((login.to_owned(), head.to_owned()))
}

/// The whole report for `nwo#pr`: every forge read it needs, then the text.
/// Each line ends with a newline.
pub(crate) fn status_report(root: &Path, nwo: &str, pr: u64) -> Result<String> {
    use crate::comment_trust::TrustPolicy;
    use crate::forge_identity::{FleetLogins, Roster};

    let matching_origin = |path: &Path| {
        crate::credential_preflight::nwo_from_git_remote(path)
            .filter(|origin| origin.eq_ignore_ascii_case(nwo))
            .map(|origin| (path.to_path_buf(), origin))
    };
    let workspace = matching_origin(root).or_else(|| {
        crate::workspace_registry::WorkspaceRegistry::load_default_or_warn(
            "ratification-lane status",
            module_path!(),
        )
        .roots()
        .iter()
        .find_map(|path| matching_origin(path))
    });
    // Use the same origin spelling as the tick. The invoking directory can
    // still route reads for an unregistered repo, using the default trust rules.
    let (root, nwo) = workspace
        .as_ref()
        .map_or((root, nwo), |(root, origin)| (root.as_path(), origin.as_str()));
    let policy = if workspace.is_some() {
        TrustPolicy::for_root(root)
    } else {
        TrustPolicy::new(FleetLogins::of(&Roster::default()), None, Vec::new())
    };
    let source = GhPrSource::new(root, nwo, &policy);
    let record = source
        .pr_record(pr)
        .map_err(|why| anyhow!("{nwo}#{pr}: head could not be read: {why}"))?;
    let comments = source
        .marker_comments(pr)
        .map_err(|why| anyhow!("{nwo}#{pr}: {why}"))?;
    let path = ledger_path(root);
    let local = workspace
        .is_some()
        .then(|| {
            let effective = crate::config_resolver::resolve_effective_config(root);
            Ok::<_, anyhow::Error>(LocalLane {
                config: Config::from_effective(&effective),
                apps: crate::role_runner::ratification_policy::load(root)?,
                ledger: crate::role_runner::ratification_attempts::load(&path),
            })
        })
        .transpose()?;
    let view = AttemptsView {
        path: &path,
        nwo,
        pr,
        head: &record.head_sha,
        now: chrono::Utc::now(),
        kept: crate::role_runner::ratification_kept::load(
            &crate::role_runner::ratification_kept::kept_path(&path),
        ),
    };
    report_text(&record, &comments, local.as_ref(), &source, &view)
}

struct LocalLane {
    config: Config,
    /// Which forms of a key's review count here (#17858), read whether or
    /// not the lane itself is enabled in this workspace: the report shows
    /// the gate a fleet's hold reads, wherever its lane ticks.
    apps: ReviewApps,
    ledger: Result<Ledger, String>,
}

/// The report's text from what its reads found; `view` names the PR.
///
/// Under a workspace that counts App reviews (#17858) the PR's formal
/// review history is read beside the comments — through the same
/// [`resolve_status_in_forms`] the gate and the lane use — and the report
/// says so; without the setting no review history is read. An unreadable
/// one is an error, never a gate computed blind.
fn report_text(
    record: &PrRecord,
    comments: &[MarkerComment],
    local: Option<&LocalLane>,
    source: &dyn PrSource,
    view: &AttemptsView<'_>,
) -> Result<String> {
    let comments_only = ReviewApps::default();
    let apps = local.map_or(&comments_only, |lane| &lane.apps);
    let reviews = reviews_for(apps, source, view.pr).map_err(|why| {
        anyhow!("{}#{}: formal reviews could not be read: {why}", view.nwo, view.pr)
    })?;
    let status =
        resolve_status_in_forms(apps, &record.head_sha, view.nwo, view.pr, comments, Ok(&reviews))
            .map_err(|why| anyhow!("{}#{}: {why}", view.nwo, view.pr))?;
    let gate = evaluate_gate(&status);
    let requests = crate::role_runner::ratification_request::read(
        comments
            .iter()
            .map(|c| (Some(c.id), c.operator, c.body.as_str())),
        &record.head_sha,
    );
    let request_rows = request_block(&requests, comments, &status);
    let mut out = format!("{}#{}\n", view.nwo, view.pr);
    out.push_str(&format!("Reviewed head: {}\n", status.head_sha));
    out.push_str(&format!("PR author: {}\n", author_label(&record.author)));
    if local.is_none() {
        out.push_str("Target workspace unavailable. Marker and gate rows use repository author associations and the default fleet Apps.\n");
    } else if apps.reads_reviews() {
        out.push_str(&format!(
            "Keys counted from: {}.\n",
            match apps.form {
                Form::Comments => unreachable!("guarded by reads_reviews"),
                Form::Either => "comment markers or App reviews (reviewApps.counts=either)",
                Form::Reviews =>
                    "App reviews only (reviewApps.counts=reviews); comment markers do not count",
            }
        ));
    }
    out.push_str(&key_row(&status.ee, apps.form));
    if let Some(line) = no_verdict_line(comments, &status, Key::Ee) {
        out.push_str(&line);
    }
    out.push('\n');
    out.push_str(&key_row(&status.market, apps.form));
    if let Some(line) = no_verdict_line(comments, &status, Key::Market) {
        out.push_str(&line);
    }
    out.push('\n');
    if local.is_some() {
        out.push_str(&verdict_row(&gate, &status));
    } else {
        out.push_str(
            "GATE: UNKNOWN — the repository's review policy cannot be read from here; run \
             status in its workspace.",
        );
    }
    out.push('\n');
    if !gate.passes() {
        if record.state.as_deref() != Some("open") {
            out.push_str("LANE: not eligible — the lane selects only open PRs. The forge did not report this PR as open.");
        } else if let Some(local) = local {
            let lane = &local.config;
            let decision = lane.enabled.then(|| {
                let at = PrAt {
                    repo: view.nwo,
                    pr: view.pr,
                    head_sha: &record.head_sha,
                    base_ref: record.base_ref.as_deref(),
                };
                decide_with_thread(lane, source, at, || {
                    let missing = [Key::Ee, Key::Market]
                        .into_iter()
                        .filter(|key| status.key(*key).effective.is_none())
                        .collect();
                    Ok(HeadThread {
                        missing,
                        requests,
                        builder_session: None,
                    })
                })
            });
            out.push_str(&lane_row(
                decision.as_ref(),
                &held_keys(local.ledger.as_ref().map_err(String::as_str), view),
            ));
        } else {
            out.push_str(&format!("LANE: unknown — workspace configuration for {} is unavailable. Use --root with its checkout.", view.nwo));
        }
        out.push('\n');
    }
    out.push_str(&request_rows);
    out.push('\n');
    if let Some(local) = local {
        out.push_str(&attempts_block(local.ledger.as_ref().map_err(String::as_str), view));
    } else {
        out.push_str("Attempts on this host: target workspace ledger unavailable.");
    }
    out.push('\n');
    Ok(out)
}

/// The indented line under `key`'s row when a review of that key at the
/// reviewed head ended without a verdict (#17687): the lane's notice on the
/// thread, linked — whichever host posted it, since the ledger that holds
/// the key is one host's. Fixed text: the notice carries no review prose,
/// and neither does this line. `None` when the thread has no such notice.
fn no_verdict_line(comments: &[MarkerComment], status: &LaneStatus, key: Key) -> Option<String> {
    let reviewed = status.head_sha.to_ascii_lowercase();
    let notice = comments.iter().find(|c| {
        crate::role_runner::ratification_lane::no_verdict_notice(&c.body)
            .is_some_and(|(at_key, at_head)| at_key == key && at_head == reviewed)
    })?;
    Some(format!(
        "\n  no verdict at this head — the {} review ended without a verdict, so no marker \
         was posted and the lane holds the key for 24 hours ({})",
        key.wire(),
        notice.url
    ))
}

/// A key this host's ledger holds at the head, and whether a review that
/// ended without a verdict is what holds it (#17687) rather than the cap of
/// three counted attempts.
struct Held {
    key: Key,
    no_verdict: bool,
}

/// The keys this host's ledger holds at the attempt bound for the head, with
/// what holds each.
fn held_keys(ledger: Result<&Ledger, &str>, v: &AttemptsView<'_>) -> Vec<Held> {
    let Ok(ledger) = ledger else {
        return Vec::new();
    };
    [Key::Ee, Key::Market]
        .into_iter()
        .filter_map(|key| {
            let k = key_attempts(ledger, v.nwo, v.pr, v.head, key, v.now);
            k.capped_until.is_some().then(|| Held {
                key,
                no_verdict: k
                    .counted
                    .iter()
                    .any(|a| a.class == WithheldClass::NoVerdict.wire()),
            })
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
fn lane_row(decision: Option<&Decision>, held: &[Held]) -> String {
    let Some(d) = decision else {
        return "LANE: off — the ratification lane is not enabled for this workspace \
                (ratificationLane.enabled, with both instruction pins), so no lane dispatches \
                a key for this PR from here."
            .to_string();
    };
    match &d.outcome {
        Outcome::Eligible { missing, lifted } => {
            let reason = if d.files.is_empty() {
                "an operator requested a review at this head".to_string()
            } else {
                format!("{}: ratification-by-merge is declared at this head", d.files.join(", "))
            };
            let mut row = format!(
                "LANE: ELIGIBLE — {reason}; the lane's selection would dispatch: {}.",
                key_list(missing)
            );
            if !lifted.is_empty() {
                row.push_str(&format!(" The operator request lifts the attempt cap for {}.", key_list(lifted)));
            }
            let free = |h: &&Held| missing.contains(&h.key) && !lifted.contains(&h.key);
            let capped: Vec<_> = held.iter().filter(|h| free(h) && !h.no_verdict).map(|h| h.key).collect();
            if !capped.is_empty() {
                row.push_str(&format!(
                    " On this host {} at the attempt cap (below).",
                    key_list(&capped)
                ));
            }
            let no_verdict: Vec<_> = held.iter().filter(|h| free(h) && h.no_verdict).map(|h| h.key).collect();
            if !no_verdict.is_empty() {
                row.push_str(&format!(
                    " On this host {} held: its review at this head ended without a verdict (below).",
                    key_list(&no_verdict)
                ));
            }
            row.push_str(
                " That is the head's eligibility: a backoff, the settled verdicts and the \
                 builder-session independence check are the lane daemon's own memory \
                 and cannot be read from here.",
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
        Outcome::Reserved => "LANE: reserved — outstanding operator request reservations cover the remaining eligible keys.".to_owned(),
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

/// The operator's key requests on the thread (#17493): each one with the
/// key list it names, in the order the lane reads them — pending first (a
/// request standing at this head), then consumed (the record that spent
/// it), then the ones that dispatch nothing and why. The lane reads the
/// same rule ([`crate::role_runner::ratification_request::read`]), so a
/// request this report calls pending is one the lane honours.
fn request_block(
    reading: &crate::role_runner::ratification_request::Reading,
    comments: &[crate::role_runner::ratification_lane::MarkerComment],
    status: &LaneStatus,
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
        let mut pending = vec![];
        for &key in &s.keys {
            let state = if status.key(key).effective.is_some() {
                "already satisfied"
            } else if reading
                .reserved
                .iter()
                .any(|r| Some(r.request_id) == s.request_id && r.key == key)
            {
                "reserved (dispatch unconfirmed)"
            } else {
                pending.push(key);
                continue;
            };
            out.push_str(&format!("  {state}{} {} — {}\n", login(s.at), link(s.at), key.wire()));
        }
        if !pending.is_empty() {
            out.push_str(&format!(
                "  pending{} {} — {}: the request lifts the attempt cap for one eligible dispatch per key\n",
                login(s.at), link(s.at), keys_wire(&pending)
            ));
        }
    }
    for c in &reading.consumed {
        out.push_str(&format!(
            "  consumed {} — {}{}\n",
            link(c.at),
            keys_wire(&c.keys),
            c.request_id
                .and_then(|id| comments
                    .iter()
                    .find(|r| r.id == id)
                    .map(|r| r.author.as_str()))
                .or(c.by.as_deref())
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
            // #17857: a market `not-applicable` passed on the ee key's
            // approval alone; the row says so rather than that both approved.
            let not_applicable = status
                .market
                .effective
                .as_ref()
                .and_then(|m| m.verdict.as_deref())
                == Some(Key::NOT_APPLICABLE);
            let lead = if not_applicable {
                "GATE: PASS — the ee key approves this head and the market key found nothing to \
                 score (not-applicable)."
            } else {
                "GATE: PASS — both keys approve this head."
            };
            format!(
                "{lead} No operator sign-off is needed (#16708): the operator may veto within 24 \
                 hours of the merge (ratification-lane.md, \"The post-merge veto\")."
            )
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
        } if *key == Key::Market && v == Key::NOT_APPLICABLE => {
            format!(
                "{} key (verdict {v}, which clears only beside an ee approve at this head)",
                key.wire()
            )
        }
        WaitingOn::Key {
            key,
            verdict: Some(v),
        } => format!("{} key (verdict {v})", key.wire()),
        WaitingOn::Key { key, verdict: None } if status.key(*key).effective.is_some() => {
            format!("{} key (its marker is legacy and carries no verdict)", key.wire())
        }
        WaitingOn::Key { key, verdict: None } => format!("{} key", key.wire()),
        WaitingOn::UnknownEeClassification => {
            "ee key (the full review is truncated or its parts cannot be verified; \
             a fresh ee review is needed for market not-applicable)"
                .into()
        }
        WaitingOn::MissingRowList => {
            "market key (the not-applicable review's row list is missing or its parts cannot \
             be verified; a fresh market review is needed)"
                .into()
        }
        WaitingOn::RelaxAfterFail => {
            "market key (verdict not-applicable never clears an ee review that says \
             relax-after-fail: only a scored verdict can)"
                .to_string()
        }
    }
}

/// What the attempt block reports on.
struct AttemptsView<'a> {
    path: &'a Path,
    nwo: &'a str,
    pr: u64,
    head: &'a str,
    now: chrono::DateTime<chrono::Utc>,
    /// This host's kept reviews (#17855), as the file holds them.
    kept: Result<crate::role_runner::ratification_kept::Kept, String>,
}

/// This host's attempt bound for the head (#15315), from the same
/// [`key_attempts`] the lane gates on: per key, its counted attempts in the
/// window (one line each) and, when capped, the release time. A key a
/// `no_verdict` review holds (#17687) says so, with what releases it, and a
/// key with a review kept on this host (#17855) says so too: the lane posts
/// it with no new session once its reads are served. An unreadable ledger is
/// named, with what the lane does about it.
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
    let no_verdict = WithheldClass::NoVerdict.wire();
    for key in [Key::Ee, Key::Market] {
        let k = key_attempts(ledger, v.nwo, v.pr, v.head, key, v.now);
        let n = k.counted.len();
        let counted = format!(
            "{n}/{MAX_COUNTED_ATTEMPTS_PER_WINDOW} counted withheld at this head in the last {ATTEMPT_WINDOW_HOURS}h"
        );
        let held_by_no_verdict = k.counted.iter().any(|a| a.class == no_verdict);
        out.push_str(&match k.capped_until {
            Some(until) if held_by_no_verdict => format!(
                "\n  {}: NO VERDICT — held until {} (a new head or `ratification-lane request {} \
                 --key {}` runs the key again) — {counted}",
                key.wire(),
                until.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                v.pr,
                key.wire()
            ),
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
        if let Some(kept) = v
            .kept
            .as_ref()
            .ok()
            .and_then(|kept| kept.get(v.nwo, v.pr, v.head, key))
        {
            out.push_str(&format!(
                "\n    a review is kept on this host since {}: the lane posts it once its \
                 reads are served, with no new session",
                kept.at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
            ));
        }
    }
    if let Err(why) = &v.kept {
        out.push_str(&format!(
            "\n  kept reviews unreadable ({why}); the lane treats them as empty"
        ));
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
/// A key's row. The form is named when the key was read from an App review
/// (#17858): a comment marker is the long-standing shape and reads as
/// before. In App-only mode a missing key says why a comment marker on the
/// thread does not count.
fn key_row(k: &KeyStatus, form: Form) -> String {
    let shape = |m: &MarkerLink| match m.form {
        MarkerForm::Comment => m.format.label().to_string(),
        MarkerForm::Review => format!("{}, {}", m.format.label(), m.form.label()),
    };
    let mut out = match &k.effective {
        Some(m) => format!(
            "{}: effective {} {} ({}){}",
            k.key.wire(),
            stamp(m),
            m.url,
            shape(m),
            marker_fields(m)
        ),
        None if form == Form::Reviews => format!(
            "{}: MISSING — no qualifying {} App review names this head; comment markers do not \
             count (reviewApps.counts=reviews)",
            k.key.wire(),
            k.key.wire()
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
            shape(s),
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
        Key, MarkerForm, MarkerFormat, MarkerLink, OpenPr,
    };

    fn link(id: u64, at: &str) -> MarkerLink {
        MarkerLink {
            comment_id: id,
            created_at: chrono::NaiveDateTime::parse_from_str(at, "%Y-%m-%dT%H:%M:%S")
                .unwrap()
                .and_utc(),
            url: format!("https://example/pull/7#issuecomment-{id}"),
            format: MarkerFormat::Legacy,
            form: MarkerForm::Comment,
            verdict: None,
            reviewer: None,
            ee_classification: crate::role_runner::ratification_lane::EeClassification::Unflagged,
            row_list: false,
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
        let row = key_row(&k, Form::Comments);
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
        let row = key_row(&k, Form::Comments);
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

    /// #17857: a market `not-applicable` the gate did not take says what it
    /// needs — the ee approve it stands on, or why it never clears a
    /// relax-after-fail review.
    #[test]
    fn verdict_row_says_what_a_not_applicable_verdict_needs() {
        let na = ratify_key(2, "2026-11-28T10:01:00", "not-applicable", "ratification-market");
        let row = verdict_row(
            &GateVerdict::Hold(vec![
                WaitingOn::Key {
                    key: Key::Ee,
                    verdict: Some("request-changes".into()),
                },
                WaitingOn::Key {
                    key: Key::Market,
                    verdict: Some("not-applicable".into()),
                },
            ]),
            &status(None, Some(na)),
        );
        assert_eq!(
            row,
            "GATE: HOLD — waiting on: ee key (verdict request-changes), market key (verdict \
             not-applicable, which clears only beside an ee approve at this head)."
        );
        let row =
            verdict_row(&GateVerdict::Hold(vec![WaitingOn::RelaxAfterFail]), &status(None, None));
        assert_eq!(
            row,
            "GATE: HOLD — waiting on: market key (verdict not-applicable never clears an ee \
             review that says relax-after-fail: only a scored verdict can)."
        );
        // Taken, it is a pass that says what the market key ruled, not that both approved.
        let ee = ratify_key(1, "2026-11-28T10:00:00", "approve", "ratification-ee");
        let na = ratify_key(2, "2026-11-28T10:01:00", "not-applicable", "ratification-market");
        let row = verdict_row(&GateVerdict::Pass, &status(Some(ee), Some(na)));
        assert!(
            row.starts_with(
                "GATE: PASS — the ee key approves this head and the market key found nothing to \
                 score (not-applicable). No operator sign-off is needed"
            ),
            "{row}"
        );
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
            kept: Ok(Default::default()),
        }
    }

    #[test]
    fn attempts_block_names_a_review_kept_on_this_host() {
        use crate::role_runner::ratification_kept::KeptReview;
        let mut kept = crate::role_runner::ratification_kept::Kept::default();
        kept.insert(KeptReview {
            repo: "o/r".into(),
            pr: 7,
            head_sha: HEAD.into(),
            key: "ee".into(),
            token: "approve".into(),
            session: None,
            text: "## EE-key review: fixture private review text".into(),
            at: at("2026-12-25T18:22:04Z"),
        });
        let v = AttemptsView {
            kept: Ok(kept),
            ..view("2026-12-25T18:30:00Z")
        };
        let block = attempts_block(Ok(&Ledger::default()), &v);
        assert!(
            block.contains(
                "\n    a review is kept on this host since 2026-12-25T18:22:04Z: the lane posts it \
                 once its reads are served, with no new session"
            ),
            "{block}"
        );
        // Only the key's own line carries it, and never a word of the review.
        assert_eq!(block.matches("kept on this host").count(), 1, "{block}");
        assert!(!block.contains("fixture private review text"), "{block}");

        // An unreadable file is named once, not once per key.
        let v = AttemptsView {
            kept: Err("did not parse: EOF".into()),
            ..view("2026-12-25T18:30:00Z")
        };
        let block = attempts_block(Ok(&Ledger::default()), &v);
        assert_eq!(block.matches("kept reviews unreadable").count(), 1, "{block}");
        assert!(block.contains("kept reviews unreadable (did not parse: EOF)"), "{block}");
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
            comments
                .iter()
                .map(|c| (Some(c.id), c.operator, c.body.as_str())),
            HEAD,
        )
    }

    #[test]
    fn request_block_shows_a_request_pending_and_then_consumed() {
        use crate::role_runner::ratification_request::{consumed_body, request_body, Reading};
        assert_eq!(
            request_block(&Reading::default(), &[], &status(None, None)),
            "Operator key requests: none.\n"
        );

        // Pending: the operator's request stands at the current head.
        let pending = vec![note(
            1,
            "alice",
            true,
            &request_body(HEAD, &[Key::Ee, Key::Market]),
        )];
        assert_eq!(
            request_block(&requests(&pending), &pending, &status(None, None)),
            "Operator key requests (#17493):\n  \
             pending @alice https://example/pull/7#issuecomment-1 — ee,market: the request \
             lifts the attempt cap for one eligible dispatch per key\n"
        );

        // Consumed: the lane's record follows it, and the request is spent.
        let consumed = vec![
            pending[0].clone(),
            note(2, "loom[bot]", false, &consumed_body(HEAD, &[Key::Ee, Key::Market], "alice")),
        ];
        let block = request_block(&requests(&consumed), &consumed, &status(None, None));
        assert_eq!(
            block,
            "Operator key requests (#17493):\n  \
             consumed https://example/pull/7#issuecomment-2 — ee,market (requested by @alice)\n"
        );
        assert!(!block.contains("pending"), "{block}");
    }

    #[test]
    fn a_request_with_one_current_marker_reports_only_the_other_key_pending() {
        let comments = vec![
            note(
                15,
                "alice",
                true,
                &crate::role_runner::ratification_request::request_body(
                    HEAD,
                    &[Key::Ee, Key::Market],
                ),
            ),
            note(20, "loom[bot]", false, &format!("<!-- ratify:key=ee sha={HEAD} -->")),
        ];
        let status =
            resolve_status_in_forms(&ReviewApps::default(), HEAD, "o/r", 7, &comments, Ok(&[]))
                .unwrap();
        let report = request_block(&requests(&comments), &comments, &status);
        assert!(
            report.contains("already satisfied @alice https://example/pull/7#issuecomment-15 — ee")
        );
        assert!(report.contains("pending @alice https://example/pull/7#issuecomment-15 — market:"));
    }

    #[test]
    fn request_needs_a_human_writer_and_an_open_pr_with_a_valid_head() {
        use serde_json::json;
        let response = json!({"data": {"viewer":{"login":"alice","__typename":"User"},
            "repository":{"viewerPermission":"WRITE","pullRequest":{"state":"OPEN", "headRefOid":HEAD}}}});
        assert_eq!(checked_context(&response).unwrap(), ("alice".into(), HEAD.into()));
        for (path, value) in [
            ("/data/viewer/login", "fleet[bot]"),
            ("/data/viewer/__typename", "Bot"),
            ("/data/repository/viewerPermission", "READ"),
            ("/data/repository/pullRequest/state", "CLOSED"),
            ("/data/repository/pullRequest/headRefOid", "bad"),
        ] {
            let mut denied = response.clone();
            *denied.pointer_mut(path).unwrap() = json!(value);
            assert!(checked_context(&denied).is_err());
        }
        assert!(checked_context(&json!({})).is_err());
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
        let block = request_block(&requests(&comments), &comments, &status(None, None));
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

    /// A forge with one open PR, PR 7 at [`HEAD`], whose reads the test sets.
    struct Forge {
        files: Result<Vec<ChangedFile>, String>,
        comments: Vec<MarkerComment>,
        /// Why a candidate file's head content could not be read.
        failure: Option<String>,
        /// The formal review history (#17858); a test that never reads it
        /// leaves the default, which panics if asked.
        reviews: Option<Result<Vec<crate::role_runner::ratification_lane::Review>, String>>,
        review_reads: std::cell::Cell<u32>,
    }

    impl Default for Forge {
        fn default() -> Self {
            Self {
                files: Ok(Vec::new()),
                comments: vec![],
                failure: None,
                reviews: None,
                review_reads: std::cell::Cell::new(0),
            }
        }
    }

    impl PrSource for Forge {
        fn open_prs(&self) -> Vec<OpenPr> {
            panic!("status reads the named PR")
        }
        fn files(
            &self,
            _at: PrAt<'_>,
            _hold: &crate::champion_hold::ratification::Config,
        ) -> Result<Vec<ChangedFile>, String> {
            self.files.clone()
        }
        fn trusted_comments(&self, _pr: u64) -> Result<Vec<Comment>, String> {
            panic!("status must reuse its marker history")
        }
        fn read_failure(&self, _pr: u64, _path: &str) -> Option<String> {
            self.failure.clone()
        }
        fn reviews(
            &self,
            _pr: u64,
        ) -> Result<Vec<crate::role_runner::ratification_lane::Review>, String> {
            self.review_reads.set(self.review_reads.get() + 1);
            self.reviews
                .clone()
                .expect("the report read no review history")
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

    fn legacy(id: u64, key: &str) -> MarkerComment {
        note(id, "loom[bot]", false, &format!("<!-- ratify:key={key} sha={HEAD} -->"))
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
        report_text(
            &PrRecord {
                state: Some("open".into()),
                base_ref: Some("main".into()),
                head_sha: HEAD.to_owned(),
                author: Default::default(),
            },
            &forge.comments,
            Some(&LocalLane {
                config: cfg.clone(),
                apps: cfg.apps.clone(),
                ledger: Ok(ledger),
            }),
            forge,
            &view("2026-11-22T13:00:00Z"),
        )
        .unwrap()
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
    }

    #[test]
    fn status_excludes_reserved_keys_and_reports_the_requested_cap_lift() {
        let request = note(
            12,
            "alice",
            true,
            &format!("<!-- loom:ratification-key-request head={HEAD} key=ee -->"),
        );
        let mut forge = Forge {
            comments: vec![request],
            ..Forge::default()
        };
        let text = report_with(&lane(), &forge, true);
        assert!(text.contains("selection would dispatch: ee."), "{text}");
        assert!(text.contains("operator request lifts the attempt cap for ee."), "{text}");
        assert!(!text.contains("On this host ee at the attempt cap"), "{text}");

        forge.comments.push(note(13, "loom[bot]", false, &format!(
            "<!-- loom:ratification-key-request reserved head={HEAD} request=12 key=ee claim=00000000-0000-4000-8000-000000000001 -->"
        )));
        let text = report_with(&lane(), &forge, false);
        assert!(
            text.contains("LANE: reserved") && text.contains("reserved (dispatch unconfirmed)"),
            "{text}"
        );
        forge.files = Ok(vec![changed("spec/review.md", Some("Ratified on merge."))]);
        let text = report_with(&lane(), &forge, false);
        assert!(text.contains("selection would dispatch: market."), "{text}");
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
            comments: vec![legacy(1, "ee"), legacy(2, "market")],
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

        let passing = Forge {
            comments: [("ee", "approve"), ("market", "competitive")].into_iter().enumerate().map(|(i, (key, verdict))| {
                note(i as u64 + 1, "loom[bot]", false, &format!(
                    "<!-- RATIFY-KEY: {key} verdict={verdict} block=o/r#7 sha={HEAD} reviewer=ratification-{key} date=2026-11-28 -->"
                ))
            }).collect(),
            ..marked
        };
        let text = report_with(&lane(), &passing, false);
        assert!(text.contains("GATE: PASS"), "{text}");
        assert!(!text.contains("LANE:"), "{text}");
        assert!(text.contains("Attempts on this host"), "{text}");
    }

    fn no_verdict_attempt(
        key: Key,
        stamp: &str,
    ) -> crate::role_runner::ratification_attempts::AttemptRecord {
        crate::role_runner::ratification_attempts::AttemptRecord {
            class: "no_verdict".into(),
            ..attempt(key, stamp)
        }
    }

    /// #17687: one review that ended without a verdict holds its key, and
    /// the attempt block says so — not `CAPPED`, which is the cap of three.
    #[test]
    fn status_shows_a_no_verdict_hold() {
        let ledger = Ledger {
            attempts: vec![no_verdict_attempt(Key::Ee, "2026-11-22T10:00:00Z")],
            ..Ledger::default()
        };
        let block = attempts_block(Ok(&ledger), &view("2026-11-22T13:00:00Z"));
        assert!(
            block.contains(
                "\n  ee: NO VERDICT — held until 2026-11-23T10:00:00Z (a new head or \
                 `ratification-lane request 7 --key ee` runs the key again) — 1/3 counted \
                 withheld at this head in the last 24h"
            ),
            "{block}"
        );
        assert!(block.contains("\n    2026-11-22T10:00:00Z no_verdict"), "{block}");
        assert!(block.contains("\n  market: 0/3 counted"), "{block}");
        assert!(!block.contains("CAPPED"), "{block}");

        // Aged out: nothing is held and nothing is shown.
        let block = attempts_block(Ok(&ledger), &view("2026-11-23T10:00:00Z"));
        assert!(block.contains("\n  ee: 0/3 counted"), "{block}");
        assert!(!block.contains("NO VERDICT"), "{block}");
    }

    /// #17687: a key whose review at the head ended without a verdict is
    /// named in its row — from the lane's notice on the thread, whichever host
    /// posted it — and, when this host's ledger holds the key, on the lane
    /// row and in the attempt block.
    #[test]
    fn the_report_names_a_no_verdict_key_from_the_thread_and_the_ledger() {
        use crate::role_runner::ratification_lane::no_verdict_notice_body;
        let record = PrRecord {
            state: Some("open".into()),
            base_ref: Some("main".into()),
            head_sha: HEAD.to_owned(),
            author: Default::default(),
        };
        let line = |key: &str, id: u64| {
            format!(
                "{key}: MISSING — no trusted {key} marker names this head\n  \
                 no verdict at this head — the {key} review ended without a verdict, so no \
                 marker was posted and the lane holds the key for 24 hours \
                 (https://example/pull/7#issuecomment-{id})\n"
            )
        };
        let report = |comments: Vec<MarkerComment>, ledger: Ledger| {
            let forge = Forge {
                files: Ok(vec![changed(
                    "ratification/requests/x.md",
                    Some("Ratified on merge."),
                )]),
                comments,
                ..Forge::default()
            };
            report_text(
                &record,
                &forge.comments,
                Some(&LocalLane {
                    config: lane(),
                    apps: ReviewApps::default(),
                    ledger: Ok(ledger),
                }),
                &forge,
                &view("2026-11-22T13:00:00Z"),
            )
            .unwrap()
        };

        // Another host's notice for ee, and nothing on this host's ledger.
        let notice = note(5, "loom[bot]", false, &no_verdict_notice_body(Key::Ee, HEAD, 7));
        let text = report(vec![notice.clone()], Ledger::default());
        assert!(text.contains(&line("ee", 5)), "{text}");
        assert!(
            text.contains("market: MISSING — no trusted market marker names this head\nGATE: HOLD"),
            "{text}"
        );
        assert!(!text.contains("On this host"), "{text}");
        assert!(!text.contains("NO VERDICT"), "{text}");

        // This host's ledger holds ee too: the lane row and the block say so.
        let ledger = Ledger {
            attempts: vec![no_verdict_attempt(Key::Ee, "2026-11-22T12:00:00Z")],
            ..Ledger::default()
        };
        let text = report(vec![notice], ledger);
        assert!(text.contains(&line("ee", 5)), "{text}");
        assert!(
            text.contains(
                " On this host ee held: its review at this head ended without a verdict (below)."
            ),
            "{text}"
        );
        assert!(!text.contains("at the attempt cap"), "{text}");
        assert!(text.contains("ee: NO VERDICT — held until 2026-11-23T12:00:00Z"), "{text}");

        // A notice naming another head, or the other key, is not this row's.
        let stale =
            note(6, "loom[bot]", false, &no_verdict_notice_body(Key::Ee, &"f".repeat(40), 7));
        let other = note(7, "loom[bot]", false, &no_verdict_notice_body(Key::Market, HEAD, 7));
        let text = report(vec![stale, other], Ledger::default());
        assert!(!text.contains(&line("ee", 6)), "{text}");
        assert!(text.contains(&line("market", 7)), "{text}");
        assert_eq!(text.matches("no verdict at this head").count(), 1, "{text}");
    }

    // ---- #17858: App reviews in the report ---------------------------------

    fn lane_counting(counts: &str) -> Config {
        Config::from_effective(&serde_json::json!({"ratificationLane": {
            "enabled": true,
            "ee": {"repo": "o/ee", "path": "i.md", "commit": "abc"},
            "market": {"repo": "o/mk", "path": "i.md", "commit": "def"},
            "reviewApps": {
                "counts": counts,
                "ee": {"endpoint": "https://ratify-ee.example.internal/v1/review", "accountId": 11111},
                "market": {"endpoint": "https://ratify-market.example.internal/v1/review", "accountId": 22222}
            }
        }}))
    }

    fn review(
        id: u64,
        account: u64,
        key: &str,
        verdict: &str,
    ) -> crate::role_runner::ratification_lane::Review {
        crate::role_runner::ratification_lane::Review::from_record(&serde_json::json!({
            "id": id,
            "user": {"login": format!("ratify-{key}[bot]"), "id": account, "type": "Bot"},
            "body": format!(
                "<!-- RATIFY-KEY: {key} verdict={verdict} block=o/r#7 sha={HEAD} \
                 reviewer=ratification-{key} date=2026-12-18T10:00:00Z -->\nreview"
            ),
            "state": "APPROVED",
            "commit_id": HEAD,
            "submitted_at": "2026-12-18T10:00:00Z",
            "html_url": format!("https://example/pull/7#pullrequestreview-{id}")
        }))
        .unwrap()
    }

    fn marker_comment(id: u64, key: &str, verdict: &str) -> MarkerComment {
        note(
            id,
            "loom-fleet-dispatch[bot]",
            false,
            &format!(
                "<!-- RATIFY-KEY: {key} verdict={verdict} block=o/r#7 sha={HEAD} \
                 reviewer=ratification-{key} date=2026-12-18T10:00:00Z -->\nreview"
            ),
        )
    }

    /// The report says which form each key was read from, and which forms
    /// the workspace counts; under App-only mode a comment marker is named
    /// as not counting.
    #[test]
    fn the_report_names_the_form_each_key_was_read_from() {
        let forge = Forge {
            reviews: Some(Ok(vec![
                review(10, 11111, "ee", "approve"),
                review(11, 22222, "market", "competitive"),
            ])),
            ..Forge::default()
        };
        let text = report_text(
            &PrRecord {
                state: Some("open".into()),
                base_ref: Some("main".into()),
                head_sha: HEAD.to_owned(),
                author: Default::default(),
            },
            &[],
            Some(&LocalLane {
                config: lane_counting("reviews"),
                apps: lane_counting("reviews").apps,
                ledger: Ok(Ledger::default()),
            }),
            &forge,
            &view("2026-12-22T13:00:00Z"),
        )
        .unwrap();
        assert!(
            text.contains("Keys counted from: App reviews only (reviewApps.counts=reviews); comment markers do not count.\n"),
            "{text}"
        );
        assert!(
            text.contains(
                "ee: effective 2026-12-18T10:00:00Z https://example/pull/7#pullrequestreview-10 (RATIFY-KEY, App review) verdict=approve reviewer=ratification-ee\n"
            ),
            "{text}"
        );
        assert!(
            text.contains("#pullrequestreview-11 (RATIFY-KEY, App review) verdict=competitive"),
            "{text}"
        );
        assert!(text.contains("GATE: PASS"), "{text}");
        assert_eq!(forge.review_reads.get(), 1, "one review history for the whole report");

        // App-only mode with nothing but comment markers: the rows say why
        // the markers on the thread do not count.
        let forge = Forge {
            comments: vec![
                marker_comment(1, "ee", "approve"),
                marker_comment(2, "market", "competitive"),
            ],
            reviews: Some(Ok(Vec::new())),
            ..Forge::default()
        };
        let text = report_text(
            &PrRecord {
                state: Some("open".into()),
                base_ref: Some("main".into()),
                head_sha: HEAD.to_owned(),
                author: Default::default(),
            },
            &forge.comments,
            Some(&LocalLane {
                config: lane_counting("reviews"),
                apps: lane_counting("reviews").apps,
                ledger: Ok(Ledger::default()),
            }),
            &forge,
            &view("2026-12-22T13:00:00Z"),
        )
        .unwrap();
        assert!(
            text.contains(
                "ee: MISSING — no qualifying ee App review names this head; comment markers do not count (reviewApps.counts=reviews)\n"
            ),
            "{text}"
        );
        assert!(text.contains("GATE: HOLD"), "{text}");

        // `either`: the comment marker's row reads as before, the form of
        // the workspace is named, and an App review outranks the comment.
        let forge = Forge {
            comments: vec![marker_comment(1, "ee", "request-changes")],
            reviews: Some(Ok(vec![review(10, 11111, "ee", "approve")])),
            ..Forge::default()
        };
        let text = report_text(
            &PrRecord {
                state: Some("open".into()),
                base_ref: Some("main".into()),
                head_sha: HEAD.to_owned(),
                author: Default::default(),
            },
            &forge.comments,
            Some(&LocalLane {
                config: lane_counting("either"),
                apps: lane_counting("either").apps,
                ledger: Ok(Ledger::default()),
            }),
            &forge,
            &view("2026-12-22T13:00:00Z"),
        )
        .unwrap();
        assert!(
            text.contains(
                "Keys counted from: comment markers or App reviews (reviewApps.counts=either).\n"
            ),
            "{text}"
        );
        assert!(text.contains("(RATIFY-KEY, App review) verdict=approve"), "{text}");
        assert!(
            text.contains("\n  superseded 2026-12-18T10:00:00Z https://example/pull/7#issuecomment-1 (RATIFY-KEY) verdict=request-changes"),
            "{text}"
        );
        assert!(
            text.contains("ee key (verdict approve)")
                || !text.contains("ee key (verdict request-changes)"),
            "{text}"
        );
    }

    /// Without the setting the report reads no review history and prints
    /// no form line; under the setting an unreadable history is an error,
    /// never a gate computed blind.
    #[test]
    fn without_the_setting_the_report_reads_no_reviews_and_under_it_an_unread_one_is_an_error() {
        let forge = Forge::default();
        let text = report_text(
            &PrRecord {
                state: Some("open".into()),
                base_ref: Some("main".into()),
                head_sha: HEAD.to_owned(),
                author: Default::default(),
            },
            &[],
            Some(&LocalLane {
                config: lane(),
                apps: ReviewApps::default(),
                ledger: Ok(Ledger::default()),
            }),
            &forge,
            &view("2026-12-22T13:00:00Z"),
        )
        .unwrap();
        assert!(!text.contains("Keys counted from"), "{text}");
        assert_eq!(forge.review_reads.get(), 0);

        let forge = Forge {
            reviews: Some(Err("listing did not parse".into())),
            ..Forge::default()
        };
        let err = report_text(
            &PrRecord {
                state: Some("open".into()),
                base_ref: Some("main".into()),
                head_sha: HEAD.to_owned(),
                author: Default::default(),
            },
            &[],
            Some(&LocalLane {
                config: lane_counting("either"),
                apps: lane_counting("either").apps,
                ledger: Ok(Ledger::default()),
            }),
            &forge,
            &view("2026-12-22T13:00:00Z"),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("o/r#7: formal reviews could not be read: listing did not parse"),
            "{err}"
        );
    }
}
