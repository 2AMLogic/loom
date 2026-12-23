//! `loom-daemon notify-cleared-blockers` — the close-triggered `loom:blocked`
//! re-check (issue #9102, item 2 of #8927's deferred "Suggested fix" list).
//!
//! # The gap this closes
//!
//! `loom-daemon check-stale-blocked` (#8927) re-checks every open
//! `loom:blocked` artifact once per `/loom:sweep` pre-wave, which finds a stale
//! block within days but never *the moment it goes stale*. In #8927's incident,
//! issue #178 sat blocked for eleven months on a blocker that closed the day
//! after the block was applied. This command watches the close event itself:
//! `merge-pr.sh`'s post-merge path calls it once per merge, with the merged PR
//! and every issue that merge closed as `--closed`, right beside the
//! closed-issue `loom:building` cleanup (#6199).
//!
//! # Reused, not re-parsed
//!
//! Population, text and evidence: [`batch`]'s REST + ETag gatherer, the one
//! `check-stale-blocked` runs, through [`notify::gather_cited`] (#10515). That
//! filter runs [`crate::stale_blocked::cited_among`] (`dep_recheck`'s
//! prose extractor and `## Dependencies` parser) over each artifact's text, so
//! the closing-PR and blocker-state reads run only for the artifacts that cite
//! a closed number. Classification: the advisory's own [`classify`]. No second
//! reference parser exists here (`.loom/docs/shell-language-policy.md`).
//!
//! # Cost (#10515)
//!
//! This runs once per merge. The per-artifact `gh issue view` gatherer it
//! used to run cost one GraphQL read per open `loom:blocked` artifact per
//! merge, plus three or more per citer — thousands of points a day. Now: one
//! ETag'd REST listing, a comment walk only where there are comments (mostly
//! `304`s, and warmed by the sweep's `check-stale-blocked` pass), and at most
//! one GraphQL point per 100 citers. The one remaining GraphQL read of the
//! scan is `--pr`'s closing references. A local unpark repeats the evidence
//! reads for that issue under the writer lock. An issue carrying `loom:issue`
//! also needs its split state checked before the writer removes that label,
//! and once more before the notice that says why.
//!
//! # This command WRITES, unlike `check-stale-blocked`
//!
//! It posts one comment per newly-cleared artifact. It edits labels only in the
//! one carve-out of #13331 ([`unpark_eligible`]): an issue parked by the
//! Curator whose every blocker has resolved loses `loom:blocked` and is left
//! with exactly one stage label ([`Destination`], #17441) — `loom:triage` when
//! it still carries it, so the release returns it to Curator and records no
//! curation; otherwise `loom:curated` (never `loom:issue` — promotion stays
//! Champion/human) — and the comment states the transition. A finished split
//! tracker — children exist and are all closed — also loses the `loom:issue`
//! it still carries ([`finished_split_children`], #17222): the children carry
//! the code, so the unpark must not leave it dispatchable. Every other case
//! stays comment-only. `--dry-run` restores a read-only preview.
//!
//! An unreadable split state before the release keeps the hold. The notice
//! reads the children again before it is posted (#17729): a child that
//! reopened in between puts `loom:issue` back, and the notice says so instead
//! of calling the tracker finished.
//!
//! # Idempotency
//!
//! Each posted comment carries one `<!-- loom:blocker-cleared:#<N> -->` marker
//! per closed number it reports. A candidate already carrying the marker for
//! every closed number it cites is skipped, so a re-run (or a retried merge)
//! never double-posts. Before the local writer releases a hold it saves the
//! notice in user state. A matching close event or a resweep on that host
//! can finish an interrupted delivery after the issue leaves the listing. A
//! pending notice whose issue has since moved past the stage it was to
//! announce is retired with the reason reported (#17728).
//!
//! # Best-effort, always exit 0
//!
//! The merge already happened; nothing here may fail it. Unreadable artifacts
//! are skipped and named on stderr, never guessed about.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::cmd_out::CmdOutcome;
use crate::dep_recheck::extract::{Input, EPIC_PHASE_LABEL};
use crate::fleet_curation_broker::{Broker, Transport, UnparkDestination as Destination};
use crate::forge_listing::RestIssue;
use crate::gh_invocation::GhTarget;
use crate::parent_link::{self, SplitState};
use crate::script_helpers::{gh_read, gh_write};
use crate::stale_blocked::notify::{self, marker_for};
use crate::stale_blocked::{batch, budget, classify, resolved, Artifact, Evidence, Verdict};
use crate::tools_mode::{curation_broker, workflow_gate, Entry};
use crate::write_scope::Verdict as Scope;

use super::stale_blocked::DEFAULT_LIMIT;

mod pending;

#[derive(clap::Args)]
pub struct NotifyClearedBlockersArgs {
    /// Issue/PR number(s) that just closed or merged. Repeatable, and also
    /// accepts several values after one flag, so one merge is one scan.
    #[arg(long, value_name = "N", num_args = 1.., required_unless_present_any = ["pr", "resweep"])]
    pub closed: Vec<i64>,

    /// A just-merged PR: adds the PR itself plus every issue it closed
    /// (`closingIssuesReferences`, the same source as `merge-pr.sh`'s
    /// `forge_pr_close_targets`) to the closed set. What `merge-pr.sh` passes.
    #[arg(long, value_name = "N")]
    pub pr: Option<i64>,

