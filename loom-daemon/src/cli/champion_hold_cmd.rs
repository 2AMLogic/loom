//! `loom-daemon champion-hold classify | merge-failed-marker` (#11932): the
//! I/O half of [`crate::champion_hold::classify`], called by
//! `champion-pr-merge.md`'s Verdict-State Janitor, its merge step, and its
//! "Merge Failed" notice. Reads go through REST (`gh api`), live (uncached):
//! both answers gate a merge or a post.
//!
//! | verb | stdout | exit |
//! |---|---|---|
//! | `classify --pr N` | `LOOM-CHAMPION-HOLD state=<s> pr=<N> detail=<d>` | 0 |
//! | `classify`, a hold `merge-pr.sh`'s protected-file gate opened (#17672) | `state=champion-hold … detail=kept-set` | 0 |
//! | `classify`, a hold with `loom:operator`, events unreadable | `state=champion-hold` (no repair this pass) | 0 |
//! | `classify`, labels or (blocked PR) comments unreadable | (nothing) | 3 |
//! | `classify`, a clear PR's base unreadable | (nothing) | 3 |
//! | `capped-routing --pr N` (#17616) | `route`, `routed`, `restoring`, `granted` or `ineligible` | 0 |
//! | `capped-routing`, the pull or the comments unreadable | (nothing) | 3 |
//! | `recency --pr N` (#17869) | `LOOM-CHAMPION-RECENCY state=<fresh|stale> pr=<N> last=<RFC 3339> age=<seconds>` | 0 |
//! | `recency`, the pull, the commits or the comments unreadable, or a date that does not parse | (nothing) | 3 |
//! | `merge-failed-marker --pr N --head SHA`, notice due | the marker line | 0 |
//! | `merge-failed-marker`, notice already posted for this head | (nothing) | 1 |
//! | `merge-failed-marker`, comments unreadable or no head | (nothing) | 3 |
//!
//! Every failure leaves stdout empty, so a caller matching on the line can
//! never read a failed read as `state=clear` or as "post the notice".
//!
//! A failed read is exit **3**, not 2, because 2 is clap's usage error: what a
//! `loom-daemon` older than this verb answers. Prompts resync independently of
//! the binary, so Champion tells the two apart. On an old binary it keeps its
//! pre-#11932 behaviour (`merge-pr.sh`'s label guard still refuses the merge);
//! on a failed read it skips the PR.

use crate::champion_hold::capped_routing::live_routing;
use crate::champion_hold::classify::{
    classify_operator, fetch_operator_adder, line_with_trusted, merge_failed_notice_due,
    needs_comments, stacked_base, stray_operator_candidate, with_stacked_base, PrClass,
};
use crate::champion_hold::ratification::{review_stamp, Gate, Keys};
use crate::cmd_out::CmdOutcome;
use crate::comment_trust::{parse_listing, records::parse_records, TrustPolicy};
use crate::role_runner::ratification_lane::{KeyStatus, LaneStatus, Review, ReviewApps};
use anyhow::Result;
use serde_json::Value;
use std::path::Path;

#[derive(clap::Subcommand)]
pub enum ChampionHoldCommand {
    /// Classify a PR for Champion (#11932): `clear` (run the criteria),
    /// `champion-hold` (Champion's own hold: leave it), `foreign-park`
    /// (`loom:blocked` from another actor: skip, no merge, no comment), or
    /// `contradiction` (`loom:pr` beside a contradicting verdict label: the
    /// janitor strips `loom:pr`), or `stray-operator` (a hold the fleet App
    /// labelled `loom:operator`, #11970: the janitor removes `loom:operator`),
    /// or `stacked-on-loom-branch` (based on a Loom stack branch, whether or
    /// not an open PR still heads it, #12761: skip, no merge, no comment).
    /// Exit 3 with no stdout when a read failed.
    Classify(TargetArgs),

    /// Whether Champion may consider its ordinary forward-progress exception.
    /// A human-granted cycle on the current head stays under operator control.
    CappedRecovery(TargetArgs),

    /// Whether the Capped-PR Recovery Pass routes a held PR at the rework cap
    /// to the operator inbox now (#17616): `route` once per cap episode;
    /// `routed`, `restoring` (the grant close owes the label), `granted`
    /// (an operator's grant answers the cap) or `ineligible` (the live PR is
    /// closed, frozen, released, operator-held or not a capped Champion hold)
    /// when it writes nothing. Exit 3 with no stdout when a read failed.
    CappedRouting(TargetArgs),

    /// Print the marker to post a "Merge Failed" notice under, when no trusted
    /// notice for `--head` stands yet (exit 0); exit 1 when one does, so the
    /// notice posts at most once per head (#11932); exit 3 when unreadable.
    MergeFailedMarker {
        #[command(flatten)]
        target: TargetArgs,

        /// The head SHA the merge failed at.
        #[arg(long, value_name = "SHA")]
        head: String,
    },

    /// Champion's `recency` criterion (#17869): the age of the PR's last real
    /// activity, the latest of a commit, a trusted comment that is neither
    /// Champion's own output nor a PR-lease record, and the PR's creation.
    /// `updatedAt` is never read. Prints `LOOM-CHAMPION-RECENCY
    /// state=<fresh|stale> pr=<N> last=<RFC 3339> age=<seconds>`: stale is
    /// strictly more than 24 h. Exit 3 with no stdout when a read failed or a
    /// date did not parse, so a failed read is never `fresh`.
    Recency(TargetArgs),

    /// Decide the ratification hold's tick for a PR (#12992): reads the head
    /// contents of every spec/decision file the PR changes and the trusted
    /// comments, and prints `LOOM-CHAMPION-RATIFICATION verdict=<clear|hold>
    /// action=<none|hold|stands|release|keys|doctor|capped|routed|clear> pr=<N>
    /// head=<sha> files=<a,b|-> keys=<pass|hold> ee=<v|legacy|-|unreadable>
    /// market=<…> ee_url=<url|-> market_url=<url|-> gate=<-|self-author|
    /// same-session> retry_pending=<true|false> held=<true|false> reviews=<stamp>`. A pending notice at this
    /// head makes a repeated failure quiet. `keys=pass` when both trusted reviewer keys approve
    /// the head (#16711), which ratifies without a person's release. The ee /
    /// market columns are each key's effective trusted verdict at the head
    /// (`-` not posted, `legacy` a marker without one, `unreadable` a
    /// trusted record without identity), and `gate` why an ee
    /// `request-changes` is not routed to Doctor (#16715). Exit 3 with no
    /// stdout when a read failed. The line's shape is a contract the shipped
    /// tick reads (`champion-ratification-hold.md`): a daemon older than
    /// #16715 prints no key column and answers `stands` for a head the ee key
    /// rejected, so the tick stops on a line without `ee=`, and
    /// [`crate::install_compat::REQUIRES_DAEMON`] dates the verb. The other
    /// way round, a tick older than #16715 has no branch for `doctor`: when
    /// the workspace's installed tick does not declare
    /// [`TICK_HANDOFF_CAPABILITY`], `doctor` is answered as that daemon
    /// without the handoff would have (#17032).
    Ratification(TargetArgs),

    /// Read-only calibration of merge-risk self-releases (#12952): lists PRs
    /// carrying a trusted `champion:merge-risk-self-release` record that merged
    /// at least `--min-age-days` ago with whether the merge commit was reverted
    /// within 7 days, then the hit rate per recorded-confidence bucket. Records
    /// with missing or invalid confidence are listed as omissions. Exit 3
    /// (no partial rows) when any read failed.
    SelfReleaseCalibration {
        /// Only PRs merged at least this many days ago are reported.
        #[arg(long, default_value_t = 7, value_name = "DAYS")]
        min_age_days: i64,

        /// How many of the most recently merged PRs to scan.
        #[arg(long, default_value_t = 200, value_name = "N")]
        limit: u32,

        /// Repository, `owner/repo`. Defaults to the current checkout's.
        #[arg(long, value_name = "NWO")]
        repo: Option<String>,
    },
}

