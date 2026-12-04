//! Evidence for the Builder and Doctor DCO handoff (#16732).
use std::collections::BTreeSet;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::LazyLock;

use anyhow::{anyhow, ensure, Context, Result};
use regex::Regex;
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::Value;

use super::duplicate_closed_search::url_encode;
use crate::forge_call_stats::{ops, ForgeOp};
use crate::forge_merge_config::BranchRule;
use crate::forge_wait_checks::reads::{GhReads, ReadError};
use crate::merge_pr::sequence::is_full_sha;

#[derive(clap::Args, Debug)]
pub(crate) struct Args {
    /// PR whose base sets the requirements and whose head carries the checks.
    pr: u32,
    /// GitHub repository (default: the checkout's origin).
    #[arg(long, value_name = "OWNER/REPO")]
    repo: Option<String>,
}

impl Args {
    pub(super) fn run(self) -> Result<()> {
        let cwd = std::env::current_dir()?;
        if crate::forge_cmd::detect_forge(Some(&cwd)) == crate::forge_cmd::ForgeType::Gitea {
            println!("DCO_GATE=proceed — Gitea uses its existing handoff");
            return Ok(());
        }
        let mut reads = GhReads::new(
            crate::gh_invocation::gh_bin().into(),
            Some(cwd),
            crate::forge_etag_store::disk_cache_dir(),
            self.repo.as_deref(),
        )
        .map_err(anyhow::Error::msg)?
        .with_caller("dco_gate");
        let pr = reads.pull(self.pr).map_err(unreadable)?;
        ensure!(is_full_sha(&pr.sha) && !pr.base_ref.is_empty(), "PR head or base missing");
        let verdict = decision(&mut reads, &url_encode(&pr.base_ref), &pr.sha)?;
        println!("{verdict}");
        Ok(())
    }
}

fn unreadable(error: ReadError) -> anyhow::Error {
    anyhow!("{}", error.reason())
}

fn get<T: DeserializeOwned>(reads: &mut GhReads, path: &str, op: ForgeOp) -> Result<T> {
    let repo = reads.repo().context("missing repository")?;
    let url = format!("repos/{repo}/{path}");
    let body = reads
        .read(&url, op)
        .map_err(unreadable)
        .with_context(|| format!("reading {path}"))?;
    serde_json::from_str(&body).with_context(|| format!("invalid response for {path}"))
}

fn page<T: DeserializeOwned>(
    reads: &mut GhReads,
    path: &str,
    number: usize,
    op: ForgeOp,
) -> Result<Vec<T>> {
    get(reads, &format!("{path}?per_page=100&page={number}"), op)
}

#[derive(Clone, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
struct Required {
    context: String,
    #[serde(alias = "integration_id")]
    app_id: Option<i64>,
}

impl Required {
    fn matches(&self, run: &Run) -> bool {
        self.context == run.name
            && match self.app_id {
                None | Some(-1) => true,
                Some(id) => run.app.as_ref().is_some_and(|app| app.id == id),
            }
    }
}

#[derive(Deserialize)]
struct Branch {
    protected: bool,
    protection: Option<Protection>,
}

#[derive(Deserialize)]
struct Protection {
    required_status_checks: ClassicChecks,
}

#[derive(Deserialize)]
struct ClassicChecks {
    checks: Vec<Required>,
    contexts: Vec<String>,
}

fn candidates(reads: &mut GhReads, base: &str) -> Result<BTreeSet<Required>> {
    let op = ops::PROTECTION_READ_EFFECTIVE_RULES;
    let mut required = BTreeSet::new();
    for index in 1.. {
        let rules: Vec<BranchRule> = page(reads, &format!("rules/branches/{base}"), index, op)?;
        let more = rules.len() == 100;
        for rule in rules
            .into_iter()
            .filter(|r| r.kind == "required_status_checks")
        {
            let checks = rule
                .parameters
                .and_then(|mut params| params.get_mut("required_status_checks").map(Value::take))
                .context("required_status_checks rule is missing its checks")?;
            required.extend(serde_json::from_value::<Vec<Required>>(checks)?);
        }
        if !more {
            break;
        }
    }
    // This branch summary exposes classic checks to a read-only GitHub App.
    let branch: Branch = get(reads, &format!("branches/{base}"), op)?;
    if let Some(protection) = branch.protection {
        let classic = protection.required_status_checks;
        // Legacy contexts mirror checks[].context. Adding one again without
        // its app ID would allow a different publisher to satisfy the check.
        for context in classic.contexts {
            if !classic.checks.iter().any(|check| check.context == context) {
                required.insert(Required {
                    context,
                    app_id: None,
                });
            }
        }
        required.extend(classic.checks);
    } else {
        ensure!(
            !branch.protected,
            "protected branch {base} withheld its classic protection summary"
        );
    }
    required.retain(|check| {
        let name = check.context.to_ascii_lowercase();
        name.contains("dco") || name.contains("signoff") || name.contains("sign-off")
    });
    Ok(required)
}