    /// Re-sweep every open `loom:blocked` issue instead of reacting to a close:
    /// unpark (and comment on) each one that is `unpark_eligible`, even when it
    /// already carries a `loom:blocker-cleared` marker from an earlier
    /// comment-only notification. Non-eligible items are left untouched.
    /// Conflicts with `--closed` and `--pr`.
    #[arg(long, conflicts_with_all = ["closed", "pr"])]
    pub resweep: bool,

    /// Print nothing when nothing was newly cleared.
    #[arg(long)]
    pub quiet: bool,

    /// Report what would be posted without posting it.
    #[arg(long)]
    pub dry_run: bool,

    /// Repository to scan, as `owner/name`. Defaults to whatever `gh` resolves
    /// from `--repo-root`.
    #[arg(long, value_name = "OWNER/NAME")]
    pub repo: Option<String>,

    /// Directory to run `gh` from. Defaults to the current directory.
    #[arg(long, value_name = "PATH")]
    pub repo_root: Option<PathBuf>,

    /// Maximum number of open `loom:blocked` artifacts to examine, per
    /// population (issues and PRs are capped separately). Same default as
    /// `check-stale-blocked`.
    #[arg(long, value_name = "N", default_value_t = DEFAULT_LIMIT)]
    pub limit: u32,

    /// Skip the open `loom:blocked` pull-request population.
    #[arg(long)]
    pub no_prs: bool,
}

/// One artifact this close event newly cleared (or would, under `--dry-run`).
struct Notified {
    kind: Artifact,
    number: i64,
    cited: Vec<i64>,
    reasons: Vec<String>,
    posted: bool,
    unparked: Option<Unparked>,
    /// On a fleet-route failure, why the broker call did not land.
    why: Option<String>,
}

enum Unparked {
    To(Destination),
    /// A legacy broker only confirmed the release of the hold.
    UnknownDestination,
}

/// How one dependent's writes went, per route (#14465): the local `gh`
/// writer or the fleet broker's scoped `notify_cleared_blocker` operation.
enum WriteOutcome {
    /// `--dry-run`: nothing was written and the report renders the preview.
    Preview,
    /// Nothing was written and the dependent was not notified; the caller
    /// reports this already-worded line on stderr and moves on.
    Skipped(String),
    /// The writes ran: `posted` is whether the marker comment is on the
    /// dependent, `unparked` whether the unpark edit happened.
    Done {
        posted: bool,
        unparked: Option<Unparked>,
        why: Option<String>,
    },
}

/// Everything one dependent's write dispatch needs, gathered where the
/// discovery loop produced it (#14465): the artifact, its evidence and the
/// route's target context.
struct Dispatch<'a> {
    kind: Artifact,
    number: i64,
    cited: &'a [i64],
    reasons: &'a [String],
    evidence: &'a Evidence,
    eligible: bool,
    body: &'a str,
    writer: &'a LocalWriter<'a>,
}

struct LocalWriter<'a> {
    root: &'a Path,
    repo: Option<&'a str>,
    scanned: Option<&'a str>,
    permission: std::cell::OnceCell<Scope>,
    pending: Option<pending::Store>,
}

impl NotifyClearedBlockersArgs {
    /// Always `Ok(())` — see the module doc's "Best-effort" section.
    pub fn run(self) -> Result<()> {
        self.run_routed::<crate::fleet_curation_broker::Reqwest>(None)
    }

    /// The fleet route (#14465): reads and discovery stay on the fleet
    /// reader the mode gate configured, and every write goes to the
    /// broker's scoped `notify_cleared_blocker` operation — one call per
    /// (dependent, closed blocker) — instead of a local `gh` edit. There is
    /// no write-scope probe here (it would consult the reader for a
    /// credential that never carries the write); the broker verifies the
    /// repository, the closed trigger and the citation server-side before
    /// its first mutation and performs the eligible issue's unpark itself.
    /// The report uses the broker's confirmed destination when the response
    /// includes it (#17441). A broker failure is reported per dependent
    /// without falling back to a local writer.
    pub fn run_fleet<T: Transport>(&self, broker: &Broker<T>) -> Result<()> {
        self.run_routed(Some(broker))
    }

    /// Run on the route `mode` selects for `entry` (#14465, #15254): the
    /// fleet route sends every write to the scoped broker
    /// ([`Self::run_fleet`]); every other route is [`Self::run`]. One gate
    /// call: its notes and env side effects happen once. A dry run evaluates
    /// it with `writes = false`, so a preview is never refused, and never
    /// takes the broker route (#15260).
    pub fn run_gated(self, entry: Entry) -> Result<()> {
        let root = self
            .repo_root
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        if workflow_gate(&root, !self.dry_run, entry)? && !self.dry_run {
            self.run_fleet(&curation_broker()?)
        } else {
            self.run()
        }
    }