#[derive(clap::Args)]
pub struct TargetArgs {
    /// The pull request number.
    #[arg(long, value_name = "N")]
    pr: u64,

    /// Repository, `owner/repo`. Defaults to the current checkout's.
    #[arg(long, value_name = "NWO")]
    repo: Option<String>,
}

/// Use the same reader routing for the evidence and its trusted comment listing.
fn read(op: &'static str, repo: &str, args: &[&str], root: &Path) -> CmdOutcome {
    if repo == "{owner}/{repo}" {
        crate::script_helpers::gh_read(op, args, root, false)
    } else {
        crate::script_helpers::gh_route::gh_read_for_repo(op, args, root, repo)
    }
}

fn trusted_comments(repo: &str, pr: u64, root: &Path, policy: &TrustPolicy) -> Option<Vec<Value>> {
    let path = format!("repos/{repo}/issues/{pr}/comments");
    let listing = crate::comment_trust::records::fetch_comment_listing_with(
        || {
            read("trust.comment_listing", repo, &["api", &path, "--paginate"], root)
                .ok_output()
                .map(|o| o.stdout.clone())
        },
        crate::forge_retry::thread_sleep,
    )?;
    policy.trusted_listing(&listing)
}

impl TargetArgs {
    /// Name the repository the reads will reach when `--repo` does not: the
    /// environment's (`LOOM_REPO`, else `GH_REPO`), else the one `gh` picks
    /// from the checkout's remotes (a fork's upstream, a `set-default` pin).
    /// The evidence is then read from that name, and its policy and trust are
    /// the ones applied (#17858). Exits 3 when the environment's value names
    /// no GitHub repository.
    fn bind_repo(&mut self, verb: &str, root: &Path) {
        if self.repo.is_some() {
            return;
        }
        // An empty `LOOM_REPO` still wins: the facade exports it, and `gh`
        // then resolves from the checkout.
        let value = std::env::var_os("LOOM_REPO").or_else(|| std::env::var_os("GH_REPO"));
        let value = value
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_default();
        if value.trim().is_empty() {
            use crate::write_scope::target::{gh_target, read_remotes};
            self.repo = gh_target(&read_remotes(root), None).map(|t| t.nwo);
            return;
        }
        self.repo = Some(
            crate::gh_invocation::cwd_route::github_nwo(&value)
                .unwrap_or_else(|| unreadable(verb, self.pr, "target repository")),
        );
    }

    fn repo(&self) -> &str {
        self.repo.as_deref().unwrap_or("{owner}/{repo}")
    }

    /// The checkout whose review policy and trust decide this PR's keys
    /// (#17858): the invoking one when it is the bound repository's, else
    /// another of that repository.
    /// Exits 3 when the host has none.
    fn policy_root(&self, verb: &str, root: &Path) -> std::path::PathBuf {
        match &self.repo {
            None => root.to_path_buf(),
            Some(nwo) => crate::role_runner::ratification_policy::target_workspace(root, nwo)
                .unwrap_or_else(|why| {
                    unreadable(verb, self.pr, &format!("review policy: {why:#}"))
                }),
        }
    }

    /// `records` as the Doctor routing reads them: with the Apps' effective
    /// reviews spliced in when this workspace counts them. Exits 3 when the
    /// policy or the history cannot be read.
    fn effective_history(&self, verb: &str, root: &Path, records: Vec<Value>) -> Vec<Value> {
        use crate::role_runner::{ratification_lane::Form, ratification_policy};
        let fail = |why: String| -> ! { unreadable(verb, self.pr, &why) };
        let policy_root = self.policy_root(verb, root);
        let apps = ratification_policy::load(&policy_root)
            .unwrap_or_else(|why| fail(format!("review policy: {why:#}")));
        if apps.form == Form::Comments {
            return records;
        }
        let nwo = resolve_repo(self.repo.clone(), || {
            crate::forge_cmd::repo_nwo_in(&crate::forge_cmd::gh_bin(), Some(root))
        })
        .unwrap_or_else(|| fail("repository".into()));
        ratification_policy::stop_history(&policy_root, &nwo, self.pr, &records)
            .unwrap_or_else(|why| fail(format!("review history: {why:#}")))
            .unwrap_or(records)
    }

    /// The PR's trusted comment bodies, oldest first. `None` when unreadable.
    fn trusted_bodies(&self, root: &Path) -> Option<Vec<String>> {
        let policy = TrustPolicy::for_root(&self.policy_root("trusted-comments", root));
        let comments = trusted_comments(self.repo(), self.pr, root, &policy)?;
        Some(
            comments
                .iter()
                .filter_map(|c| c.get("body").and_then(Value::as_str).map(str::to_string))
                .collect(),
        )
    }

    /// The PR's label names, live. `None` when unreadable.
    fn labels(&self, root: &Path) -> Option<Vec<String>> {
        let path = format!("repos/{}/issues/{}/labels?per_page=100", self.repo(), self.pr);
        let out = read("champion_hold.labels", self.repo(), &["api", &path], root);
        let doc = serde_json::from_slice::<Value>(&out.ok_output()?.stdout).ok()?;
        crate::verdict_gate::label_names(&doc)
    }

    /// A live REST read of `path`, decoded. `None` when unreadable.
    fn read_json(repo: &str, path: &str, root: &Path) -> Option<Value> {
        let out = read("champion_hold.read_json", repo, &["api", path], root);
        serde_json::from_slice::<Value>(&out.ok_output()?.stdout).ok()
    }

    /// This PR's base when it is a Loom stack branch (#12761), else `None`.
    /// One read of the PR for `base.ref`; the parent is not looked up (an
    /// open, merged or closed parent all mean "do not merge here"). `Err`
    /// when the base could not be read.
    fn loom_stack_base(&self, root: &Path) -> Result<Option<String>, &'static str> {
        let pull =
            Self::read_json(self.repo(), &format!("repos/{}/pulls/{}", self.repo(), self.pr), root)
                .ok_or("base")?;
        stacked_base(&pull).ok_or("base")
    }

    /// The PR's live head, its trusted comment records (oldest first) and
    /// the operator grant read off them. Exits 3 when any read failed.
    fn grant_reading(
        &self,
        verb: &str,
        root: &Path,
    ) -> (Value, String, Vec<Value>, crate::champion_hold::doctor_grant::Reading) {
        use crate::champion_hold::doctor_grant;
        let repo = self.repo();
        let pull = Self::read_json(repo, &format!("repos/{repo}/pulls/{}", self.pr), root)
            .unwrap_or_else(|| unreadable(verb, self.pr, "pull"));
        let head = pull
            .pointer("/head/sha")
            .and_then(Value::as_str)
            .filter(|head| doctor_grant::full_head(head))
            .unwrap_or_else(|| unreadable(verb, self.pr, "head"))
            .to_owned();
        let policy_root = self.policy_root(verb, root);
        let policy = TrustPolicy::for_root(&policy_root);
        let records = trusted_comments(repo, self.pr, root, &policy)
            .unwrap_or_else(|| unreadable(verb, self.pr, "trusted comments"));
        let nwo = pull
            .pointer("/base/repo/full_name")
            .and_then(Value::as_str)
            .unwrap_or(repo);
        let thread = crate::work_finder::step_item::TrustedComments::filtered(&policy, records)
            .with_workspace_reviews(&policy_root, nwo, self.pr, &policy)
            .unwrap_or_else(|why| unreadable(verb, self.pr, &why));
        let records = thread.verdict_records();
        let cycle = thread.grant_reading(&policy, &doctor_grant::block_id(&pull, self.pr));
        (pull, head, records.to_vec(), cycle)
    }
}

fn unreadable(verb: &str, pr: u64, what: &str) -> ! {
    eprintln!("champion-hold {verb}: PR #{pr}'s {what} could not be read");
    std::process::exit(3)
}