#[derive(Deserialize)]
struct Commit {
    sha: String,
    parents: Vec<Value>,
    commit: Message,
}
#[derive(Deserialize)]
struct Message {
    message: String,
}

impl Commit {
    fn has_signoff(&self) -> Result<bool> {
        // The forge supplies the full commit message. Let Git distinguish
        // its trailer block from examples or quotations in the body.
        let mut git = Command::new("git")
            .args(["interpret-trailers", "--parse", "--no-divider"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("starting git interpret-trailers")?;
        let written = git
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(self.commit.message.as_bytes());
        let output = git.wait_with_output()?;
        ensure!(
            output.status.success(),
            "git interpret-trailers failed for {}: {}",
            self.sha,
            String::from_utf8_lossy(&output.stderr).trim()
        );
        written.context("sending the commit message to git interpret-trailers")?;
        Ok(std::str::from_utf8(&output.stdout)?.lines().any(|trailer| {
            trailer
                .split_once(':')
                .is_some_and(|(key, _)| key.eq_ignore_ascii_case("Signed-off-by"))
        }))
    }
}

#[derive(Deserialize)]
struct Run {
    id: u64,
    name: String,
    app: Option<App>,
    conclusion: Option<String>,
    details_url: Option<String>,
}

#[derive(Deserialize)]
struct App {
    id: i64,
    slug: String,
}

#[derive(Deserialize)]
struct Job {
    steps: Vec<Step>,
}
#[derive(Deserialize)]
struct Step {
    name: String,
    conclusion: Option<String>,
}
#[derive(Deserialize)]
struct Annotation {
    annotation_level: String,
    message: String,
    title: Option<String>,
}

const SIGNOFF: &str = r"(?:signed-off-by|(?:dco|commit)\s+sign[-\s]?off|sign[-\s]?off\s+trailers?)";

// The object of the check distinguishes a trailer verifier from a hardware
// "DCO check" or a GPG verifier that also prints the sign-off.
static VERIFY_STEP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?ix)
        \b(?:verify|check|validate|enforce|require) \s+
        (?: for\s+ | (?:that\s+)? (?:all\s+|each\s+|every\s+)? commits?\s+(?:has|have)\s+ )?
        (?:(?:a|the)\s+)? (?:valid\s+)? [`'"]? {SIGNOFF}\b"#
    ))
    .expect("valid DCO verification step pattern")
});

// Bind the defect to its object ("missing a trailer") or subject ("trailer
// is missing"). Another failure can mention a valid trailer in the same sentence.
static MISSING_TRAILER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?ix)
        (?P<negated>\b(?:no(?:\s+longer)?|not|never)\s+)? (?:
          \b(?:missing|lacks?|invalid|without|requires?|no) (?:\s+|:\s*)
            (?:(?:a|the)\s+)? (?:valid\s+)? [`'"]? {SIGNOFF}\b
        | \b{SIGNOFF}\b :? [`'"]? (?:\s+(?:trailers?|lines?|tags?))? :? \s+
            (?:(?:is|are|was|were)\s+)? (?:missing|invalid|required|absent|not\s+found)\b
        | \bcommits? (?:\s+[a-f0-9]{{7,64}})? \s+
            (?:(?:is|are|was|were)\s+)? not\s+signed\s+off\b
        )"#
    ))
    .expect("valid missing sign-off pattern")
});

fn reports_trailer_defect(line: &str) -> bool {
    // "No missing Signed-off-by trailers" can accompany an unrelated failure.
    MISSING_TRAILER
        .captures_iter(line)
        .any(|diagnostic| diagnostic.name("negated").is_none())
}

fn failure_reason(reads: &mut GhReads, run: &Run) -> Result<Option<String>> {
    if run
        .app
        .as_ref()
        .is_some_and(|app| app.slug == "github-actions")
    {
        let job_id = run
            .details_url
            .as_deref()
            .and_then(|url| url.rsplit_once("/job/"))
            .and_then(|(_, id)| id.parse::<u64>().ok())
            .context("failed Actions check has no job ID")?;
        let job: Job =
            get(reads, &format!("actions/jobs/{job_id}"), ops::CI_WORKFLOW_RUNS_FOR_SHA)?;
        if let Some(step) = job.steps.into_iter().find(|step| {
            step.conclusion.as_deref() == Some("failure") && VERIFY_STEP.is_match(&step.name)
        }) {
            return Ok(Some(step.name));
        }
    }
    let path = format!("check-runs/{}/annotations", run.id);
    for index in 1.. {
        let annotations: Vec<Annotation> = page(reads, &path, index, ops::CI_CHECK_RUNS_FOR_SHA)?;
        let more = annotations.len() == 100;
        if let Some(reason) = annotations
            .into_iter()
            .filter(|annotation| annotation.annotation_level == "failure")
            .flat_map(|annotation| std::iter::once(annotation.message).chain(annotation.title))
            .find(|text| text.lines().any(reports_trailer_defect))
        {
            return Ok(Some(reason));
        }
        if !more {
            break;
        }
    }
    Ok(None)
}

/// A conclusive pass retires only its own requirement. Check every matching
/// run at this SHA before retiring it, regardless of publisher ordering.
fn assess(
    reads: &mut GhReads,
    pending: &mut BTreeSet<Required>,
    commit: &Commit,
    evidence: &mut Vec<String>,
) -> Result<Option<String>> {
    ensure!(is_full_sha(&commit.sha), "invalid commit SHA in forge response");
    let raw = reads.check_runs(&commit.sha).map_err(unreadable)?;
    #[derive(Deserialize)]
    struct Runs {
        check_runs: Vec<Run>,
    }
    let runs = serde_json::from_value::<Runs>(raw)
        .context("invalid check-runs response")?
        .check_runs;
    let mut passed = BTreeSet::new();
    for check in pending.iter() {
        for run in runs.iter().filter(|run| check.matches(run)) {
            let reason = if run.app.as_ref().is_some_and(|app| app.slug == "dco") {
                Some("DCO App".to_owned())
            } else if run.conclusion.as_deref() == Some("failure") {
                failure_reason(reads, run)?
            } else {
                None
            };
            if let Some(reason) = reason {
                return Ok(Some(format!(
                    "DCO_GATE=operator — {:?} on {}: {reason:?}",
                    check.context, commit.sha
                )));
            }
            if run.conclusion.as_deref() == Some("success") && commit.parents.len() < 2 {
                passed.insert(check.clone());
            }
        }
    }
    if !passed.is_empty() && !commit.has_signoff()? {
        for check in passed {
            evidence
                .push(format!("{:?} passed on {} without a sign-off", check.context, commit.sha));
            pending.remove(&check);
        }
    }
    Ok(None)
}

fn decision(reads: &mut GhReads, base: &str, head_sha: &str) -> Result<String> {
    let mut pending = candidates(reads, base)?;
    if pending.is_empty() {
        return Ok(format!("DCO_GATE=proceed — no required DCO candidate on {base}"));
    }
    let head: Commit = get(reads, &format!("commits/{head_sha}"), ops::GIT_READ_OBJECTS)?;
    ensure!(head.sha == head_sha, "head commit read returned a different SHA");
    let mut evidence = Vec::new();
    if let Some(operator) = assess(reads, &mut pending, &head, &mut evidence)? {
        return Ok(operator);
    }
    if !pending.is_empty() {
        let recent: Vec<Commit> =
            get(reads, &format!("commits?sha={base}&per_page=15"), ops::GIT_READ_OBJECTS)?;
        for commit in recent.into_iter().filter(|c| c.sha != head.sha) {
            if let Some(operator) = assess(reads, &mut pending, &commit, &mut evidence)? {
                return Ok(operator);
            }
            if pending.is_empty() {
                break;
            }
        }
    }
    for check in pending {
        evidence.push(format!("no DCO evidence for {:?}", check.context));
    }
    Ok(format!("DCO_GATE=proceed — {}", evidence.join(", ")))
}