    fn run_routed<T: Transport>(&self, broker: Option<&Broker<T>>) -> Result<()> {
        let root = match &self.repo_root {
            Some(r) => r.clone(),
            None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        };
        crate::forge_cmd::decline_gitea(Some(&root));
        let repo = self.repo.clone().or_else(|| {
            std::env::var("LOOM_REPO")
                .ok()
                .filter(|r| !r.trim().is_empty())
        });
        let repo = repo.as_deref();
        let target = crate::forge_etag_store::resolve_target(Some(&root), repo);
        let scanned = target.repo.as_deref();
        let writer = LocalWriter {
            root: &root,
            repo,
            scanned,
            permission: std::cell::OnceCell::new(),
            pending: pending::Store::for_target(&target),
        };
        let mut closed = self.closed.clone();
        let mut unread: Vec<String> = Vec::new();
        if let Some(pr) = self.pr {
            closed.push(pr);
            match pr_close_targets(pr, scanned, &root) {
                Ok(targets) => closed.extend(targets),
                Err(why) => unread.push(format!("PR #{pr} closing references: {why}")),
            }
        }
        closed.sort_unstable();
        closed.dedup();

        let mut forge = batch::GhStaleBlockedForge::new(&root, repo);
        let fleet = crate::forge_identity::FleetLogins::for_root(&root);
        let opts = batch::Options {
            limit: self.limit,
            no_prs: self.no_prs,
            floor: budget::Floor::default(),
        };
        // `--resweep` skips `gather_cited`: its `has_marker` short-circuit is
        // exactly what hides the already-notified parked issues.
        let (gathering, mut cited) = if self.resweep {
            (batch::gather_all(&mut forge, &fleet, opts), Default::default())
        } else {
            let c = notify::gather_cited(&mut forge, &fleet, opts, &closed);
            (c.gathering, c.cited)
        };
        if let Some(why) = gathering.enumerate_error {
            unread.push(format!("population: {why}"));
        }

        let mut notified: Vec<Notified> = Vec::new();
        // A released issue has already disappeared from the blocked listing.
        // Replay only the matching close event, or all pending notices on a resweep.
        if let Some(store) = writer.pending.as_ref().filter(|_| broker.is_none()) {
            match store.numbers() {
                Ok(numbers) => {
                    for number in numbers {
                        match store.retry(number, &closed, self, &writer) {
                            Ok(Some(n)) => notified.push(n),
                            Ok(None) => {}
                            Err(why) => unread.push(format!("issue #{number}: {why:#}")),
                        }
                    }
                }
                Err(why) => unread.push(format!("pending unpark notices: {why}")),
            }
        }
        for g in gathering.items {
            let evidence = match g.evidence {
                Ok(e) => e,
                Err(why) => {
                    unread.push(format!("{} #{}: {why}", g.kind.label(), g.number));
                    continue;
                }
            };
            let cited = if self.resweep {
                resweep_cited(&evidence)
            } else {
                let Some(c) = cited.remove(&(g.kind, g.number)) else {
                    continue;
                };
                c
            };
            let reasons = match classify(&evidence) {
                Verdict::Stale(reasons) => reasons,
                Verdict::Superseded { cleared, .. } => cleared,
                // Unticked (#9274): every checklist ref resolved but a box is
                // still unticked. Not stale (an unticked box is unmet until a
                // human confirms it), yet "tick the box or drop the block" is
                // exactly the human signal this advisory exists to send.
                Verdict::Unticked {
                    resolved_refs,
                    unparsed,
                } => vec![unticked_reason(&resolved_refs, unparsed)],
                // StillBlocked: the forge does not (yet) read the cited number
                // as resolved. Undocumented cannot follow a citation. Neither
                // is a cleared block worth a comment.
                Verdict::Undocumented | Verdict::HeldWithReason { .. } | Verdict::StillBlocked => {
                    continue
                }
            };
            let eligible = unpark_eligible(g.kind, &g.labels, &g.body, &evidence);
            // A resweep acts only on what it can unpark: everything else
            // already got its advisory comment.
            if self.resweep && !eligible {
                continue;
            }
            let (posted, unparked, why) = match self.dispatch_writes(
                broker,
                Dispatch {
                    kind: g.kind,
                    number: g.number,
                    cited: &cited,
                    reasons: &reasons,
                    evidence: &evidence,
                    eligible,
                    body: &g.body,
                    writer: &writer,
                },
            ) {
                WriteOutcome::Preview => {
                    (false, eligible.then(|| Unparked::To(Destination::of(&g.labels))), None)
                }
                WriteOutcome::Skipped(line) => {
                    unread.push(line);
                    continue;
                }
                WriteOutcome::Done {
                    posted,
                    unparked,
                    why,
                } => (posted, unparked, why),
            };
            notified.push(Notified {
                kind: g.kind,
                number: g.number,
                cited,
                reasons,
                posted,
                unparked,
                why,
            });
        }

        report(&notified, &closed, &unread, self.dry_run, self.quiet, self.resweep);
        Ok(())
    }