impl ChampionHoldCommand {
    pub fn run(self) -> Result<()> {
        self.run_with_gate(|_| Ok(()))
    }

    /// [`TargetArgs::bind_repo`] on the verb's target, once, before any read.
    fn bind_target(&mut self, root: &Path) {
        match self {
            Self::CappedRecovery(t) => t.bind_repo("capped-recovery", root),
            Self::CappedRouting(t) => t.bind_repo("capped-routing", root),
            Self::Classify(t) => t.bind_repo("classify", root),
            Self::Ratification(t) => t.bind_repo("ratification", root),
            _ => {}
        }
    }

    /// Let the tools entry point configure its read route for this workspace
    /// before the handler reads from it.
    pub fn run_with_gate(self, gate: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
        let root = super::forge_identity_cmd::workspace();
        gate(&root)?;
        // The step engine only honors operator grants on GitHub. Preserve
        // ordinary capped recovery on a forge without the PR lease protocol.
        if matches!(self, Self::CappedRecovery(_)) && crate::gitea_read::on_gitea(&root) {
            println!("eligible");
            return Ok(());
        }
        crate::forge_cmd::decline_gitea(Some(&root));
        let mut command = self;
        command.bind_target(&root);
        match command {
            ChampionHoldCommand::CappedRecovery(t) => {
                let (_, head, _, cycle) = t.grant_reading("capped-recovery", &root);
                println!(
                    "{}",
                    if cycle.operator_cycle_at(&head) {
                        "parked"
                    } else {
                        "eligible"
                    }
                );
                Ok(())
            }
            ChampionHoldCommand::CappedRouting(t) => {
                let (pull, head, records, cycle) = t.grant_reading("capped-routing", &root);
                // The same live read that gave the head: a release, a freeze
                // or a close since discovery answers `ineligible`.
                let labels = crate::verdict_gate::label_names(&pull["labels"])
                    .unwrap_or_else(|| unreadable("capped-routing", t.pr, "labels"));
                let open = pull["state"].as_str() == Some("open");
                println!("{}", live_routing(open, &labels, &records, &cycle, &head).token());
                Ok(())
            }
            ChampionHoldCommand::Classify(t) => {
                let labels = t
                    .labels(&root)
                    .unwrap_or_else(|| unreadable("classify", t.pr, "labels"));
                // The records, not their bodies: the stray test places the
                // grant close's restoration by its edit time (#17616).
                let records = if needs_comments(&labels) {
                    let policy = TrustPolicy::for_root(&t.policy_root("classify", &root));
                    let comments = trusted_comments(t.repo(), t.pr, &root, &policy)
                        .unwrap_or_else(|| unreadable("classify", t.pr, "trusted comments"));
                    // The history capped routing reads: an App's rejection
                    // bounds a restored routing's episode there and here.
                    t.effective_history("classify", &root, comments)
                } else {
                    Vec::new()
                };
                let trusted: Vec<crate::champion_hold::Record> = records
                    .iter()
                    .filter(|c| c["body"].is_string())
                    .map(crate::champion_hold::Record)
                    .collect();
                let adder = stray_operator_candidate(&labels, &trusted)
                    .then(|| {
                        // The target's roster says who is the fleet there.
                        let roster = t.policy_root("classify", &root);
                        fetch_operator_adder(t.repo(), t.pr, &root, &roster)
                    })
                    .flatten();
                let class = classify_operator(&labels, &trusted, adder);
                // Only a clear PR can merge, so only it pays for the base read.
                let class = if class == PrClass::Clear {
                    let base = t
                        .loom_stack_base(&root)
                        .unwrap_or_else(|what| unreadable("classify", t.pr, what));
                    with_stacked_base(class, base.as_deref())
                } else {
                    class
                };
                println!("{}", line_with_trusted(&class, &trusted, t.pr));
                Ok(())
            }
            ChampionHoldCommand::SelfReleaseCalibration {
                min_age_days,
                limit,
                repo,
            } => {
                // `gh pr list` does not expand `{owner}/{repo}` (only `gh api`
                // does), so the real `owner/repo` is resolved once here.
                let repo = resolve_repo(repo, || {
                    crate::forge_cmd::repo_nwo_in(&crate::forge_cmd::gh_bin(), Some(&root))
                })
                .unwrap_or_else(|| {
                    eprintln!(
                        "champion-hold self-release-calibration: could not resolve the current repository (pass --repo owner/repo)"
                    );
                    std::process::exit(3)
                });
                match calibration_report(&repo, min_age_days, limit, &root) {
                    Ok(report) => {
                        print!("{report}");
                        Ok(())
                    }
                    Err(what) => {
                        eprintln!("champion-hold self-release-calibration: {what}");
                        std::process::exit(3)
                    }
                }
            }
            ChampionHoldCommand::Ratification(t) => {
                println!("{}", ratification_line(&t, &root));
                Ok(())
            }
            ChampionHoldCommand::Recency(t) => {
                println!("{}", recency_line(&t, &root));
                Ok(())
            }
            ChampionHoldCommand::MergeFailedMarker { target, head } => {
                let trusted = target
                    .trusted_bodies(&root)
                    .unwrap_or_else(|| unreadable("merge-failed-marker", target.pr, "comments"));
                let head = head.trim();
                if head.is_empty() || !head.bytes().all(|b| b.is_ascii_hexdigit()) {
                    eprintln!("champion-hold merge-failed-marker: --head {head:?} is not a SHA");
                    std::process::exit(3)
                }
                match merge_failed_notice_due(&trusted, head) {
                    Some(marker) => {
                        println!("{marker}");
                        Ok(())
                    }
                    None => std::process::exit(1),
                }
            }
        }
    }
}

/// The recency verb's stdout line; exits 3 on any failed read.
fn recency_line(t: &TargetArgs, root: &Path) -> String {
    use crate::champion_hold::recency;
    let repo = t.repo();
    let fail = |what: &str| -> ! { unreadable("recency", t.pr, what) };
    let pull = TargetArgs::read_json(repo, &format!("repos/{repo}/pulls/{}", t.pr), root)
        .unwrap_or_else(|| fail("pull"));
    // The endpoint stops at 250 commits; `evaluate` refuses a stale verdict
    // from a listing shorter than the pull's own count.
    let path = format!("repos/{repo}/pulls/{}/commits", t.pr);
    let listing = read("champion_hold.recency_commits", repo, &["api", &path, "--paginate"], root);
    let listing = listing.ok_output().unwrap_or_else(|| fail("commits"));
    // A REST listing, so an empty one prints `[]`: no output is a failed read.
    let commits = parse_listing(&listing.stdout).unwrap_or_else(|| fail("commits"));
    let policy = TrustPolicy::for_root(&t.policy_root("recency", root));
    let records =
        trusted_comments(repo, t.pr, root, &policy).unwrap_or_else(|| fail("trusted comments"));
    match recency::evaluate(&pull, &commits, &records, chrono::Utc::now()) {
        Ok(verdict) => verdict.line(t.pr),
        Err(what) => fail(what),
    }
}

