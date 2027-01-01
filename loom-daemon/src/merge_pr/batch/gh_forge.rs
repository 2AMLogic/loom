//! The GitHub and git side of the batch lifecycle (#17954):
//! [`publish::Forge`](super::publish::Forge) over `gh` and the checkout's
//! remote, and the fresh reads behind the §3 route.
//!
//! Reads go through the `gh` facade like every other daemon read. Writes are
//! refused unless the repository is in this host's write scope (#9548). The
//! candidate branch is only ever created if absent and deleted if unmoved
//! ([`Remote`]).

use std::cell::OnceCell;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::config::Rules;
use super::eligibility::{
    before_handoff, ChangedFile, CheckFacts, Comment, Criteria, FileFacts, PrFacts, PullFacts,
};
use super::publish::{Candidate, CandidateState, Forge};
use super::remote::{check_target, Claim, Remote};
use super::{candidate_branch, ledger, live_criteria, Member, MAX_MEMBERS_CEILING};
use crate::cli::pr_lease;
use crate::cmd_out::{run_command, CmdOutcome};
use crate::comment_trust::{parse_listing, TrustPolicy};
use crate::gh_invocation::{AccessIntent, GhInvocation, GhTarget, Operation};
use crate::merge_group_ci::eligibility::{self as queue_rules, Prereq};
use crate::merge_pr::checks_failure::required;

/// Bound on one `gh` call.
const TIMEOUT: Duration = Duration::from_secs(120);

/// The name of the remote the candidate branch lives on.
const REMOTE: &str = "origin";

/// [`Forge`] for one GitHub repository and its checkout.
pub struct GhForge {
    gh: PathBuf,
    git_bin: String,
    root: PathBuf,
    nwo: String,
    host: String,
    default_branch: String,
    /// `champion.mergeMode` is `queue`: whether a PR is queued must be read.
    queue_mode: bool,
    policy: TrustPolicy,
    writable: OnceCell<Result<(), String>>,
    target: OnceCell<Result<(), String>>,
}

fn labels_of(v: &Value) -> Option<Vec<String>> {
    v.get("labels")
        .and_then(Value::as_array)?
        .iter()
        .map(|l| l.get("name")?.as_str().map(str::to_string))
        .collect()
}

fn time(v: &Value, pointer: &str) -> Option<DateTime<Utc>> {
    let raw = v.pointer(pointer).and_then(Value::as_str)?;
    Some(DateTime::parse_from_rfc3339(raw).ok()?.with_timezone(&Utc))
}

impl GhForge {
    #[must_use]
    pub fn new(
        gh: &Path,
        git_bin: &str,
        root: &Path,
        nwo: &str,
        host: &str,
        default_branch: &str,
        queue_mode: bool,
    ) -> Self {
        Self {
            gh: gh.to_path_buf(),
            git_bin: git_bin.to_string(),
            root: root.to_path_buf(),
            nwo: nwo.to_string(),
            host: host.to_string(),
            default_branch: default_branch.to_string(),
            queue_mode,
            policy: TrustPolicy::for_root(root),
            writable: OnceCell::new(),
            target: OnceCell::new(),
        }
    }

    fn branch(&self) -> String {
        candidate_branch(&self.default_branch)
    }