    /// Run one dependent's writes on the resolved route. The local route is
    /// the original flow: the write-scope gate names the one target both
    /// mutations carry, the label edit goes first, and a failed resweep edit
    /// posts no comment. The fleet route sends the broker's scoped op once
    /// per cited closed blocker, and reports its outcome.
    fn dispatch_writes<T: Transport>(
        &self,
        broker: Option<&Broker<T>>,
        d: Dispatch<'_>,
    ) -> WriteOutcome {
        let Dispatch {
            kind,
            number,
            cited,
            reasons,
            evidence,
            eligible,
            writer,
            ..
        } = d;
        let kind_label = kind.label();
        if self.dry_run {
            return WriteOutcome::Preview;
        }
        let Some(broker) = broker else {
            // The local route: scope both mutations to the resolved target.
            let target = match writer.target() {
                Ok(target) => target,
                Err(why) => return WriteOutcome::Skipped(format!("{kind_label} #{number}: {why}")),
            };
            if eligible {
                match unpark_local(target, &d, self.resweep) {
                    Ok(Some(edit)) => {
                        return WriteOutcome::Done {
                            posted: true,
                            unparked: Some(Unparked::To(edit.destination)),
                            why: None,
                        };
                    }
                    Ok(None) => {}
                    Err(why) => {
                        return WriteOutcome::Skipped(format!("{kind_label} #{number}: {why:#}"))
                    }
                }
            }
            if self.resweep {
                return WriteOutcome::Skipped(format!(
                    "{kind_label} #{number}: unpark failed; no comment posted"
                ));
            }
            let body = comment_body_for(kind, cited, reasons, None, false, Split::Untouched);
            let posted = post_comment(kind, number, &body, target, writer.root);
            record(number, posted, None);
            return WriteOutcome::Done {
                posted,
                unparked: None,
                why: None,
            };
        };
        // The fleet route (#14465): one broker call per (dependent, closed).
        let Some(repo) = writer.scanned else {
            return WriteOutcome::Skipped(format!(
                "{kind_label} #{number}: no resolved repository to name for the fleet broker"
            ));
        };
        // A resweep has no closed set: send the cited numbers the evidence
        // shows resolved (the broker verifies closure server-side; a
        // ticked-but-open dependency entry is not a closed blocker).
        let closed_set: Vec<i64> = if self.resweep {
            resolved_cited(evidence)
        } else {
            cited.to_vec()
        };
        let mut posted = true;
        let mut unparked = None;
        let mut why: Option<String> = None;
        for closed in closed_set {
            match broker.notify_cleared_blocker(repo, number, closed) {
                Ok(outcome) => {
                    let commented = outcome.comment.is_some();
                    if !commented {
                        posted = false;
                        why.get_or_insert_with(|| format!("#{closed}: broker returned no comment"));
                    }
                    let transition = outcome.unpark.filter(|_| outcome.unblocked);
                    if outcome.unblocked {
                        unparked = Some(match &transition {
                            Some(confirmed) => Unparked::To(confirmed.destination),
                            None => Unparked::UnknownDestination,
                        });
                    }
                    if !outcome.replayed {
                        record(
                            number,
                            commented,
                            transition.map(|confirmed| (confirmed.added, confirmed.removed)),
                        );
                    }
                }
                Err(e) => {
                    posted = false;
                    why.get_or_insert_with(|| format!("#{closed}: {e}"));
                }
            }
        }
        if resweep_skips_comment(self.resweep, self.dry_run, unparked.is_some()) {
            let mut line = format!("{kind_label} #{number}: unpark failed; no comment posted");
            if let Some(w) = &why {
                line.push_str(&format!(" ({w})"));
            }
            return WriteOutcome::Skipped(line);
        }
        WriteOutcome::Done {
            posted,
            unparked,
            why,
        }
    }
}

impl LocalWriter<'_> {
    fn target(&self) -> Result<&str> {
        match self.permission.get_or_init(|| {
            crate::write_scope::may_write_from_at(self.root, self.repo, "notify-cleared-blockers")
        }) {
            Scope::Allow(nwo) if self.scanned.is_some_and(|r| r.eq_ignore_ascii_case(nwo)) => {
                Ok(nwo)
            }
            Scope::Allow(nwo) => anyhow::bail!(
                "write target {nwo} differs from scanned repository {}",
                self.scanned.unwrap_or("unresolved")
            ),
            Scope::Deny(why) => anyhow::bail!("{why}"),
        }
    }
}

fn record(number: i64, posted: bool, delta: Option<(Vec<String>, Vec<String>)>) {
    use crate::telemetry::trace::journal::forge_output::{
        record_ambient, record_labels, ForgeOutput,
    };
    let Ok(item) = u64::try_from(number) else {
        return;
    };
    if posted {
        record_ambient(&ForgeOutput::Comment(item));
    }
    if let Some((added, removed)) = delta {
        record_labels(item, added, removed);
    }
}

/// In `--resweep`, a comment is posted only where the unpark happened (or on a
/// dry run). Pure, so tested.
fn resweep_skips_comment(resweep: bool, dry_run: bool, unparked: bool) -> bool {
    resweep && !dry_run && !unparked
}