/// The ratification verb's stdout line; exits 3 on any failed read.
fn ratification_line(t: &TargetArgs, root: &Path) -> String {
    use crate::champion_hold::ratification::{
        decide, episode, notice_covers_reviews, scan_complete, Action, ChangedFile, Comment,
        Config, Episode, Verdict, HOLD_MARKER,
    };
    let repo = t.repo();
    let fail = |what: &str| -> ! { unreadable("ratification", t.pr, what) };
    let pull = TargetArgs::read_json(repo, &format!("repos/{repo}/pulls/{}", t.pr), root)
        .unwrap_or_else(|| fail("head"));
    let head = pull
        .pointer("/head/sha")
        .and_then(Value::as_str)
        .unwrap_or_else(|| fail("head"))
        .to_string();
    let path = format!("repos/{repo}/pulls/{}/files", t.pr);
    let listing = read("champion_hold.ratify_files", repo, &["api", &path, "--paginate"], root);
    let listing = listing.ok_output().unwrap_or_else(|| fail("file list"));
    let records = parse_records(&listing.stdout).unwrap_or_else(|| fail("file list"));
    let policy_root = t.policy_root("ratification", root);
    let effective = crate::config_resolver::resolve_effective_config(&policy_root);
    let cfg = Config::from_effective(&effective);
    let mut files = Vec::new();
    for v in records {
        let name = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        let mut f = ChangedFile {
            filename: name("filename").unwrap_or_else(|| fail("file list")),
            previous_filename: name("previous_filename"),
            status: name("status").unwrap_or_default(),
            head_content: None,
        };
        // Contents are read only for files the path rules select.
        if f.status != "removed" && ratification_candidate(&f, &cfg) {
            let path = format!("repos/{repo}/contents/{}?ref={head}", f.filename);
            let out = read(
                "champion_hold.head_content",
                repo,
                &["api", "-H", "Accept: application/vnd.github.raw", &path],
                root,
            );
            f.head_content = out
                .ok_output()
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
        }
        files.push(f);
    }
    // A candidate whose head content could not be read must fail closed
    // (#13932): exit 3, the documented read-failed path, even when other
    // files already hold — never a truncated `files=` list at rc=0.
    let verdict = scan_complete(&files, &cfg);
    let (name, listed) = match &verdict {
        Verdict::Clear => ("clear", "-".to_string()),
        Verdict::Hold(paths) => ("hold", paths.join(",")),
        Verdict::Unreadable(_) => fail("head content"),
    };
    let policy = TrustPolicy::for_root(&policy_root);
    let records =
        trusted_comments(repo, t.pr, root, &policy).unwrap_or_else(|| fail("trusted comments"));
    let comments: Vec<Comment> = records.iter().filter_map(Comment::from_record).collect();
    // #17858: the formal reviews are read only when App reviews count, by
    // the same rule the gate reads them; an unread history leaves the keys
    // unreadable, so the hold stands.
    let apps = crate::role_runner::ratification_policy::load(&policy_root)
        .unwrap_or_else(|why| fail(&format!("review policy: {why:#}")));
    let nwo = pull
        .pointer("/base/repo/full_name")
        .and_then(Value::as_str)
        .unwrap_or(repo);
    let source = crate::role_runner::ratification_lane::GhPrSource::new(&policy_root, nwo, &policy);
    let reviews = crate::role_runner::ratification_lane::reviews_for(&apps, &source, t.pr);
    let reviews = reviews.as_ref().map(Vec::as_slice).map_err(String::as_str);
    let action_for = |keys| decide(&verdict, &comments, &head, keys);
    let cols = key_cols_in_forms(&pull, &head, t.pr, &records, &apps, reviews, |status| {
        // Check authors only if this rejection would otherwise route to Doctor.
        let rejected = Keys {
            pass: false,
            request_changes: true,
        };
        if action_for(rejected) == Action::Doctor {
            doctor_gate(&pull, status, t, root)
        } else {
            None
        }
    });
    let ep = episode(&comments);
    let held = matches!(ep, Episode::Held { .. });
    let retry_pending = matches!(
        ep,
        Episode::Held { head: Some(h), retry_pending: true } if h == head
    );
    let mut action = action_for(cols.keys);
    if action == Action::Stands
        && comments
            .iter()
            .rev()
            .find(|c| c.body.starts_with(HOLD_MARKER))
            .is_some_and(|notice| !notice_covers_reviews(&notice.body, &cols.reviews))
    {
        action = Action::Hold;
    }
    // #17032: a tick older than the handoff has no branch for `doctor`. Given
    // that line it matches nothing, leaves `SKIP_REMAINING` unset and the pass
    // runs on toward the merge. A workspace whose installed tick does not
    // declare the capability gets the answer such a tick can act on — what a
    // daemon without #16715 said — until its resync lands.
    if action == Action::Doctor {
        let tick = installed_tick(root);
        let without = action_for(Keys {
            pass: cols.keys.pass,
            request_changes: false,
        });
        action = for_installed_tick(tick.as_deref(), action, without);
        if action != Action::Doctor {
            eprintln!(
                "champion-hold ratification: the installed \
                 .claude/commands/loom/champion-ratification-hold.md cannot act on doctor \
                 (it predates #16715); answering {action:?} until the workspace is resynced"
            );
        }
    }
    let action = action.after_grant(
        &records,
        &policy,
        &head,
        &crate::champion_hold::doctor_grant::block_id(&pull, t.pr),
    );
    format!(
        "LOOM-CHAMPION-RATIFICATION verdict={name} action={} pr={} head={head} files={listed} \
         keys={} ee={} market={} ee_url={} market_url={} gate={} retry_pending={retry_pending} held={held} reviews={}",
        action.as_str(),
        t.pr,
        if cols.keys.pass { "pass" } else { "hold" },
        cols.ee,
        cols.market,
        cols.ee_url,
        cols.market_url,
        cols.gate,
        cols.reviews,
    )
}

/// The line the installed `champion-ratification-hold.md` carries when its
/// tick can act on the handoff (#17032). A tick older than #16715 has no
/// branch for `doctor`: it matches nothing and the pass runs on toward the
/// merge. The verb reads it, never the daemon's own version: a host with the
/// handoff can be dispatched into a workspace installed before it.
pub const TICK_HANDOFF_CAPABILITY: &str = "<!-- loom:capability ratification-doctor-handoff -->";

/// The installed tick of the workspace at `root`, the file a Champion session
/// there runs. `None` when it cannot be read (none is installed).
fn installed_tick(root: &Path) -> Option<String> {
    std::fs::read_to_string(root.join(".claude/commands/loom/champion-ratification-hold.md")).ok()
}

/// #17032: `action`, unless it is the one answer an older tick cannot act on.
/// `doctor` to a tick that does not carry [`TICK_HANDOFF_CAPABILITY`] becomes
/// `without_handoff`, the answer a daemon without #16715 gave. A workspace
/// with no readable tick has nobody to misread the answer, so it stands.
fn for_installed_tick(
    tick: Option<&str>,
    action: crate::champion_hold::ratification::Action,
    without_handoff: crate::champion_hold::ratification::Action,
) -> crate::champion_hold::ratification::Action {
    match tick {
        Some(tick)
            if action == crate::champion_hold::ratification::Action::Doctor
                && !tick
                    .lines()
                    .any(|line| line.trim() == TICK_HANDOFF_CAPABILITY) =>
        {
            without_handoff
        }
        _ => action,
    }
}

/// What the verb's line says about the reviewer keys at `head` of one PR
/// (#16711, #16715).
#[derive(Debug, PartialEq, Eq)]
struct KeyCols {
    keys: Keys,
    ee: String,
    market: String,
    ee_url: String,
    market_url: String,
    gate: &'static str,
    reviews: String,
}

/// The keys' columns from the PR record and the trusted comment records.
/// `pass` is whether both trusted reviewer keys approve `head` (#16711): the
/// ratification gate ([`crate::role_runner::ratification_gate::evaluate_gate`])
/// read off the status [`trusted_key_status`] resolves — the same resolution the
/// `ratification-lane status` report prints. A marker is bound to its PR by
/// `block=<owner/name>#<N>`, so the PR record's own `base.repo.full_name`
/// names it — never the `{owner}/{repo}` placeholder. Anything unreadable
/// (no full name, a record without its identity fields) is no key: fail
/// closed to the hold, the verdicts shown as `unreadable`, nothing routed.
///
/// `request_changes` is whether the ee key's effective marker says
/// `request-changes` at this head and `gate` — consulted only then, since
/// only then does the author set bear on the decision — withheld nothing
/// (#16715). The market key's verdict alone never routes.
#[cfg(test)]
fn key_cols(
    pull: &Value,
    head: &str,
    pr: u64,
    trusted: &[Value],
    gate: impl FnOnce(&LaneStatus) -> Option<Gate>,
) -> KeyCols {
    key_cols_in_forms(pull, head, pr, trusted, &ReviewApps::default(), Ok(&[]), gate)
}

