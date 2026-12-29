//! The kept-set gate's forge reads and writes (#17672), and [`enforce`], the
//! one entry both merge routes call.

use std::cell::Cell;
use std::path::Path;

use serde_json::Value;

use super::{Basis, Decision, Evaluation, Held, Pull, Source};
use crate::champion_hold::standing_auth;
use crate::fleet_sync::workspace_resync::{waiver, waiver_gh};
use crate::forge_grant_widening::{self, Verdict as Grants};
use crate::forge_merge_queue::forge::KeptSetStop;
use crate::forge_pr_diff::{self, FileEntry, ListError};
use crate::merge_pr::hold_release::{self, Lineage};
use crate::operator_decision::cli::GhForge;
use crate::park_record::apply::{self as park, ParkForge};

/// The `forge_call_stats` operation label of the gate's own reads.
const OP: &str = "merge_pr.kept_set";

/// Pages of a Gitea file list read before it counts as truncated.
const GITEA_MAX_PAGES: u32 = 100;

/// One PR on the configured forge.
pub(crate) struct Forge<'a> {
    pub gh: &'a str,
    /// The checkout whose config, comment trust and clone the reads use.
    pub root: &'a Path,
    pub nwo: &'a str,
    pub pr: u32,
    comment_count: Cell<Option<usize>>,
}

impl<'a> Forge<'a> {
    pub(crate) fn new(gh: &'a str, root: &'a Path, nwo: &'a str, pr: u32) -> Self {
        Self {
            gh,
            root,
            nwo,
            pr,
            comment_count: Cell::new(None),
        }
    }

    fn gitea(&self) -> bool {
        crate::gitea_read::on_gitea(self.root)
    }

    fn get(&self, path: &str) -> Result<Value, String> {
        if self.gitea() {
            let (status, v) = crate::gitea_read::read(self.root, path)?;
            return (status == 200)
                .then_some(v)
                .ok_or_else(|| format!("`{path}` answered HTTP {status}"));
        }
        let body = crate::verdict_equivalence::gh_api_checked(
            OP,
            Path::new(self.gh),
            Some(self.root),
            path,
        )?;
        serde_json::from_slice(&body).map_err(|e| format!("`{path}` did not parse: {e}"))
    }

    /// Every check at `head` is green, and there is at least one. The queue's
    /// own authorization status is issued after this answer, so it is left out.
    fn ci_green(&self, head: &str) -> Result<bool, String> {
        use crate::merge_pr::checks_failure::required::{context_state, parse_statuses, State};
        let runs = crate::merge_pr::stale_checks::fetch::fetch_check_runs(self.gh, self.nwo, head)?;
        let statuses = parse_statuses(
            &self.get(&format!("repos/{}/commits/{head}/status?per_page=100", self.nwo))?,
        )?;
        let own = crate::forge_merge_queue::authz::REQUIRED_CHECK_CONTEXT;
        let names: std::collections::BTreeSet<&str> = runs
            .iter()
            .map(|r| r.name.as_str())
            .chain(statuses.iter().map(|s| s.context.as_str()))
            .filter(|n| *n != own)
            .collect();
        Ok(!names.is_empty()
            && names
                .iter()
                .all(|n| context_state(n, &runs, &statuses) == State::Green))
    }

    /// The PR's trusted comment bodies.
    pub(crate) fn bodies(&self) -> Result<Vec<String>, String> {
        Ok(crate::comment_trust::records::bodies(&self.comments()?))
    }

    /// Whether `blocker` is still open. One that cannot be read counts as open.
    pub(crate) fn is_open(&self, blocker: &crate::park_record::BlockerRef) -> bool {
        GhForge::new(self.root.to_path_buf(), Some(self.nwo.to_string()))
            .state(blocker.repo.as_deref(), blocker.number)
            .map_or(true, |s| s.eq_ignore_ascii_case("open"))
    }
}