/// The blocker numbers an artifact's evidence cites (`--resweep` has no closed
/// set to intersect with). Local numbers only (a cross-repo number would
/// collide with a local one in the number-keyed idempotency markers). Sorted, deduplicated. Pure, so tested.
fn resweep_cited(ev: &Evidence) -> Vec<i64> {
    let mut v: Vec<i64> = ev
        .prose
        .iter()
        .map(|r| r.number)
        .chain(
            ev.named
                .iter()
                .filter(|d| d.repo.is_none())
                .map(|d| d.number),
        )
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// The cited local numbers the evidence shows **resolved**: what a fleet
/// resweep may hand the broker's `notify_cleared_blocker` as `closed` (the
/// broker verifies closure server-side; a ticked-but-open `## Dependencies`
/// entry has no looked-up state and is not one). Sorted, deduplicated.
/// Pure, so tested.
fn resolved_cited(ev: &Evidence) -> Vec<i64> {
    let mut v: Vec<i64> = ev
        .prose
        .iter()
        .filter(|r| resolved(&r.state))
        .map(|r| r.number)
        .chain(
            ev.named
                .iter()
                .filter(|d| d.repo.is_none() && d.state.as_deref().is_some_and(resolved))
                .map(|d| d.number),
        )
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// The issues a merged PR closed, per the forge's own `closingIssuesReferences`.
pub(super) fn pr_close_targets(
    pr: i64,
    repo: Option<&str>,
    root: &Path,
) -> Result<Vec<i64>, String> {
    let n = pr.to_string();
    let mut args = vec![
        "pr",
        "view",
        n.as_str(),
        "--json",
        "closingIssuesReferences",
    ];
    if let Some(r) = repo {
        args.extend(["--repo", r]);
    }
    match gh_read("notify.close_targets", &args, root, false) {
        CmdOutcome::Ran(o) if o.status.success() => parse_close_targets(&o.stdout),
        CmdOutcome::Ran(o) => Err(format!("gh pr view exited {}", o.status)),
        CmdOutcome::Unavailable(u) => Err(format!("gh pr view could not be run: {u:?}")),
    }
}

/// Parse `gh pr view --json closingIssuesReferences` output. Pure, so tested.
fn parse_close_targets(stdout: &[u8]) -> Result<Vec<i64>, String> {
    #[derive(serde::Deserialize)]
    struct Ref {
        number: i64,
    }
    #[derive(serde::Deserialize)]
    struct View {
        #[serde(default, rename = "closingIssuesReferences")]
        refs: Vec<Ref>,
    }
    serde_json::from_slice::<View>(stdout)
        .map(|v| v.refs.into_iter().map(|r| r.number).collect())
        .map_err(|e| format!("unreadable closingIssuesReferences JSON: {e}"))
}

/// The reason line for a [`Verdict::Unticked`] citer (#9274). Pure, so the
/// wording is unit-tested.
fn unticked_reason(resolved_refs: &[String], unparsed: usize) -> String {
    let mut r = "the cited `## Dependencies` ref closed, but its checklist box is still unticked"
        .to_string();
    if !resolved_refs.is_empty() {
        r.push_str(&format!(": {}", resolved_refs.join(", ")));
    }
    if unparsed > 0 {
        r.push_str(&format!(" (plus {unparsed} unchecked line(s) with no readable ref)"));
    }
    r.push_str(". Tick the box once its whole condition is confirmed, or drop the block");
    r
}

/// The close-triggered notification comment. Pure, so the wording is
/// unit-tested; production code goes through [`comment_body_for`].
#[cfg(test)]
fn comment_body(
    kind: Artifact,
    cited: &[i64],
    reasons: &[String],
    unparked: Option<&UnparkEdit>,
) -> String {
    comment_body_for(kind, cited, reasons, unparked, false, Split::Untouched)
}

/// What an unpark notice says about a split tracker (#17222).
#[derive(Clone, Copy)]
enum Split<'a> {
    /// Not a finished split tracker: `loom:issue` was left alone.
    Untouched,
    /// The tracker's children are all closed, so `loom:issue` came off with
    /// the hold.
    AllClosed(&'a [u32]),
    /// `loom:issue` came off, but a child is no longer closed, so it was put
    /// back (#17729).
    Reopened,
}

/// [`comment_body`] with the `--resweep` wording: there is no close event, so
/// the cited blockers are described as closed, not "just closed".
///
/// `unparked` is the edit an eligible unpark made; `None` leaves the
/// comment-only advisory. Its destination selects the transition sentence:
/// `loom:curated` restored, or the issue returned to Curator (#17441).
/// `split` selects what is said about a split tracker (#17222).
fn comment_body_for(
    kind: Artifact,
    cited: &[i64],
    reasons: &[String],
    unparked: Option<&UnparkEdit>,
    resweep: bool,
    split: Split<'_>,
) -> String {
    let refs: Vec<String> = cited.iter().map(|n| format!("#{n}")).collect();
    let when = if resweep { "closed" } else { "just closed" };
    let mut body = format!(
        "**Cited blocker cleared**: {} {when}, and this {}'s `loom:blocked` cites it. \
         The block now reads as stale:\n",
        refs.join(", "),
        kind.label()
    );
    for r in reasons {
        body.push_str(&format!("- {r}\n"));
    }
    if let Some(edit) = unparked {
        body.push_str(
            "\n**Unparked**: every blocker in this issue's Curator park record has resolved, so ",
        );
        match edit.destination {
            Destination::Curated => {
                body.push_str("`loom:blocked` was removed and `loom:curated` restored (#13331). ");
            }
            Destination::Triage if edit.had_curated => {
                body.push_str(
                    "`loom:blocked` and `loom:curated` were removed. The issue keeps `loom:triage` \
                     and has returned to Curator, so an outstanding curation pass, a Champion \
                     send-back included, can finish on a single stage label (#17441). ",
                );
            }
            Destination::Triage => {
                body.push_str(
                    "`loom:blocked` was removed. The issue keeps `loom:triage` and has returned \
                     to Curator: `loom:curated` is not added, because no curation is recorded \
                     (#17441). ",
                );
            }
        }
        match split {
            Split::Untouched => {
                body.push_str(
                    "Promotion to `loom:issue` is unchanged: Champion or a human decides.\n",
                );
            }
            Split::AllClosed(children) => {
                let kids: Vec<String> = children.iter().map(|n| format!("#{n}")).collect();
                body.push_str(&format!(
                    "This is a split tracker whose children are all closed ({}): the children \
                     carry the code, so `loom:issue` was removed rather than left in place — a \
                     Builder has nothing to build (#17222). It re-enters intake/curation, where \
                     Curator can close it as already covered.\n",
                    kids.join(" ")
                ));
            }
            Split::Reopened => {
                body.push_str(
                    "This is a split tracker whose children were all closed when the hold was \
                     released, but no longer are: `loom:issue` was removed with the hold and \
                     has been put back (#17222).\n",
                );
            }
        }
    } else {
        body.push_str(
            "\nRe-check whether the block still applies and remove `loom:blocked` if not.\n",
        );
    }
    body.push_str(
        "Posted at merge time by `loom-daemon notify-cleared-blockers` (#9102), rather \
         than waiting for the next `check-stale-blocked` sweep pass (#8927).\n",
    );
    for n in cited {
        body.push('\n');
        body.push_str(&marker_for(*n));
    }
    body
}

/// Both mutations carry the admitted repository and the discovered dependent.
fn write(number: i64, repo: &str, root: &Path, op: &'static str, args: &[&str]) -> bool {
    if GhTarget::repo(repo).is_err() || u32::try_from(number).is_err() {
        return false;
    }
    let mut routed = args.to_vec();
    routed.extend(["--repo", repo]);
    gh_write(op, &routed, root, false).succeeded()
}

/// Post the notification comment. Returns whether `gh` reported success.
fn post_comment(kind: Artifact, number: i64, body: &str, repo: &str, root: &Path) -> bool {
    let entity = match kind {
        Artifact::Issue => "issue",
        Artifact::Pr => "pr",
    };
    let n = number.to_string();
    write(number, repo, root, "notify.comment", &[entity, "comment", &n, "--body", body])
}

/// Whether a newly-cleared artifact may be unparked mechanically (#13331).
///
/// All must hold: an issue carrying `loom:blocked` and none of `loom:operator`,
/// `loom:frozen` or a hard-exclusion label; a body whose park records are all
/// `by=curator` and all name a blocker (a reason-only record is a deliberate
/// hold); no unticked `## Dependencies` line; and every blocker the artifact
/// cites, local or cross-repo, resolved (a PR closed unmerged does not count,
/// see [`resolved`]). `by=` is a self-declared attribute, accepted because the
/// action only settles the issue on one of its two stage labels
/// ([`Destination`]) and approves nothing. Pure, so tested.
fn unpark_eligible(kind: Artifact, labels: &[String], body: &str, ev: &Evidence) -> bool {
    if kind != Artifact::Issue || !has_label(labels, "loom:blocked") || unpark_protected(labels) {
        return false;
    }
    let records = crate::park_record::parse(body);
    if records.is_empty()
        || !records.iter().all(|r| {
            r.blocker.is_some()
                && r.by
                    .as_deref()
                    .is_some_and(|b| b.eq_ignore_ascii_case("curator"))
        })
    {
        return false;
    }
    ev.unparsed_unchecked == 0
        && ev.named.iter().all(|d| d.checked)
        && !ev.prose.is_empty()
        && ev.prose.iter().all(|r| resolved(&r.state))
        && ev.remote.iter().all(|r| resolved(&r.state))
}

/// The children of a finished split tracker an unpark is about to release
/// (#17222): a parent whose children exist and are all closed. Only an issue
/// that still carries `loom:issue` has a queue label to drop, so only that
/// one is read.
///
/// Unlike the other `loom:issue` writers, an unreadable split state is not
/// fail-open here (#17729). The release either drops `loom:issue` or leaves
/// it, and without the children neither is known to be right: dropping it on
/// a tracker that is not finished takes the issue out of the queue, and
/// leaving it on a finished one returns an empty tracker to the Builder
/// queue. The hold stays, and the next trigger reads again.
fn finished_split_children(
    root: &Path,
    scanned: Option<&str>,
    number: i64,
    labels: &[String],
) -> Result<Vec<u32>> {
    if !has_label(labels, "loom:issue") {
        return Ok(Vec::new());
    }
    let (Some(slug), Ok(parent)) = (scanned, u32::try_from(number)) else {
        return Ok(Vec::new());
    };
    match split_state(root, slug, parent)? {
        SplitState::AllClosed(kids) => {
            let list: Vec<String> = kids.iter().map(|n| format!("#{n}")).collect();
            log::info!(
                "notify-cleared-blockers: unpark: #{parent} in {slug} is a split tracker whose \
                 children are all closed ({}) — the children carry the code, so `loom:issue` \
                 comes off with the hold (#17222)",
                list.join(" ")
            );
            Ok(kids)
        }
        SplitState::NoChildren | SplitState::OpenChildren(_) => Ok(Vec::new()),
    }
}

/// [`parent_link::split_state`] under the unpark's own `gh` deadline, with the
/// error that names the unreadable tracker (#17729).
fn split_state(root: &Path, slug: &str, parent: u32) -> Result<SplitState> {
    parent_link::split_state_bounded(crate::cmd_out::DEFAULT_TIMEOUT, root, slug, parent)
        .with_context(|| format!("the split state of #{parent} in {slug} could not be read"))
}

fn has_label(labels: &[String], name: &str) -> bool {
    labels.iter().any(|label| label == name)
}

fn unpark_protected(labels: &[String]) -> bool {
    has_label(labels, "loom:operator")
        || has_label(labels, "loom:frozen")
        || crate::hard_exclusion::is_hard_excluded(labels)
}

impl Destination {
    /// `loom:triage` wins whenever it is present, `loom:curated` beside it or
    /// not. Every writer of that label means Curator's turn, and the work
    /// finder already reads the pair that way; restoring `loom:curated` over
    /// an unfinished curation is what left both labels on the issue.
    fn of(labels: &[String]) -> Self {
        if has_label(labels, "loom:triage") {
            Self::Triage
        } else {
            Self::Curated
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Triage => "loom:triage",
            Self::Curated => "loom:curated",
        }
    }
}

/// One unpark's label edit: the single source of the `gh` argv
/// ([`Self::release_args`]), the comment's transition sentence and the label journal
/// ([`Self::added`], [`Self::removed`]), so each states what the others do.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
struct UnparkEdit {
    destination: Destination,
    /// The issue carries `loom:curated` today.
    had_curated: bool,
    /// A finished split tracker also loses the `loom:issue` it carries
    /// (#17222): the children carry the code, so the tracker must not stay
    /// dispatchable.
    drop_issue: bool,
}

impl UnparkEdit {
    /// The edit an eligible unpark makes on an issue carrying `labels`.
    fn new(labels: &[String], drop_issue: bool) -> Self {
        Self {
            destination: Destination::of(labels),
            had_curated: has_label(labels, "loom:curated"),
            drop_issue,
        }
    }

    /// The labels the edit adds: `loom:curated` only where the destination is
    /// the curated one and the label is missing.
    fn added(&self) -> Vec<&'static str> {
        if self.curated_flag() == Some("--add-label") {
            vec!["loom:curated"]
        } else {
            Vec::new()
        }
    }

    fn curated_flag(&self) -> Option<&'static str> {
        match (self.destination, self.had_curated) {
            (Destination::Curated, false) => Some("--add-label"),
            (Destination::Triage, true) => Some("--remove-label"),
            _ => None,
        }
    }

    /// The labels the edit removes: `loom:blocked` always; a
    /// finished split tracker's `loom:issue`; and, on the triage destination,
    /// a `loom:curated` that would otherwise record a curation that never
    /// finished. Each is asked only where the label is present: removing an
    /// absent one can fail (#11795).
    fn removed(&self) -> Vec<&'static str> {
        let mut removed = vec!["loom:blocked"];
        if self.drop_issue {
            removed.push("loom:issue");
        }
        if self.curated_flag() == Some("--remove-label") {
            removed.push("loom:curated");
        }
        removed
    }

    /// Release the hold after confirming the stage. A finished split
    /// tracker's queue label comes off in the same edit.
    fn release_args<'a>(&self, number: &'a str) -> Vec<&'a str> {
        let mut args = vec!["issue", "edit", number, "--remove-label", "loom:blocked"];
        if self.drop_issue {
            args.extend(["--remove-label", "loom:issue"]);
        }
        args
    }

    fn confirms_stage(&self, labels: &[String]) -> bool {
        has_label(labels, "loom:triage") == (self.destination == Destination::Triage)
            && has_label(labels, "loom:curated") == (self.destination == Destination::Curated)
    }

    fn confirmed(&self, labels: &[String]) -> bool {
        self.confirms_stage(labels) && self.removed().iter().all(|label| !has_label(labels, label))
    }

    /// The stage label showing the issue has moved past the one this edit
    /// settled it on (#17728): after a return to Curator, a finished curation
    /// or a promotion; after a finished split tracker's release, the queue
    /// label coming back. A mismatch alone is not progress. A release whose
    /// result is unknown leaves no stage label, an unfinished curation pass
    /// leaves both, and a send-back or a hold moves the issue sideways.
    fn superseded_by(&self, labels: &[String]) -> Option<&'static str> {
        let later: &[&'static str] = match self.destination {
            Destination::Triage if !has_label(labels, "loom:triage") => {
                &["loom:curated", "loom:issue"]
            }
            Destination::Curated if self.drop_issue => &["loom:issue"],
            _ => &[],
        };
        later.iter().copied().find(|label| has_label(labels, label))
    }
}