/// [`key_cols`] under the forms that count in `apps` (#17858): the keys are
/// resolved by [`trusted_key_status_in_forms`], the one resolution the gate
/// and the lane read, with `reviews` the PR's formal review history as the
/// verb read it — an unread one leaves the keys unreadable.
#[allow(clippy::too_many_arguments)]
fn key_cols_in_forms(
    pull: &Value,
    head: &str,
    pr: u64,
    trusted: &[Value],
    apps: &ReviewApps,
    reviews: Result<&[Review], &str>,
    gate: impl FnOnce(&LaneStatus) -> Option<Gate>,
) -> KeyCols {
    use crate::champion_hold::ratification::trusted_key_status_in_forms;
    use crate::role_runner::ratification_gate::evaluate_gate;
    let status = pull
        .pointer("/base/repo/full_name")
        .and_then(Value::as_str)
        .and_then(|nwo| {
            trusted_key_status_in_forms(apps, nwo, pr, head, trusted, reviews)
                .ok()
                .flatten()
        });
    let reviews = review_stamp(status.as_ref());
    let Some(status) = status else {
        // An unreadable trusted record leaves the effective verdict unknown
        // (a later one may reject): hold, never a `pass` computed from the
        // readable subset (#16715).
        return KeyCols {
            keys: Keys {
                pass: false,
                request_changes: false,
            },
            ee: "unreadable".into(),
            market: "unreadable".into(),
            ee_url: "-".into(),
            market_url: "-".into(),
            gate: "-",
            reviews,
        };
    };
    let col = |k: &KeyStatus| match &k.effective {
        Some(m) => (m.verdict.clone().unwrap_or_else(|| "legacy".into()), m.url.clone()),
        None => ("-".to_string(), "-".to_string()),
    };
    let pass = evaluate_gate(&status).passes();
    let (ee, ee_url) = col(&status.ee);
    let (market, market_url) = col(&status.market);
    let request_changes = ee == "request-changes";
    let gate = if request_changes { gate(&status) } else { None };
    KeyCols {
        keys: Keys {
            pass,
            request_changes: request_changes && gate.is_none(),
        },
        ee,
        market,
        ee_url,
        market_url,
        gate: gate.map_or("-", Gate::as_str),
        reviews,
    }
}

/// #16715: the gate on routing this head's ee `request-changes` to Doctor —
/// the release decision's self-author and same-session checks (2am#388,
/// 2am#378) over the PR's author set ([`author_set`]), which mirrors 2am's
/// `resolve_authors`. Read only for a pending Doctor handoff. Any
/// unreadable input exits 3: an author set that cannot be read never routes
/// a PR (2am's "refusing to certify non-authorship").
fn doctor_gate(pull: &Value, status: &LaneStatus, t: &TargetArgs, root: &Path) -> Option<Gate> {
    use crate::champion_hold::ratification::{author_set, design_refs, routing_gate, Commit};
    let repo = t.repo();
    let fail = |what: &str| -> ! { unreadable("ratification", t.pr, what) };
    let login = |v: &Value, path: &str| v.pointer(path).and_then(Value::as_str).map(str::to_string);
    let author = login(pull, "/user/login").unwrap_or_else(|| fail("author set"));
    let body = pull.get("body").and_then(Value::as_str).unwrap_or("");
    let path = format!("repos/{repo}/pulls/{}/commits", t.pr);
    let out = read("champion_hold.ratify_commits", repo, &["api", &path, "--paginate"], root);
    let listing = out.ok_output().unwrap_or_else(|| fail("author set"));
    let records = parse_records(&listing.stdout).unwrap_or_else(|| fail("author set"));
    // The commits endpoint caps at 250 even paginated, and an empty success
    // parses as an empty list: either would drop an author from the set.
    // Require the listing to match the PR's own commit count (#16715).
    let expected = pull.get("commits").and_then(Value::as_u64);
    if expected.is_none_or(|n| n == 0 || n > 250 || usize::try_from(n) != Ok(records.len())) {
        fail("author set");
    }
    let commits: Vec<Commit> = records
        .iter()
        .map(|c| Commit {
            author: login(c, "/author/login"),
            committer: login(c, "/committer/login"),
            message: c
                .pointer("/commit/message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        })
        .collect();
    let issue_authors: Vec<String> = design_refs(body)
        .into_iter()
        .map(|(r, n)| {
            let r = r.as_deref().unwrap_or(repo);
            TargetArgs::read_json(r, &format!("repos/{r}/issues/{n}"), root)
                .and_then(|v| login(&v, "/user/login"))
                .unwrap_or_else(|| fail("author set"))
        })
        .collect();
    routing_gate(status, &author_set(&author, body, &commits, &issue_authors))
}

fn ratification_candidate(
    f: &crate::champion_hold::ratification::ChangedFile,
    cfg: &crate::champion_hold::ratification::Config,
) -> bool {
    crate::champion_hold::ratification::is_candidate(f, cfg)
}

/// The explicit `--repo`, else the resolved current checkout's `owner/repo`.
/// Never the `{owner}/{repo}` placeholder: that only works in `gh api` paths.
fn resolve_repo(
    explicit: Option<String>,
    resolve: impl FnOnce() -> Option<String>,
) -> Option<String> {
    explicit
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty())
        .or_else(resolve)
        .filter(|r| r.contains('/') && !r.contains('{'))
}

/// The calibration report, or the first failed read (no partial rows).
fn calibration_report(
    repo: &str,
    min_age_days: i64,
    limit: u32,
    root: &Path,
) -> Result<String, String> {
    use crate::champion_hold::calibration::{
        is_mature, recorded_confidence, summarize, Row, REVERT_WINDOW_DAYS,
    };
    let now = chrono::Utc::now();
    let list = read(
        "champion_hold.merged_prs",
        repo,
        &[
            "pr",
            "list",
            "--repo",
            repo,
            "--state",
            "merged",
            "--limit",
            &limit.to_string(),
            "--json",
            "number,mergedAt,mergeCommit",
        ],
        root,
    );
    let list = list.ok_output().ok_or("merged PR list could not be read")?;
    let prs: Vec<Value> =
        serde_json::from_slice(&list.stdout).map_err(|_| "merged PR list is not JSON")?;
    let mut rows = Vec::new();
    let mut omissions = String::new();
    let mut immature = 0usize;
    for p in &prs {
        let pr = p
            .get("number")
            .and_then(Value::as_u64)
            .ok_or("PR without a number")?;
        let merged_at = p
            .get("mergedAt")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<chrono::DateTime<chrono::Utc>>().ok())
            .ok_or_else(|| format!("PR #{pr}: merge time unreadable"))?;
        let trusted = trusted_comments(repo, pr, root, &TrustPolicy::for_root(root))
            .ok_or_else(|| format!("PR #{pr}: comments unreadable"))?;
        let bodies: Vec<String> = trusted
            .iter()
            .filter_map(|c| c.get("body").and_then(Value::as_str).map(str::to_string))
            .collect();
        let confidence = match recorded_confidence(&bodies) {
            Ok(Some(value)) => value,
            Ok(None) => continue,
            Err(reason) => {
                omissions.push_str(&format!("# PR #{pr} omitted: {reason}\n"));
                continue;
            }
        };
        if !is_mature(merged_at, now, min_age_days) {
            immature += 1;
            continue;
        }
        let sha = p
            .pointer("/mergeCommit/oid")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("PR #{pr}: merge commit unreadable"))?;
        let window_end = merged_at + chrono::Duration::days(REVERT_WINDOW_DAYS);
        let reverted = revert_in_window(repo, pr, sha, window_end, root)?
            || reverts_by_pr(repo, pr, sha, window_end, root)?;
        rows.push(Row {
            pr,
            confidence,
            merged_at,
            reverted,
        });
    }
    let mut out = format!(
        "# merge-risk self-release calibration for {repo} (min age {min_age_days}d, scanned {} merged PRs)\n\
         # revert detection is a heuristic: 'This reverts commit <sha>' on origin/main or a PR body 'Reverts {repo}#N', within {REVERT_WINDOW_DAYS}d of the merge\n\
         # {immature} self-released PR(s) younger than the window omitted\n",
        prs.len()
    );
    out.push_str(&omissions);
    for r in &rows {
        out.push_str(&format!(
            "PR #{} confidence={:.2} merged_at={} reverted={}\n",
            r.pr,
            r.confidence,
            r.merged_at.format("%Y-%m-%d"),
            if r.reverted { "yes" } else { "no" }
        ));
    }
    out.push_str("bucket n reverted hit_rate\n");
    for b in summarize(&rows) {
        let rate = b
            .hit_rate
            .map_or("-".to_string(), |h| format!("{:.0}%", h * 100.0));
        out.push_str(&format!("{} {} {} {rate}\n", b.bucket, b.n, b.reverted));
    }
    Ok(out)
}