impl Source for Forge<'_> {
    fn pull(&self) -> Result<Pull, String> {
        let v = self.get(&format!("repos/{}/pulls/{}", self.nwo, self.pr))?;
        self.comment_count.set(
            v.get("comments")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok()),
        );
        Pull::from_rest(&v).ok_or_else(|| "the pull request object is incomplete".into())
    }

    fn files(&self) -> Result<Vec<FileEntry>, ListError> {
        if self.gitea() {
            return gitea_files(|page| {
                let path =
                    format!("repos/{}/pulls/{}/files?limit=50&page={page}", self.nwo, self.pr);
                crate::gitea_read::read_page(self.root, &path)
            });
        }
        forge_pr_diff::list_files(|page| {
            forge_pr_diff::gh_fetch_page(OP, Path::new(self.gh), self.nwo, self.pr, page)
        })
    }

    fn comments(&self) -> Result<Vec<Value>, String> {
        let row = std::cell::OnceCell::new();
        crate::cli::forge_verdict_cmd::read_trusted_comments(
            self.nwo,
            u64::from(self.pr),
            self.root,
            self.comment_count.get(),
            || {
                row.get_or_init(|| {
                    self.get(&format!("repos/{}/issues/{}", self.nwo, self.pr))
                        .ok()
                })
                .as_ref()
            },
        )
        .ok_or_else(|| "the comment listing is unreadable or incomplete".into())
    }

    fn is_operator(&self, comment: &Value) -> bool {
        crate::comment_trust::TrustPolicy::for_root(self.root).is_operator_json(comment)
    }

    fn lineage(&self, recorded: &str, pull: &Pull) -> Lineage {
        hold_release::lineage_at_base(self.root, self.pr, recorded, &pull.head, &pull.base_sha)
    }

    fn resync(&self, head: &str) -> Option<String> {
        // The waiver reads through GitHub, where a mirror of the same name can
        // share the head and differ in base and files.
        if self.gitea() {
            return None;
        }
        let src = waiver_gh::Gh::new(self.root, self.nwo);
        // The strict proof also admits the files a release retires; Champion's
        // non-strict one leaves files outside the kept set to the Judge.
        match waiver::evaluate(&src, self.pr) {
            waiver::Verdict::NotEligible(why) if why == waiver::NOT_A_RESYNC => None,
            waiver::Verdict::NotEligible(_) => {
                eligible(waiver::evaluate_strict(&src, self.pr), head)
            }
            v @ waiver::Verdict::Eligible { .. } => eligible(v, head),
        }
    }

    fn migrations(&self, pull: &Pull, files: &[FileEntry]) -> Option<String> {
        // Its content and check reads are GitHub's, as above.
        if self.gitea() {
            return None;
        }
        let classes = standing_auth::resolved(self.root)?;
        super::additive_class(
            &classes,
            pull,
            files,
            &|f| forge_pr_diff::read_at(OP, Path::new(self.gh), self.nwo, f, &pull.head),
            &|| self.ci_green(&pull.head).unwrap_or(false),
        )
    }

    fn grants(&self, head: &str) -> Grants {
        if self.gitea() {
            return Grants::Unreadable("permission changes are not read on Gitea".into());
        }
        let args = forge_grant_widening::Args {
            pr: self.pr,
            repo: Some(self.nwo.to_string()),
            head: Some(head.to_string()),
        };
        forge_grant_widening::run(Path::new(self.gh), self.nwo, &args)
    }
}

/// Gitea's file list. A server caps a page below what is asked (`limit`, 30 by
/// default), so a short page does not end the list; only an empty one does.
fn gitea_files(
    mut fetch_page: impl FnMut(u32) -> Result<Value, String>,
) -> Result<Vec<FileEntry>, ListError> {
    let mut all = Vec::new();
    for page in 1..=GITEA_MAX_PAGES {
        let rows = fetch_page(page).map_err(ListError::Fetch)?;
        let rows: Vec<FileEntry> = serde_json::from_value(rows)
            .map_err(|e| ListError::Fetch(format!("page {page} did not parse: {e}")))?;
        if rows.is_empty() {
            return Ok(all);
        }
        all.extend(rows);
    }
    Err(ListError::Truncated)
}

fn eligible(v: waiver::Verdict, head: &str) -> Option<String> {
    match v {
        waiver::Verdict::Eligible { tag, head: at, .. } if at.eq_ignore_ascii_case(head) => {
            Some(tag)
        }
        _ => None,
    }
}

/// The writes a refusal or an admission makes.
pub(crate) trait Sink {
    fn comment(&self, body: &str) -> Result<(), String>;
    /// Put the park record for `reason` in the PR body, then `loom:blocked`.
    fn park(&self, reason: &str, at: &str) -> Result<(), String>;
    fn unblock(&self) -> Result<(), String>;
}