fn read_issue(number: i64, repo: &str, root: &Path) -> Result<RestIssue> {
    let endpoint = format!("repos/{repo}/issues/{number}");
    let CmdOutcome::Ran(out) = gh_read("notify.issue", &["api", &endpoint], root, false) else {
        anyhow::bail!("issue read unavailable");
    };
    anyhow::ensure!(out.status.success(), "issue read exited {}", out.status);
    let issue: RestIssue = serde_json::from_slice(&out.stdout)?;
    anyhow::ensure!(
        i64::from(issue.number) == number
            && !issue.is_pull_request
            && matches!(issue.state.as_str(), "open" | "closed"),
        "expected issue #{number}"
    );
    Ok(issue)
}

/// Revalidate the discovery evidence under the lock before authorizing an edit.
/// A changed park, thread citation or blocker needs a new discovery pass so
/// the release, notice and reported reasons all describe the same evidence.
fn unpark_local(repo: &str, d: &Dispatch<'_>, resweep: bool) -> Result<Option<UnparkEdit>> {
    let store = d
        .writer
        .pending
        .as_ref()
        .context("no state directory for pending unpark notices")?;
    let _lock = store.lock()?;
    let root = d.writer.root;
    let read_park = || -> Result<RestIssue> {
        let issue = read_issue(d.number, repo, root).context("unpark deferred")?;
        anyhow::ensure!(
            issue.state == "open"
                && issue.body.as_deref() == Some(d.body)
                && has_label(&issue.labels, "loom:blocked")
                && !unpark_protected(&issue.labels),
            "unpark deferred: the park or its eligibility changed"
        );
        Ok(issue)
    };
    let fleet = crate::forge_identity::FleetLogins::for_root(root);
    let mut forge = batch::GhStaleBlockedForge::new(root, Some(repo));
    let mut refresh_blockers = || -> Result<Input> {
        let (input, evidence) = batch::recheck_issue_blockers(&mut forge, &fleet, read_park()?)
            .context("unpark deferred")?;
        anyhow::ensure!(
            unpark_eligible(d.kind, &input.labels, &input.body, &evidence)
                && classify(&evidence) == classify(d.evidence)
                && (resweep || !d.cited.iter().any(|n| notify::has_marker(&input, *n))),
            "unpark deferred: blocker evidence or notification markers changed"
        );
        Ok(input)
    };
    let live_labels = |input: &Input| -> Result<Vec<String>> {
        let issue = read_park()?;
        anyhow::ensure!(
            issue
                .comments
                .is_none_or(|n| n as usize == input.comments.len())
                && has_label(&issue.labels, "loom:issue") == has_label(&input.labels, "loom:issue")
                && has_label(&issue.labels, EPIC_PHASE_LABEL) == input.is_epic_phase(),
            "unpark deferred: issue labels or comment count changed after reading the evidence"
        );
        Ok(issue.labels)
    };
    let mut input = refresh_blockers()?;
    let stage_edit = UnparkEdit::new(&live_labels(&input)?, false);
    let number = d.number.to_string();
    if let Some(flag) = stage_edit.curated_flag() {
        // Keep the hold while changing the stage. This covers both a failed
        // addition and triage disappearing while the redundant label is removed.
        let args = ["issue", "edit", &number, flag, "loom:curated"];
        if !write(d.number, repo, root, "notify.unpark", &args) {
            return Ok(None);
        }
        // An edited comment or reopened blocker need not change the dependent's
        // labels, body or comment count. Rebuild the release evidence after
        // the stage write even when those fields are unchanged.
        input = refresh_blockers()?;
    }
    // A child can still reopen between this read and the release: the notice
    // reads the children again after the write (#17729).
    let split_children = finished_split_children(root, Some(repo), d.number, &input.labels)
        .context("unpark deferred")?;
    anyhow::ensure!(
        stage_edit.confirms_stage(&live_labels(&input)?),
        "unpark deferred: labels changed while settling the stage"
    );
    let edit = UnparkEdit {
        drop_issue: !split_children.is_empty(),
        ..stage_edit
    };
    let split = if edit.drop_issue {
        Split::AllClosed(&split_children)
    } else {
        Split::Untouched
    };
    let comment = comment_body_for(d.kind, d.cited, d.reasons, Some(&edit), resweep, split);
    let reopened = edit.drop_issue.then(|| {
        comment_body_for(d.kind, d.cited, d.reasons, Some(&edit), resweep, Split::Reopened)
    });
    let notice = pending::Notice::new(d.cited, edit, d.body, comment, reopened);
    store
        .save(d.number, &notice)
        .context("cannot persist the unpark notice before release")?;
    if !write(d.number, repo, d.writer.root, "notify.unpark", &edit.release_args(&number)) {
        // A timeout can lose the response to an applied write. Only fall back
        // to a comment-only advisory when the issue is positively still held.
        let issue =
            read_issue(d.number, repo, d.writer.root).context("unpark release unconfirmed")?;
        if has_label(&issue.labels, "loom:blocked") {
            store.retire(d.number)?;
            return Ok(None);
        }
        anyhow::bail!("unpark release unconfirmed; retained for retry");
    }
    notice.deliver(store, repo, d.number, d.writer.root, pending::Delivery::New)?;
    Ok(Some(edit))
}