/// Whether a commit on `origin/main` reverts `sha` within the window.
fn revert_in_window(
    _repo: &str,
    pr: u64,
    sha: &str,
    window_end: chrono::DateTime<chrono::Utc>,
    root: &Path,
) -> Result<bool, String> {
    let out = std::process::Command::new("git")
        .current_dir(root)
        .args(["log", "origin/main", "-F", "--grep"])
        .arg(format!("This reverts commit {sha}"))
        .arg("--format=%cI")
        .output()
        .map_err(|e| format!("PR #{pr}: git log failed: {e}"))?;
    if !out.status.success() {
        return Err(format!("PR #{pr}: git log of origin/main failed"));
    }
    revert_dates_in_window(&String::from_utf8_lossy(&out.stdout), window_end)
        .map_err(|l| format!("PR #{pr}: unreadable revert date {l:?}"))
}

/// Whether any `%cI` line is at or before `window_end`; `Err(line)` on a bad date.
fn revert_dates_in_window(
    log: &str,
    window_end: chrono::DateTime<chrono::Utc>,
) -> Result<bool, String> {
    let mut any = false;
    for l in log.lines().filter(|l| !l.is_empty()) {
        let at = l
            .parse::<chrono::DateTime<chrono::Utc>>()
            .map_err(|_| l.to_string())?;
        any |= at <= window_end;
    }
    Ok(any)
}

/// Whether a PR created within the window says `Reverts <repo>#<pr>`.
fn reverts_by_pr(
    repo: &str,
    pr: u64,
    sha: &str,
    window_end: chrono::DateTime<chrono::Utc>,
    root: &Path,
) -> Result<bool, String> {
    let q = format!("\"Reverts {repo}#{pr}\" in:body");
    let out = read(
        "champion_hold.revert_search",
        repo,
        &[
            "pr",
            "list",
            "--repo",
            repo,
            "--state",
            "all",
            "--search",
            &q,
            "--limit",
            "20",
            "--json",
            "number,body,createdAt",
        ],
        root,
    );
    let out = out
        .ok_output()
        .ok_or_else(|| format!("PR #{pr}: revert search failed"))?;
    let found: Vec<Value> = serde_json::from_slice(&out.stdout)
        .map_err(|_| format!("PR #{pr}: revert search is not JSON"))?;
    Ok(search_has_revert(&found, pr, sha, repo, window_end))
}

/// Whether any searched PR (not `pr` itself) created within the window reverts `pr`.
fn search_has_revert(
    found: &[Value],
    pr: u64,
    sha: &str,
    repo: &str,
    window_end: chrono::DateTime<chrono::Utc>,
) -> bool {
    found.iter().any(|f| {
        let body = f.get("body").and_then(Value::as_str).unwrap_or("");
        let created = f
            .get("createdAt")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<chrono::DateTime<chrono::Utc>>().ok());
        f.get("number").and_then(Value::as_u64) != Some(pr)
            && created.is_some_and(|c| c <= window_end)
            && crate::champion_hold::calibration::reverts(body, sha, repo, pr)
    })
}

#[cfg(test)]
mod calibration_io_tests {
    use super::*;
    use serde_json::json;

    fn t(s: &str) -> chrono::DateTime<chrono::Utc> {
        s.parse().unwrap()
    }

    #[test]
    fn resolve_repo_never_yields_the_placeholder() {
        assert_eq!(resolve_repo(Some("o/r".into()), || panic!("not needed")), Some("o/r".into()));
        assert_eq!(resolve_repo(None, || Some("a/b".into())), Some("a/b".into()));
        assert_eq!(resolve_repo(None, || None), None);
        assert_eq!(resolve_repo(None, || Some("{owner}/{repo}".into())), None);
        assert_eq!(resolve_repo(Some("{owner}/{repo}".into()), || None), None);
        assert_eq!(resolve_repo(Some(" ".into()), || Some("a/b".into())), Some("a/b".into()));
    }

    #[test]
    fn revert_log_window() {
        let end = t("2026-10-08T00:00:00Z");
        assert_eq!(revert_dates_in_window("", end), Ok(false));
        assert_eq!(revert_dates_in_window("2026-10-07T00:00:00+00:00\n", end), Ok(true));
        assert_eq!(revert_dates_in_window("2026-10-09T00:00:00+00:00\n", end), Ok(false));
        assert!(revert_dates_in_window("garbage\n", end).is_err());
    }

    #[test]
    fn pr_body_revert_decisions() {
        let end = t("2026-10-08T00:00:00Z");
        let found = |n: u64, body: &str, at: &str| {
            vec![json!({"number": n, "body": body, "createdAt": at})]
        };
        // reverted: a different PR in the window naming the real repo
        assert!(search_has_revert(
            &found(9, "Reverts o/r#5", "2026-10-02T00:00:00Z"),
            5,
            "abc",
            "o/r",
            end
        ));
        // the unresolved placeholder never matches a real revert body
        assert!(!search_has_revert(
            &found(9, "Reverts o/r#5", "2026-10-02T00:00:00Z"),
            5,
            "abc",
            "{owner}/{repo}",
            end
        ));
        // clean: no search hits
        assert!(!search_has_revert(&[], 5, "abc", "o/r", end));
        // outside the window
        assert!(!search_has_revert(
            &found(9, "Reverts o/r#5", "2026-10-09T00:00:00Z"),
            5,
            "abc",
            "o/r",
            end
        ));
        // the PR itself, an unrelated PR number
        assert!(!search_has_revert(
            &found(5, "Reverts o/r#5", "2026-10-02T00:00:00Z"),
            5,
            "abc",
            "o/r",
            end
        ));
        assert!(!search_has_revert(
            &found(9, "Reverts o/r#55", "2026-10-02T00:00:00Z"),
            5,
            "abc",
            "o/r",
            end
        ));
    }
}

#[cfg(test)]
mod key_cols_tests {
    use super::{key_cols, KeyCols};
    use crate::champion_hold::ratification::Gate;
    use crate::role_runner::ratification_lane::{LaneStatus, Review, ReviewApps};
    use serde_json::{json, Value};

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
    const NO_GATE: fn(&LaneStatus) -> Option<Gate> = |_| None;

    fn pull() -> Value {
        json!({"head": {"sha": HEAD}, "base": {"repo": {"full_name": "o/r"}}})
    }

    fn rec(id: u64, key: &str, verdict: &str, sha: &str, block: &str) -> Value {
        json!({
            "id": id,
            "created_at": "2026-12-03T12:00:00Z",
            "html_url": format!("https://example/o/r/pull/7#issuecomment-{id}"),
            "user": {"login": "loom-fleet-dispatch[bot]"},
            "body": format!(
                "<!-- RATIFY-KEY: {key} verdict={verdict} block={block} sha={sha} \
                 reviewer=ratification-{key} date=2026-12-03T12:00:00Z -->\nreview"
            ),
        })
    }