impl Sink for Forge<'_> {
    fn comment(&self, body: &str) -> Result<(), String> {
        if !crate::write_scope::gate_repo_with(
            self.root,
            self.nwo,
            Path::new(self.gh),
            "kept-set gate (#17672)",
        ) {
            return Err("this credential may not write to the repository".into());
        }
        crate::forge_comment::post_comment(self.gh, Some(self.root), self.nwo, self.pr, true, body)
            .map(|_| ())
    }

    fn park(&self, reason: &str, at: &str) -> Result<(), String> {
        if self.gitea() {
            return Err("labels are not written on Gitea".into());
        }
        let number = u64::from(self.pr);
        let mut forge = self.writer();
        let state = ParkForge::view(&mut forge, number)?;
        if crate::work_finder::is_blocked_hold(&state.labels) {
            return Err("the PR was parked before the protected-file hold could be recorded".into());
        }
        if let Some(body) = super::parked_body(&state.body, reason, true, at) {
            ParkForge::set_body(&mut forge, number, &body)?;
        }
        // The record is in place, so this adds the label and journals the hold.
        let req = park::ApplyRequest {
            number,
            repo: Some(self.nwo.to_string()),
            reason: Some(reason.to_string()),
            by: Some(crate::champion_hold::HOLD_BY.to_string()),
            at: at.to_string(),
            is_pr: true,
            ..Default::default()
        };
        let mut err = Vec::new();
        match park::apply(&mut forge, &req, &mut std::io::sink(), &mut err) {
            park::exit::OK => Ok(()),
            _ => Err(String::from_utf8_lossy(&err).trim().to_string()),
        }
    }

    fn unblock(&self) -> Result<(), String> {
        self.writer()
            .remove_label(u64::from(self.pr), park::BLOCKED_LABEL)
    }
}

impl Forge<'_> {
    fn writer(&self) -> GhForge {
        GhForge::new(self.root.to_path_buf(), Some(self.nwo.to_string()))
            .with_call_site("merge_pr.kept_set")
    }
}

/// What the merge routes act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Merge at the asked head, ending the gate's hold if it still stands.
    Admitted {
        basis: Basis,
        base_ref: String,
        base_sha: String,
        cleanup: super::HoldCleanup,
        /// `loom:blocked` was on the PR when this was decided.
        blocked: bool,
    },
    /// Refused. `recorded` says whether the hold stands on the PR.
    Held {
        held: Held,
        recorded: Result<(), String>,
    },
    Unreadable(String),
    HeadMoved(String),
}

impl Outcome {
    /// Prepare a queue handoff. Keep the hold notice standing until the label
    /// is gone, so a retry can finish whichever write failed.
    pub(crate) fn queue_decision(
        self,
        sink: &dyn Sink,
        pr: u32,
        head: &str,
    ) -> Result<String, KeptSetStop> {
        use super::HoldCleanup;

        let (basis, cleanup) = match self {
            Self::Admitted { basis, cleanup, .. } => (basis, cleanup),
            Self::Held {
                recorded: Ok(()), ..
            } => return Err(KeptSetStop::Held(self.refusal(pr))),
            Self::Held {
                recorded: Err(why), ..
            } => {
                return Err(KeptSetStop::Unavailable(format!(
                    "the protected-file hold could not be recorded: {why}"
                )))
            }
            Self::Unreadable(why) => return Err(KeptSetStop::Unavailable(why)),
            Self::HeadMoved(now) => return Err(KeptSetStop::HeadMoved(now)),
        };
        let cannot_end = |e| {
            KeptSetStop::Unavailable(format!("the protected-file hold could not be ended: {e}"))
        };
        if cleanup == HoldCleanup::UnblockAndClear {
            sink.unblock().map_err(cannot_end)?;
        }
        if cleanup != HoldCleanup::None {
            sink.comment(&super::cleared_comment(&basis, head))
                .map_err(cannot_end)?;
        }
        Ok(super::decision_comment(&basis, head, false, true))
    }

    /// For a caller that already let the gate's own `loom:blocked` past its
    /// label guards: refuse when the block on the PR now has another owner.
    pub(crate) fn still_own_hold(self) -> Self {
        match self {
            Self::Admitted {
                cleanup,
                blocked: true,
                ..
            } if cleanup != super::HoldCleanup::UnblockAndClear => Self::Held {
                held: Held {
                    wait: super::Wait::Operator,
                    files: Vec::new(),
                    why: "`loom:blocked` is no longer only the protected-file hold".into(),
                },
                recorded: Ok(()),
            },
            other => other,
        }
    }