/// Stdout: what was notified (or nothing). Stderr: what could not be read or
/// posted — reported as unknown, never folded into "nothing to notify".
fn report(
    notified: &[Notified],
    closed: &[i64],
    unread: &[String],
    dry_run: bool,
    quiet: bool,
    resweep: bool,
) {
    let refs: Vec<String> = closed.iter().map(|n| format!("#{n}")).collect();
    let refs = refs.join(", ");
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    if notified.is_empty() && !quiet {
        let _ = if resweep {
            writeln!(
                out,
                "[notify-cleared-blockers] resweep: no open loom:blocked issue is eligible to unpark."
            )
        } else {
            writeln!(
                out,
                "[notify-cleared-blockers] no open loom:blocked artifact newly cleared by {refs}."
            )
        };
    }
    for n in notified {
        let verb = match (dry_run, n.posted) {
            (true, _) if resweep && n.unparked.is_some() => "would unpark",
            (true, _) => "would notify",
            (false, true) => "notified",
            (false, false) => "FAILED to notify",
        };
        let cited: Vec<String> = n.cited.iter().map(|c| format!("#{c}")).collect();
        let unpark = match (&n.unparked, dry_run) {
            (None, _) => String::new(),
            (Some(Unparked::To(stage)), true) => format!(", would unpark to {}", stage.label()),
            (Some(Unparked::To(stage)), false) => format!(", unparked to {}", stage.label()),
            (Some(Unparked::UnknownDestination), _) => ", unparked".into(),
        };
        let line = format!(
            "[notify-cleared-blockers] {verb} {} #{} (cites {}{unpark})",
            n.kind.label(),
            n.number,
            cited.join(", ")
        );
        if !dry_run && !n.posted {
            let _ = match &n.why {
                Some(why) => writeln!(err, "{line} ({why})"),
                None => writeln!(err, "{line}"),
            };
        } else {
            let _ = writeln!(out, "{line}");
            for r in &n.reasons {
                let _ = writeln!(out, "    - {r}");
            }
        }
    }
    for u in unread {
        let _ = writeln!(err, "[notify-cleared-blockers] not evaluated (unknown, not clear): {u}");
    }
}

#[cfg(test)]
mod tests;