    fn cols(trusted: &[Value], gate: fn(&LaneStatus) -> Option<Gate>) -> KeyCols {
        key_cols(&pull(), HEAD, 7, trusted, gate)
    }

    /// #16711: the verb's `keys=` reads both approving keys at this head and
    /// this PR, from the records it already treats as trusted.
    #[test]
    fn both_approving_keys_at_this_head_pass_and_anything_less_holds() {
        let both = [
            rec(1, "ee", "approve", HEAD, "o/r#7"),
            rec(2, "market", "competitive", HEAD, "o/r#7"),
        ];
        assert!(cols(&both, NO_GATE).keys.pass);
        // One key missing, or negative: held, and the notice shows what each key said.
        assert!(!cols(&both[..1], NO_GATE).keys.pass);
        let negative = [both[0].clone(), rec(2, "market", "escalate", HEAD, "o/r#7")];
        let c = cols(&negative, NO_GATE);
        assert!(!c.keys.pass && !c.keys.request_changes);
        assert_eq!(
            (c.ee.as_str(), c.market.as_str(), c.market_url.as_str()),
            ("approve", "escalate", "https://example/o/r/pull/7#issuecomment-2")
        );
        // A changed head: the keys name the old one.
        let moved = "f".repeat(40);
        assert!(!key_cols(&pull(), &moved, 7, &both, NO_GATE).keys.pass);
        // Another PR's keys do not carry over.
        assert!(!key_cols(&pull(), HEAD, 8, &both, NO_GATE).keys.pass);
        // No repo name on the PR record: fail closed.
        assert!(!key_cols(&json!({}), HEAD, 7, &both, NO_GATE).keys.pass);
    }

    #[test]
    fn a_keys_release_follows_the_effective_reviews_until_merge() {
        use crate::champion_hold::ratification::{
            decide, Action, Comment, Verdict, KEYS_LINE, RELEASED_MARKER,
        };
        let verdict = Verdict::Hold(vec!["spec/a.md".into()]);
        let approvals = [
            rec(1, "ee", "approve", HEAD, "o/r#7"),
            rec(2, "market", "competitive", HEAD, "o/r#7"),
        ];
        let release = format!("{RELEASED_MARKER}\n<!-- champion:hold-state head={HEAD} -->");
        let operator = [Comment::new("champion", &release)];
        let automatic = [Comment::new(
            "champion",
            &format!("{release}\n{KEYS_LINE} head={HEAD} -->"),
        )];
        let keys = cols(&approvals, NO_GATE).keys;
        assert_eq!(decide(&verdict, &[], HEAD, keys), Action::Keys);
        assert_eq!(decide(&verdict, &automatic, HEAD, keys), Action::None);
        for (key, revised, expected) in [
            ("ee", "request-changes", Action::Doctor),
            ("market", "escalate", Action::Hold),
            ("market", "uncompetitive", Action::Hold),
        ] {
            let mut reviews = approvals.to_vec();
            reviews.push(rec(4, key, revised, HEAD, "o/r#7"));
            let keys = cols(&reviews, NO_GATE).keys;
            assert_eq!(decide(&verdict, &automatic, HEAD, keys), expected, "{revised}");
            assert_eq!(decide(&verdict, &operator, HEAD, keys), Action::None, "{revised}");
        }
    }

    /// #16715: two readable approving keys followed by an unreadable trusted
    /// record cannot establish the effective verdict (the unreadable one may
    /// be a rejection): hold, with both columns `unreadable`.
    #[test]
    fn an_unreadable_trusted_record_holds_even_beside_two_approving_keys() {
        let mut records = vec![
            rec(1, "ee", "approve", HEAD, "o/r#7"),
            rec(2, "market", "competitive", HEAD, "o/r#7"),
        ];
        assert!(cols(&records, NO_GATE).keys.pass);
        records.push(json!({"id": 3, "user": {"login": "x[bot]"}, "body": "no identity fields"}));
        let c = cols(&records, NO_GATE);
        assert!(!c.keys.pass && !c.keys.request_changes);
        assert_eq!((c.ee.as_str(), c.market.as_str()), ("unreadable", "unreadable"));
    }

    /// A formal review as the REST listing reports it, submitted by the
    /// App whose account id is `account`.
    fn review_row(id: u64, account: u64, key: &str, verdict: &str, sha: &str) -> Value {
        json!({
            "id": id,
            "user": {"login": format!("ratify-{key}[bot]"), "id": account, "type": "Bot"},
            "body": format!(
                "<!-- RATIFY-KEY: {key} verdict={verdict} block=o/r#7 sha={sha} \
                 reviewer=ratification-{key} date=2026-12-03T12:00:00Z -->\nreview"
            ),
            "state": if verdict == "request-changes" { "CHANGES_REQUESTED" } else { "APPROVED" },
            "commit_id": sha,
            "submitted_at": "2026-12-03T12:00:00Z",
            "html_url": format!("https://example/o/r/pull/7#pullrequestreview-{id}")
        })
    }

    fn apps(counts: &str) -> ReviewApps {
        crate::role_runner::ratification_lane::ReviewApps::from_effective(&json!({
            "ratificationLane": {"reviewApps": {
                "counts": counts,
                "ee": {"endpoint": "https://ratify-ee.example.internal/v1/review", "accountId": 11111},
                "market": {"endpoint": "https://ratify-market.example.internal/v1/review", "accountId": 22222}
            }}
        })).unwrap()
    }

    fn reviews(rows: &[Value]) -> Result<Vec<Review>, String> {
        rows.iter()
            .map(|row| Review::from_record(row).ok_or_else(|| "malformed".to_string()))
            .collect()
    }

    /// #17858: under a workspace that counts App reviews, the verb reads the
    /// keys through the same resolution as the gate — an ee `request-changes`
    /// delivered as the ee App's review routes to Doctor exactly as a
    /// comment marker does — and without the setting the reviews are not
    /// looked at. An unread history under the setting leaves the keys
    /// unreadable: the hold stands and nothing routes.
    #[test]
    fn the_verb_reads_app_reviews_through_the_gate_under_the_setting_only() {
        let approved = vec![
            review_row(10, 11111, "ee", "approve", HEAD),
            review_row(11, 22222, "market", "competitive", HEAD),
        ];
        let comments = [
            rec(1, "ee", "approve", HEAD, "o/r#7"),
            rec(2, "market", "competitive", HEAD, "o/r#7"),
        ];
        let approved_reviews = reviews(&approved).unwrap();
        for counts in ["either", "reviews"] {
            let c = super::key_cols_in_forms(
                &pull(),
                HEAD,
                7,
                &[],
                &apps(counts),
                Ok(&approved_reviews),
                NO_GATE,
            );
            assert!(c.keys.pass, "{counts}: {c:?}");
            assert_eq!((c.ee.as_str(), c.market.as_str()), ("approve", "competitive"), "{counts}");
        }
        let rejected = reviews(&[
            review_row(10, 11111, "ee", "request-changes", HEAD),
            review_row(11, 22222, "market", "competitive", HEAD),
        ])
        .unwrap();
        let c = super::key_cols_in_forms(
            &pull(),
            HEAD,
            7,
            &[],
            &apps("reviews"),
            Ok(&rejected),
            NO_GATE,
        );
        assert!(!c.keys.pass && c.keys.request_changes, "{c:?}");
        // Without the setting: the same reviews are not looked at, and an
        // unreadable review history changes nothing.
        let c = super::key_cols_in_forms(
            &pull(),
            HEAD,
            7,
            &comments,
            &ReviewApps::default(),
            Err("unread"),
            NO_GATE,
        );
        assert!(c.keys.pass, "{c:?}");
        // Under the setting an unread history holds and routes nothing.
        let c = super::key_cols_in_forms(
            &pull(),
            HEAD,
            7,
            &comments,
            &apps("either"),
            Err("unread"),
            NO_GATE,
        );
        assert!(!c.keys.pass && !c.keys.request_changes, "{c:?}");
        assert_eq!((c.ee.as_str(), c.market.as_str()), ("unreadable", "unreadable"));
        // In `reviews` a review by the other key's App counts for neither.
        let swapped = reviews(&[
            review_row(10, 22222, "ee", "approve", HEAD),
            review_row(11, 11111, "market", "competitive", HEAD),
        ])
        .unwrap();
        let c = super::key_cols_in_forms(
            &pull(),
            HEAD,
            7,
            &comments,
            &apps("reviews"),
            Ok(&swapped),
            NO_GATE,
        );
        assert!(!c.keys.pass, "{c:?}");
        assert_eq!((c.ee.as_str(), c.market.as_str()), ("-", "-"));
    }