    /// One line for a refusal; empty for an admission.
    pub(crate) fn refusal(&self, pr: u32) -> String {
        match self {
            Outcome::Admitted { .. } => String::new(),
            Outcome::Held { held, recorded } => {
                // merge-pr.sh matches this text to re-queue an unrecorded hold.
                let hold = match recorded {
                    Ok(()) => String::new(),
                    Err(why) => format!(" The hold could not be recorded on the PR: {why}."),
                };
                if held.files.is_empty() && held.wait == super::Wait::Operator {
                    return format!(
                        "Merge held: PR #{pr} is not merged because {}.{hold}",
                        held.why
                    );
                }
                let files = if held.files.is_empty() {
                    "its file list was truncated by the forge".to_string()
                } else {
                    format!("it changes protected files ({})", super::listed(&held.files))
                };
                format!(
                    "Merge held: PR #{pr} is not merged because {files} and {}.{hold} An operator \
                     can release it with `./.loom/scripts/merge-pr.sh {pr} --release-hold`. See \
                     .loom/docs/kept-set-gate.md.",
                    held.why
                )
            }
            Outcome::Unreadable(why) => format!(
                "Merge held: PR #{pr}'s protected-file check could not be completed: {why}. \
                 Nothing was written; retry later."
            ),
            Outcome::HeadMoved(now) => {
                format!("PR #{pr}'s head is now {now}, not the one this merge was asked for.")
            }
        }
    }
}

/// Decide at `head` and, on a refusal, record the hold through `sink` (`None`
/// writes nothing). `auth` is the standing-authorization digest a hold
/// records; `open` whether a blocker is still open.
pub(crate) fn enforce(
    src: &dyn Source,
    sink: Option<&dyn Sink>,
    head: &str,
    auth: &str,
    at: &str,
    open: &dyn Fn(&crate::park_record::BlockerRef) -> bool,
) -> Outcome {
    let Evaluation {
        decision,
        pull,
        bodies,
    } = super::evaluate(src, head);
    match (decision, pull) {
        (Decision::HeadMoved(now), _) => Outcome::HeadMoved(now),
        (Decision::Unreadable(why), _) => Outcome::Unreadable(why),
        (_, None) => Outcome::Unreadable("the PR was not read".into()),
        (Decision::Admit(basis), Some(pull)) => {
            if !crate::work_finder::is_blocked_hold(&pull.labels)
                && !pull
                    .body
                    .contains(crate::champion_hold::MERGE_RISK_HOLD_REASON)
            {
                return Outcome::Admitted {
                    basis,
                    cleanup: super::HoldCleanup::None,
                    blocked: false,
                    base_ref: pull.base_ref,
                    base_sha: pull.base_sha,
                };
            }
            let bodies = match bodies.map_or_else(
                || {
                    src.comments()
                        .map(|c| crate::comment_trust::records::bodies(&c))
                },
                Ok,
            ) {
                Ok(b) => b,
                Err(why) => return Outcome::Unreadable(why),
            };
            Outcome::Admitted {
                basis,
                cleanup: super::hold_cleanup(&pull, &bodies, at, open),
                blocked: crate::work_finder::is_blocked_hold(&pull.labels),
                base_ref: pull.base_ref,
                base_sha: pull.base_sha,
            }
        }
        (Decision::Hold(held), Some(pull)) => {
            let recorded = match sink {
                None => Ok(()),
                Some(sink) => {
                    record_hold(sink, &pull, &bodies.unwrap_or_default(), &held, auth, at)
                }
            };
            Outcome::Held { held, recorded }
        }
    }
}

/// Write what the hold still lacks. The comment goes first: `loom:blocked`
/// without its marker would read as another actor's park.
fn record_hold(
    sink: &dyn Sink,
    pull: &Pull,
    bodies: &[String],
    held: &Held,
    auth: &str,
    at: &str,
) -> Result<(), String> {
    let plan = super::plan_hold(pull, bodies, held, auth, at)
        .ok_or("the PR is not an approved PR free of other holds")?;
    if let Some(body) = &plan.comment {
        sink.comment(body)?;
    }
    if plan.park {
        sink.park(plan.reason, at)?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod gitea_tests {
    use super::*;

    #[test]
    fn a_page_shorter_than_asked_does_not_end_the_list() {
        let row = |n: &str| serde_json::json!({"filename": n});
        let list = gitea_files(|page| {
            Ok(Value::Array(match page {
                1 => (0..30).map(|i| row(&format!("f{i}"))).collect(),
                2 => vec![serde_json::json!({
                    "filename": "new", "previous_filename": ".loom/hooks/guard-destructive.sh",
                })],
                _ => Vec::new(),
            }))
        })
        .unwrap();
        assert_eq!(list.len(), 31);
        assert_eq!(super::super::kept_files(&list), [".loom/hooks/guard-destructive.sh"]);
    }
}