    fn remote(&self) -> Remote<'_> {
        Remote {
            git_bin: &self.git_bin,
            root: &self.root,
            name: REMOTE,
        }
    }

    /// The checkout's remote, for fetch and for push, is the repository every
    /// `gh` read here is about. Asked before anything is read from the remote
    /// and again by every write.
    ///
    /// # Errors
    ///
    /// It is another repository, or cannot be told.
    pub fn verify_target(&self) -> Result<(), String> {
        self.target
            .get_or_init(|| {
                self.remote()
                    .urls()
                    .and_then(|urls| check_target(&urls, &self.host, &self.nwo))
            })
            .clone()
    }

    /// Every write, by `gh` or by push, asks this first.
    fn gate(&self) -> Result<(), String> {
        self.verify_target()?;
        self.writable
            .get_or_init(|| {
                let what = "merge-pr batch-publish";
                if crate::write_scope::gate_repo_with(&self.root, &self.nwo, &self.gh, what) {
                    Ok(())
                } else {
                    Err(format!("{} is not in this host's write scope (#9548)", self.nwo))
                }
            })
            .clone()
    }

    fn gh(&self, op: &'static str, intent: AccessIntent, args: &[&str]) -> Result<Vec<u8>, String> {
        if matches!(intent, AccessIntent::Write) {
            self.gate()?;
        }
        let target = GhTarget::repo(&self.nwo).unwrap_or(GhTarget::None);
        let outcome = GhInvocation::new(Operation::new(op), intent, target, TIMEOUT)
            .program(&self.gh)
            .args(args)
            .current_dir(&self.root)
            .run();
        match outcome {
            CmdOutcome::Ran(out) if out.status.success() => Ok(out.stdout),
            CmdOutcome::Ran(out) => {
                Err(format!("{op}: {}", String::from_utf8_lossy(&out.stderr).trim()))
            }
            CmdOutcome::Unavailable(u) => Err(format!("{op}: {u}")),
        }
    }

    fn read(&self, op: &'static str, path: &str) -> Result<Vec<u8>, String> {
        self.gh(op, AccessIntent::Read, &["api", path])
    }

    fn listing(&self, op: &'static str, path: &str) -> Result<Vec<Value>, String> {
        let out = self.gh(op, AccessIntent::Read, &["api", path, "--paginate"])?;
        parse_listing(&out).ok_or_else(|| format!("{op}: the listing is unreadable"))
    }

    fn candidate(&self, v: &Value) -> Result<Candidate, String> {
        let text = |p: &str| v.pointer(p).and_then(Value::as_str);
        let number = v
            .get("number")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or("a candidate PR has no number")?;
        let state = match (text("/merged_at").is_some(), text("/state")) {
            (true, _) => CandidateState::Merged,
            (false, Some("open")) => CandidateState::Open,
            (false, Some("closed")) => CandidateState::Closed,
            (false, other) => return Err(format!("candidate #{number} is in state {other:?}")),
        };
        Ok(Candidate {
            number,
            state,
            head: text("/head/sha")
                .ok_or_else(|| format!("candidate #{number} has no head"))?
                .to_string(),
            trusted: self.policy.trusts_json(v),
            same_repository: text("/head/repo/full_name")
                .is_some_and(|r| r.eq_ignore_ascii_case(&self.nwo)),
            base_ref: text("/base/ref").unwrap_or_default().to_string(),
            labels: labels_of(v)
                .ok_or_else(|| format!("candidate #{number} has unreadable labels"))?,
            body: text("/body").unwrap_or_default().to_string(),
            created_at: time(v, "/created_at"),
            closed_at: time(v, "/closed_at"),
        })
    }

    /// Whether `pr` is in the merge queue. Only read where a queue exists.
    fn queued(&self, pr: u32) -> Option<bool> {
        if !self.queue_mode {
            return Some(false);
        }
        let (owner, name) = self.nwo.split_once('/')?;
        let query = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,\
                     name:$name){pullRequest(number:$number){isInMergeQueue}}}";
        let out = self
            .gh(
                "merge_batch.queued",
                AccessIntent::Read,
                &[
                    "api",
                    "graphql",
                    "-f",
                    &format!("query={query}"),
                    "-F",
                    &format!("owner={owner}"),
                    "-F",
                    &format!("name={name}"),
                    "-F",
                    &format!("number={pr}"),
                ],
            )
            .ok()?;
        serde_json::from_slice::<Value>(&out)
            .ok()?
            .pointer("/data/repository/pullRequest/isInMergeQueue")?
            .as_bool()
    }

    fn pull(&self, pr: u32, v: &Value) -> Option<PullFacts> {
        let text = |p: &str| v.pointer(p).and_then(Value::as_str);
        let base_ref = text("/base/ref")?.to_string();
        Some(PullFacts {
            open: text("/state")? == "open",
            draft: v.get("draft")?.as_bool()?,
            head: text("/head/sha")?.to_string(),
            head_ref: text("/head/ref")?.to_string(),
            same_repository: text("/head/repo/full_name")
                .zip(text("/base/repo/full_name"))
                .is_some_and(|(head, base)| head.eq_ignore_ascii_case(base)),
            queued: self.queued(pr),
            stacked: Some(base_ref != self.default_branch),
            base_ref,
            labels: labels_of(v)?,
            body: text("/body").unwrap_or_default().to_string(),
        })
    }

    /// The PR's comment objects, whoever wrote them.
    fn thread(&self, pr: u32) -> Option<Vec<Value>> {
        let path = format!("repos/{}/issues/{pr}/comments?per_page=100", self.nwo);
        self.listing("merge_batch.comments", &path).ok()
    }

    /// Whether another Champion step holds the PR's live merge claim. The
    /// claim is a comment, so it comes from the thread already read.
    fn merge_claimed(&self, thread: &[Value]) -> Option<bool> {
        let trusted: Vec<Value> = thread
            .iter()
            .filter(|c| self.policy.trusts_json(c))
            .cloned()
            .collect();
        pr_lease::champion_claimed_elsewhere(&trusted)
    }

    /// One `champion-hold` verb's line, from this same binary. `None`: it
    /// failed, and a failed evaluation is no answer.
    fn champion_hold(&self, verb: &str, pr: u32) -> Option<String> {
        let mut cmd = std::process::Command::new(std::env::current_exe().ok()?);
        cmd.current_dir(&self.root)
            .args([
                "champion-hold",
                verb,
                "--pr",
                &pr.to_string(),
                "--repo",
                &self.nwo,
            ])
            .stdin(std::process::Stdio::null());
        match run_command(cmd, TIMEOUT) {
            CmdOutcome::Ran(out) if out.status.success() => {
                Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
            }
            _ => None,
        }
    }

    /// Whether the protected-file gate would admit the PR at `head` (#17672).
    fn protected_files(&self, pr: u32, head: &str) -> Option<bool> {
        use crate::merge_pr::kept_set::{self, Decision};
        let gh = self.gh.to_string_lossy();
        let source = kept_set::forge::Forge::new(&gh, &self.root, &self.nwo, pr);
        match kept_set::evaluate(&source, head).decision {
            Decision::Admit(_) => Some(true),
            Decision::Hold(_) => Some(false),
            Decision::Unreadable(_) | Decision::HeadMoved(_) => None,
        }
    }

    /// Every criterion something other than a Champion's judgement answers.
    fn criteria(&self, pr: u32, head: &str, raw: Option<&Value>) -> Criteria {
        let answer = |verb: &str| self.champion_hold(verb, pr);
        Criteria {
            head: head.to_string(),
            // `null` is GitHub still computing it, which is not an answer.
            mergeable: raw
                .and_then(|v| v.get("mergeable"))
                .and_then(Value::as_bool),
            recency: answer("recency").and_then(|l| live_criteria::recency(&l, pr)),
            ratification: answer("ratification")
                .and_then(|l| live_criteria::ratification(&l, pr, head)),
            release_hold: answer("classify").and_then(|l| live_criteria::unheld(&l, pr)),
            protected_files: self.protected_files(pr, head),
            merge_risk: None,
            critical_files: None,
        }
    }

    fn comments(&self, thread: &[Value]) -> Option<Vec<Comment>> {
        thread
            .iter()
            .map(|c| {
                Some(Comment {
                    body: c.get("body")?.as_str().unwrap_or_default().to_string(),
                    trusted: self.policy.trusts_json(c),
                })
            })
            .collect()
    }

    fn files(&self, pr: u32, head: &str, changed_files: Option<usize>) -> Option<FileFacts> {
        let path = format!("repos/{}/pulls/{pr}/files?per_page=100", self.nwo);
        let all = self.listing("merge_batch.files", &path).ok()?;
        let files = all
            .iter()
            .map(|f| {
                Some(ChangedFile {
                    path: f.get("filename")?.as_str()?.to_string(),
                    previous_path: f
                        .get("previous_filename")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(FileFacts {
            head: head.to_string(),
            changed_files,
            files,
        })
    }

    fn checks(&self, head: &str) -> Option<CheckFacts> {
        let gh = self.gh.to_string_lossy();
        let (required, runs, statuses) =
            required::live_inputs_with(&gh, &self.nwo, &self.default_branch, head).ok()?;
        let required = if self.queue_mode {
            before_handoff(required, &runs, &statuses)
        } else {
            required
        };
        Some(CheckFacts {
            head: head.to_string(),
            required,
            runs,
            statuses,
        })
    }
}

impl Forge for GhForge {
    fn default_tip(&self) -> Result<String, String> {
        self.remote()
            .head(&self.default_branch)?
            .ok_or_else(|| format!("the remote has no `{}` branch", self.default_branch))
    }

    fn candidate_ref(&self) -> Result<Option<String>, String> {
        self.remote().head(&self.branch())
    }

    fn create_candidate_ref(&self, sha: &str) -> Result<Claim, String> {
        self.gate()?;
        self.remote().create(&self.branch(), sha)
    }

    fn delete_candidate_ref(&self, observed: &str) -> Result<bool, String> {
        self.gate()?;
        self.remote().delete(&self.branch(), observed)
    }

    fn candidates(&self) -> Result<Vec<Candidate>, String> {
        let owner = self.nwo.split('/').next().unwrap_or_default();
        // Newest first, and all of them: a rejected set stays out of batches
        // until its heads change, however many attempts ago that was.
        let path = format!(
            "repos/{}/pulls?state=all&head={owner}:{}&sort=created&direction=desc&per_page=100",
            self.nwo,
            self.branch()
        );
        self.listing("merge_batch.candidates", &path)?
            .iter()
            .map(|v| self.candidate(v))
            .collect()
    }

    fn open_candidate(&self, title: &str, body: &str) -> Result<u32, String> {
        // The body goes through a file: PR text belongs on a stream, never in
        // an argument vector.
        let mut file =
            tempfile::NamedTempFile::new().map_err(|e| format!("candidate body file: {e}"))?;
        file.write_all(body.as_bytes())
            .and_then(|()| file.flush())
            .map_err(|e| format!("candidate body file: {e}"))?;
        let branch = self.branch();
        let out = self.gh(
            "merge_batch.pr_create",
            AccessIntent::Write,
            &[
                "pr",
                "create",
                "--repo",
                &self.nwo,
                "--head",
                &branch,
                "--base",
                &self.default_branch,
                "--title",
                title,
                "--body-file",
                &file.path().to_string_lossy(),
                "--label",
                ledger::REVIEW_REQUESTED,
            ],
        )?;
        let stdout = String::from_utf8_lossy(&out);
        stdout
            .lines()
            .rev()
            .find(|l| l.starts_with("http"))
            .and_then(|url| url.trim().rsplit('/').next())
            .and_then(|n| n.parse::<u32>().ok())
            .ok_or_else(|| "gh pr create printed no PR URL".to_string())
    }

    fn close_candidate(&self, pr: u32) -> Result<(), String> {
        let n = pr.to_string();
        self.gh(
            "merge_batch.pr_close",
            AccessIntent::Write,
            &["pr", "close", &n, "--repo", &self.nwo],
        )
        .map(|_| ())
    }

    fn facts(&self, pr: u32) -> PrFacts {
        let raw = self
            .read("merge_batch.pull", &format!("repos/{}/pulls/{pr}", self.nwo))
            .ok()
            .and_then(|out| serde_json::from_slice::<Value>(&out).ok());
        let pull = raw.as_ref().and_then(|v| self.pull(pr, v));
        let head = pull.as_ref().map(|p| p.head.clone());
        let changed_files = raw
            .as_ref()
            .and_then(|v| v.get("changed_files"))
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok());
        let criteria = head
            .as_ref()
            .map(|head| self.criteria(pr, head, raw.as_ref()));
        // Read last, so a claim taken while the rest was being read is seen.
        let thread = self.thread(pr);
        PrFacts {
            number: pr,
            comments: thread.as_deref().and_then(|t| self.comments(t)),
            merge_claimed: thread.as_deref().and_then(|t| self.merge_claimed(t)),
            files: head.as_ref().and_then(|h| self.files(pr, h, changed_files)),
            checks: head.as_ref().and_then(|h| self.checks(h)),
            criteria,
            pull,
        }
    }

    fn with_merge_claim(
        &self,
        member: &Member,
        reserve: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<(), String> {
        self.gate()?;
        let gh = pr_lease::Gh {
            bin: self.gh.clone(),
            root: self.root.clone(),
            write_repo: Ok(self.nwo.clone()),
        };
        let pr = member.number;
        pr_lease::with_batch_reservation_lease(&gh, pr, &self.policy, || {
            // The previous owner may have merged or reserved it while we
            // were claiming. Do not write over a newer hold or a changed PR.
            let raw = self.read("merge_batch.pull", &format!("repos/{}/pulls/{pr}", self.nwo))?;
            let pull = serde_json::from_slice(&raw)
                .ok()
                .and_then(|v| self.pull(pr, &v))
                .ok_or_else(|| format!("could not re-read #{pr} under its merge lease"))?;
            if !pull.open
                || pull.head != member.head
                || pull.queued != Some(false)
                || !pull.labels.iter().any(|l| l == "loom:pr")
                || crate::merge_pr::labels::contradiction(&pull.labels.join("\n")).is_some()
            {
                return Err(format!("#{pr} changed while acquiring its merge lease"));
            }
            reserve()
        })
        .ok_or_else(|| format!("could not acquire #{pr}'s Champion merge lease"))?
    }

    fn fetch(&self, prs: &[u32]) -> Result<(), String> {
        let remote = self.remote();
        let mut refs = vec![format!("refs/heads/{}", self.default_branch)];
        refs.extend(prs.iter().map(|n| format!("refs/pull/{n}/head")));
        let fetched = remote.fetch(&refs);
        // The candidate branch may not exist, and that must not fail the rest.
        let _ = remote.fetch(&[format!("refs/heads/{}", self.branch())]);
        fetched
    }

    fn trusted_comments(&self, pr: u32) -> Result<Vec<String>, String> {
        Ok(self
            .thread(pr)
            .and_then(|thread| self.comments(&thread))
            .ok_or_else(|| format!("#{pr}'s comments could not be read"))?
            .into_iter()
            .filter(|c| c.trusted)
            .map(|c| c.body)
            .collect())
    }

    fn comment(&self, pr: u32, body: &str) -> Result<(), String> {
        let n = pr.to_string();
        self.gh(
            "merge_batch.pr_comment",
            AccessIntent::Write,
            &["pr", "comment", &n, "--repo", &self.nwo, "--body", body],
        )
        .map(|_| ())
    }

    fn edit_labels(&self, pr: u32, add: &[&str], remove: &[&str]) -> Result<(), String> {
        let n = pr.to_string();
        let mut args = vec!["pr", "edit", n.as_str(), "--repo", self.nwo.as_str()];
        for label in add {
            args.extend(["--add-label", label]);
        }
        for label in remove {
            args.extend(["--remove-label", label]);
        }
        self.gh("merge_batch.pr_labels", AccessIntent::Write, &args)
            .map(|_| ())
    }

    fn route_base_conflict(&self, pr: u32, head: &str, base: &str) -> Result<(), String> {
        // The existing approved-PR repair transition (#8922): its comment, then
        // its relabel. Written here so that both name the verified repository
        // rather than whichever one the checkout resolves to.
        let body = crate::claim_reconciliation::review_conflict::batch_conflict_comment_body(
            pr, head, base,
        );
        self.comment(pr, &body)?;
        self.edit_labels(pr, &["loom:changes-requested", "loom:merge-conflict"], &["loom:pr"])
    }

    fn offers(&self) -> Result<Vec<(u32, String)>, String> {
        let path = format!(
            "repos/{}/pulls?state=open&base={}&sort=created&direction=asc&per_page=100",
            self.nwo,
            crate::forge_cmd::url_encode(&self.default_branch)
        );
        let mut offers = Vec::new();
        for v in self.listing("merge_batch.open_pulls", &path)? {
            let labels = labels_of(&v).ok_or("an open PR has unreadable labels")?;
            let number = v
                .get("number")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok());
            let head = v.pointer("/head/sha").and_then(Value::as_str);
            let (Some(number), Some(head)) = (number, head) else {
                return Err("an open PR has no number or head".to_string());
            };
            let approved = labels.iter().any(|l| l == "loom:pr");
            let reserved = labels
                .iter()
                .any(|l| l == crate::merge_pr::labels::SEQUENCED);
            if !approved || reserved {
                continue;
            }
            if ledger::offered_at(&self.trusted_comments(number)?, head) {
                offers.push((number, head.to_string()));
            }
            if offers.len() >= MAX_MEMBERS_CEILING {
                break;
            }
        }
        Ok(offers)
    }
}

fn repository(gh: &Path, root: &Path, nwo: &str) -> Result<Vec<u8>, String> {
    let target = GhTarget::repo(nwo).unwrap_or(GhTarget::None);
    let outcome =
        GhInvocation::new(Operation::new("merge_batch.repo"), AccessIntent::Read, target, TIMEOUT)
            .program(gh)
            .args(["api", &format!("repos/{nwo}")])
            .current_dir(root)
            .run();
    match outcome {
        CmdOutcome::Ran(out) if out.status.success() => Ok(out.stdout),
        CmdOutcome::Ran(out) => Err(format!(
            "the repository settings could not be read: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        CmdOutcome::Unavailable(u) => {
            Err(format!("the repository settings could not be read: {u}"))
        }
    }
}

/// The forge host and default branch must come from the same repository
/// document. An identical owner/name on a different host is a different repo.
///
/// # Errors
///
/// The repository, host or default branch is unreadable or does not match.
pub fn repository_target(gh: &Path, root: &Path, nwo: &str) -> Result<(String, String), String> {
    let repo: Value = serde_json::from_slice(&repository(gh, root, nwo)?)
        .map_err(|_| "the repository settings are unreadable")?;
    let (host, found) = repo
        .get("clone_url")
        .and_then(Value::as_str)
        .and_then(crate::forge_cmd::parse_remote_url)
        .ok_or("the repository has no readable clone target")?;
    if !found.eq_ignore_ascii_case(nwo) {
        return Err("the forge returned a different repository".into());
    }
    let branch = repo
        .get("default_branch")
        .and_then(Value::as_str)
        .filter(|branch| !branch.is_empty())
        .ok_or("the repository names no default branch")?;
    Ok((host, branch.to_string()))
}

/// Read what the §3 route matrix needs about the default branch: its
/// `merge_queue` rules and their merge method, whether the authorization check
/// is bound to the writer App, and how an ordinary direct merge would land.
///
/// # Errors
///
/// Anything that could not be read. An unreadable rule is never "no rule".
pub fn read_rules(
    gh: &Path,
    root: &Path,
    nwo: &str,
    default_branch: &str,
) -> Result<Rules, String> {
    let gh_text = gh.to_string_lossy();
    let facts = queue_rules::probe(&gh_text, nwo, Some(default_branch));
    let rules = facts
        .rules
        .as_ref()
        .ok_or_else(|| format!("the rules on `{default_branch}` are not readable"))?;
    let queue_methods: Vec<Option<String>> = rules
        .iter()
        .filter(|r| r.kind == "merge_queue")
        .map(|r| {
            r.parameters
                .as_ref()
                .and_then(|p| p.get("merge_method"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect();
    let authorization_bound = (!queue_methods.is_empty()).then(|| {
        let verdict = queue_rules::evaluate(&facts, &[], &[]);
        verdict.authorization_source.is_some()
            && !verdict.failures.iter().any(|f| {
                matches!(
                    f.prereq,
                    Prereq::AuthorizationSourceUnbound
                        | Prereq::AuthorizationSourceMismatch
                        | Prereq::AuthorizationSourceUnknown
                        | Prereq::ActionsAuthorizationPublisher
                )
            })
    });
    let flags: crate::forge_merge_method::RepoMergeFlags =
        serde_json::from_slice(&repository(gh, root, nwo)?)
            .map_err(|e| format!("the repository settings are unreadable: {e}"))?;
    let merge_commits_allowed = flags
        .allow_merge_commit
        .ok_or("whether the repository allows merge commits is not visible to this credential")?;
    Ok(Rules {
        queue_methods,
        merge_commits_allowed,
        direct_method: crate::forge_merge_method::resolve_merge_method(None, flags)?,
        authorization_bound,
    })
}