    /// #16715: only the ee key's effective, trusted `request-changes` at this
    /// head routes the PR, and only when the gate withholds nothing. (An
    /// untrusted marker never reaches `key_cols`: the listing it reads is
    /// trust-filtered.)
    #[test]
    fn an_ee_request_changes_at_this_head_is_routed_unless_a_gate_withholds_it() {
        let rejected = [rec(1, "ee", "request-changes", HEAD, "o/r#7")];
        let c = cols(&rejected, NO_GATE);
        assert!(c.keys.request_changes && !c.keys.pass);
        assert_eq!(
            (
                c.ee.as_str(),
                c.ee_url.as_str(),
                c.market.as_str(),
                c.market_url.as_str(),
                c.gate
            ),
            ("request-changes", "https://example/o/r/pull/7#issuecomment-1", "-", "-", "-")
        );
        // A gate withholds it: held for the operator, the gate named.
        let c = cols(&rejected, |_| Some(Gate::SelfAuthor));
        assert!(!c.keys.request_changes);
        assert_eq!(c.gate, "self-author");
        // The market key's verdict alone is the operator's.
        let market_only = [rec(1, "market", "uncompetitive", HEAD, "o/r#7")];
        assert!(!cols(&market_only, NO_GATE).keys.request_changes);
        // Stale (an older head), another PR's, or superseded by a newer
        // approve: not this head's ee verdict.
        let moved = "f".repeat(40);
        assert!(
            !key_cols(&pull(), &moved, 7, &rejected, NO_GATE)
                .keys
                .request_changes
        );
        assert!(
            !key_cols(&pull(), HEAD, 8, &rejected, NO_GATE)
                .keys
                .request_changes
        );
        let newer = [rejected[0].clone(), rec(2, "ee", "approve", HEAD, "o/r#7")];
        let c = cols(&newer, NO_GATE);
        assert!(!c.keys.request_changes);
        assert_eq!(c.ee, "approve");
        // The gate is read only for a rejection at this head.
        let mut consulted = false;
        let c = key_cols(&pull(), HEAD, 7, &market_only, |_| {
            consulted = true;
            None
        });
        assert!(!consulted);
        assert_eq!(c.gate, "-");
        // A trusted record without its identity: no verdict is claimed and
        // nothing routes.
        let mut blind = rec(1, "ee", "request-changes", HEAD, "o/r#7");
        blind.as_object_mut().unwrap().remove("html_url");
        let c = cols(&[blind], NO_GATE);
        assert!(!c.keys.request_changes && !c.keys.pass);
        assert_eq!(
            (c.ee.as_str(), c.market.as_str(), c.ee_url.as_str()),
            ("unreadable", "unreadable", "-")
        );
    }

    /// #17857: the hold's gate takes a market `not-applicable` beside the ee
    /// approve at this head — the same answer `ratification-lane status`
    /// prints — and holds on it without that approve, or once the ee review
    /// classifies its case `relax-after-fail`. The market word alone never
    /// routes.
    #[test]
    fn a_market_not_applicable_passes_only_beside_the_ee_approve_and_never_under_relax() {
        use crate::champion_hold::ratification::{decide, Action, Verdict};
        let ee = rec(1, "ee", "approve", HEAD, "o/r#7");
        let mut na = rec(2, "market", "not-applicable", HEAD, "o/r#7");
        let listed = format!(
            "{}\nVerdict:\n\nOut-of-scope rows\n\n|Row|Why|\n|-|-|\n|note|internal|\n",
            na["body"].as_str().unwrap()
        );
        na["body"] = json!(listed);
        let both = [ee.clone(), na.clone()];
        let c = cols(&both, NO_GATE);
        assert!(c.keys.pass && !c.keys.request_changes, "{}", c.gate);
        assert_eq!(
            (c.ee.as_str(), c.market.as_str(), c.market_url.as_str()),
            ("approve", "not-applicable", "https://example/o/r/pull/7#issuecomment-2")
        );
        let verdict = Verdict::Hold(vec!["spec/a.md".into()]);
        assert_eq!(decide(&verdict, &[], HEAD, c.keys), Action::Keys);
        // Without the ee approve the word stands on nothing.
        assert!(!cols(std::slice::from_ref(&na), NO_GATE).keys.pass);
        let refused = [rec(1, "ee", "request-changes", HEAD, "o/r#7"), na.clone()];
        let c = cols(&refused, NO_GATE);
        assert!(c.keys.request_changes && !c.keys.pass);
        // The ee review says relax-after-fail: held, for the operator.
        let relaxed = json!({
            "id": 1,
            "created_at": "2026-12-03T12:00:00Z",
            "html_url": "https://example/o/r/pull/7#issuecomment-1",
            "user": {"login": "loom-fleet-dispatch[bot]"},
            "body": format!(
                "<!-- RATIFY-KEY: ee verdict=approve block=o/r#7 sha={HEAD} reviewer=ratification-ee \
                 date=2026-12-03T12:00:00Z -->\nChange type (Step 1): Relax-After-Fail\n"
            ),
        });
        let c = cols(&[relaxed, na], NO_GATE);
        assert!(!c.keys.pass && !c.keys.request_changes);
        assert_eq!((c.ee.as_str(), c.market.as_str()), ("approve", "not-applicable"));
    }
}

#[cfg(test)]
mod installed_tick_tests {
    use super::{for_installed_tick, TICK_HANDOFF_CAPABILITY};
    use crate::champion_hold::ratification::Action;

    /// #17032: the mirror of the stale daemon. A host with the handoff
    /// dispatched into a workspace installed before it (#17032: v0.20.92's
    /// tick) answered `doctor`; that tick has no such branch and
    /// ran on toward the merge. The verb now answers only what the installed
    /// tick can act on.
    #[test]
    fn a_tick_without_the_handoff_is_never_answered_doctor() {
        let current = format!(
            "---\ndisable-model-invocation: true\n---\n{TICK_HANDOFF_CAPABILITY}\n# Champion: Ratification Hold\n"
        );
        let old = "---\ndisable-model-invocation: true\n---\n# Champion: Ratification Hold\n";
        assert_eq!(
            for_installed_tick(Some(&current), Action::Doctor, Action::Stands),
            Action::Doctor
        );
        // Held at this head: the quiet answer a daemon without the handoff gave.
        assert_eq!(for_installed_tick(Some(old), Action::Doctor, Action::Stands), Action::Stands);
        // Never held: its hold notice.
        assert_eq!(for_installed_tick(Some(old), Action::Doctor, Action::Hold), Action::Hold);
        // The marker must be the line itself, not prose that quotes it.
        let quoted = format!("see {TICK_HANDOFF_CAPABILITY} below\n");
        assert_eq!(
            for_installed_tick(Some(&quoted), Action::Doctor, Action::Stands),
            Action::Stands
        );
        // No readable tick: nobody to misread the answer.
        assert_eq!(for_installed_tick(None, Action::Doctor, Action::Stands), Action::Doctor);
        // Only the handoff's answer is at stake.
        for action in [
            Action::None,
            Action::Hold,
            Action::Stands,
            Action::Release,
            Action::Keys,
            Action::Routed,
            Action::Clear,
        ] {
            assert_eq!(for_installed_tick(Some(old), action, Action::Stands), action);
        }
    }
}
