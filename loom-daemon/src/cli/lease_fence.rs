//! `loom-daemon lease fence <issue> [--branch B] [--host HOST] [--sweep-id ID]
//! [--ttl-minutes N]` — the Builder's pre-push / PR-open fence, in Rust
//! (#17630, child of #17627).
//!
//! `defaults/scripts/sweep-lease-fence.sh check` is a consumer contract (its
//! name, flags, stderr diagnostics and exit codes), so the script keeps them
//! and, when the binary it selected serves this verb, `exec`s it (ADR-0018).
//! The decision that used to live in that shell lives here: the trusted read
//! of the issue's lease and yield records, the yield exclusion (#6485), the
//! freshest-lease selection with its EXPIRED / SUPERSEDED verdicts (#6309,
//! #6783, #15043), the write-outage heartbeat (#16969) and the
//! branch-collision probe (#9453 Phase 4, #10027, #16198) — the last one
//! in-process, through the same `forge check-branch --closed-pr-head` code
//! the script used to shell out to. Records are parsed by the readers every
//! other lease verb already shares (`SweepRegistry::parse_lease_marker_line`,
//! `parse_yield_marker_line`); no marker grammar is defined a second time.
//!
//! # Contract (unchanged from the script)
//!
//! * exit `0` PASS — a fresh lease of this sweep's, and every fail-open case:
//!   no lease comment, a malformed marker, an unreadable listing, an expired
//!   lease that is another's (#6783), an expired own lease with a live
//!   renewer that could not renew (#16969, with a `WARN:` line).
//! * exit `1` usage error.
//! * exit `3` EXPIRED: the freshest lease is older than the TTL and is this
//!   sweep's own.
//! * exit `4` SUPERSEDED: the freshest lease is fresh and another's.
//! * exit `5` BRANCH_COLLISION — also the fail-closed answer when the branch
//!   probe itself failed.
//! * exit `6` BRANCH_PROBE_UNAVAILABLE: the probe could not run, or refused
//!   the `--branch` name.
//!
//! Both legs always run (#10027); one final `VERDICT:` line on stderr reports
//! both, and the exit is `5`, then `3`/`4`, then `6`, then `0`.
//!
//! Once this verb has started its exit status is final: the script `exec`s
//! it, so no result falls back to the shell fence.
//!
//! The shell fence stays wherever no compatible binary is available; when it
//! may be deleted is recorded in the script and in
//! `docs/design/loom-tools-cli-boundary.md` §15.1.2.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};

use super::lease_co_occupancy::{read_records, LeaseRecord};
use super::lease_publish::ttl_is_well_formed;
use crate::comment_trust::TrustPolicy;
use crate::forge_check_branch::{self, CheckBranchArgs, Verdict as BranchVerdict};
use crate::forge_check_claim::parse_yield_marker_line;
use crate::sweep_registry::{SweepRegistry, LEASE_MARKER_PREFIX};

/// Exit status of a usage error.
pub(crate) const EX_USAGE: i32 = 1;
/// Exit status of an expired lease of this sweep's own.
pub(crate) const EX_EXPIRED: i32 = 3;
/// Exit status of a fresh lease held by another.
pub(crate) const EX_SUPERSEDED: i32 = 4;
/// Exit status of a branch collision, or of a failed branch probe.
pub(crate) const EX_COLLISION: i32 = 5;
/// Exit status of a branch probe that could not run.
pub(crate) const EX_PROBE_UNAVAILABLE: i32 = 6;

/// Bound on the one comments read, as the native publisher uses.
const READ_TIMEOUT: Duration = Duration::from_secs(20);

/// The TTL default when neither `--ttl-minutes` nor `LOOM_LEASE_TTL_MINUTES`
/// names one (Phase 2's default, as the script).
const DEFAULT_TTL_MINUTES: &str = "15";

/// The clock override the script's own fixtures use: epoch seconds.
const NOW_ENV: &str = "LOOM_LEASE_FENCE_NOW";
const TTL_ENV: &str = "LOOM_LEASE_TTL_MINUTES";
const GH_BIN_ENV: &str = "LOOM_GH_BIN";
const GIT_BIN_ENV: &str = "LOOM_GIT_BIN";
const RENEW_STATE_DIR_ENV: &str = "LOOM_LEASE_RENEW_STATE_DIR";

type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

fn process_env(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

fn env_non_empty(env: Env<'_>, key: &str) -> Option<String> {
    env(key).filter(|v| !v.is_empty())
}

/// The verb's argv after `fence`. It is parsed here rather than by clap so
/// a usage error keeps the script's exit `1` and its messages; a flag before
/// the issue number is a value of this positional, not an unknown option.
#[derive(clap::Args)]
pub(crate) struct LeaseFenceArgs {
    /// `<issue> [--branch B] [--host HOST] [--sweep-id ID] [--ttl-minutes N]`,
    /// exactly as `sweep-lease-fence.sh check`.
    #[arg(value_name = "ARGS", trailing_var_arg = true, allow_hyphen_values = true, num_args = 0..)]
    pub(crate) args: Vec<String>,
}

/// The invocation as typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Request {
    pub(crate) issue: u64,
    /// `--branch`, as typed. `None` probes `feature/issue-<issue>`.
    pub(crate) branch: Option<String>,
    /// `--host`, used literally. `None` resolves this host's published id.
    pub(crate) host: Option<String>,
    /// `--sweep-id`, as typed. An empty value is omitted, never "match
    /// nothing" (#15043).
    pub(crate) sweep_id: Option<String>,
    /// `--ttl-minutes`, as typed. `None` takes `LOOM_LEASE_TTL_MINUTES`, else
    /// `15`. Zero and fractional minutes are accepted.
    pub(crate) ttl_minutes: Option<String>,
}

impl Request {
    /// Parse the argv after `fence`; `Err` is the usage message (exit 1), in
    /// the script's order: the issue number, then each flag as it is met,
    /// then the TTL ([`Self::validate`]).
    pub(crate) fn parse(argv: &[String]) -> Result<Self, String> {
        let issue = argv.first().map_or("", String::as_str);
        let usage = || format!("check requires a positive integer issue number (got: '{issue}')");
        if issue.is_empty() || !issue.bytes().all(|b| b.is_ascii_digit()) {
            return Err(usage());
        }
        let issue = issue.parse().map_err(|_| usage())?;
        let mut request = Self {
            issue,
            branch: None,
            host: None,
            sweep_id: None,
            ttl_minutes: None,
        };
        let mut flags = argv[1..].iter();
        while let Some(flag) = flags.next() {
            match flag.as_str() {
                "--branch" | "--host" | "--sweep-id" | "--ttl-minutes" => {
                    let value = flags
                        .next()
                        .ok_or_else(|| format!("check: {flag} requires a value"))?;
                    let slot = match flag.as_str() {
                        "--branch" => &mut request.branch,
                        "--host" => &mut request.host,
                        "--sweep-id" => &mut request.sweep_id,
                        _ => &mut request.ttl_minutes,
                    };
                    *slot = Some(value.clone());
                }
                other => return Err(format!("check: unknown flag '{other}'")),
            }
        }
        Ok(request)
    }

    /// Whether this argv can only be a usage error whatever identity it
    /// resolves to: the `loom-tools` mode gate asks it first, so a usage
    /// error keeps exit 1 there too: it reaches nothing.
    pub(crate) fn usage_error(&self, env: Env<'_>) -> Option<String> {
        self.validate(&ttl_minutes_of(self, env)).err()
    }

    /// The usage check that needs no identity resolution: the TTL must be a
    /// non-negative number. `Err` is the usage message (exit 1).
    pub(crate) fn validate(&self, ttl_minutes: &str) -> Result<(), String> {
        if !ttl_is_well_formed(ttl_minutes) {
            return Err(format!(
                "check: --ttl-minutes must be a non-negative number (got: '{ttl_minutes}')"
            ));
        }
        Ok(())
    }
}

/// The invocation with every default resolved and validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Resolved {
    pub(crate) issue: u64,
    pub(crate) branch: String,
    pub(crate) host: String,
    /// Empty = host-only ownership, as a caller without a dispatch id.
    pub(crate) sweep_id: String,
    /// As typed, for messages.
    pub(crate) ttl_minutes: String,
    /// Whole seconds of freshness (`ttl_minutes * 60`, truncated, as awk).
    pub(crate) ttl_seconds: i64,
}

/// Resolve `request` against the environment. `host_default` is this host's
/// published id (the caller resolves it, see `super::pr_lease::published_host`).
pub(crate) fn resolve(
    request: &Request,
    host_default: String,
    env: Env<'_>,
) -> Result<Resolved, String> {
    let typed = |v: &Option<String>| v.clone().filter(|s| !s.is_empty());
    let ttl_minutes = ttl_minutes_of(request, env);
    request.validate(&ttl_minutes)?;
    let minutes: f64 = ttl_minutes.parse().unwrap_or(f64::NAN);
    // Only `--host` and `--sweep-id` read an empty value as unset; an empty
    // `--branch` is the name the caller typed, and the probe refuses it.
    let branch = request
        .branch
        .clone()
        .unwrap_or_else(|| format!("feature/issue-{}", request.issue));
    Ok(Resolved {
        issue: request.issue,
        branch,
        host: typed(&request.host).unwrap_or(host_default),
        sweep_id: typed(&request.sweep_id).unwrap_or_default(),
        ttl_seconds: (minutes * 60.0).trunc() as i64,
        ttl_minutes,
    })
}

/// The TTL as typed: `--ttl-minutes`, else `LOOM_LEASE_TTL_MINUTES`, else the
/// default. An explicit `--ttl-minutes ""` is a typed value and is refused by
/// [`Request::validate`], as the script's own regex does; only the
/// environment's empty counts as unset (`${VAR:-15}`).
fn ttl_minutes_of(request: &Request, env: Env<'_>) -> String {
    request
        .ttl_minutes
        .clone()
        .or_else(|| env_non_empty(env, TTL_ENV))
        .unwrap_or_else(|| DEFAULT_TTL_MINUTES.to_string())
}

/// The clock the fence runs on: `LOOM_LEASE_FENCE_NOW` (epoch seconds) when
/// set, as the script's fixtures do, else now.
pub(crate) fn now(env: Env<'_>) -> i64 {
    env_non_empty(env, NOW_ENV)
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or_else(|| Utc::now().timestamp())
}

// ---------------------------------------------------------------------------
// The decision
// ---------------------------------------------------------------------------

/// The branch leg's answer: the script's `check_branch_collision`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Branch {
    /// Absent on `origin`, or this worktree's own push. Nothing is printed.
    Clear,
    /// A dead PR's preserved head (#10027, #16198): the probe's exit `6`,
    /// its own diagnostic relayed.
    Preserved(String),
    /// The branch exists, or the probe failed (fail closed). `rc` is the
    /// probe's own exit and `out` everything it said.
    Collision { rc: i32, out: String },
    /// The probe could not run, or refused the `--branch` name.
    Unavailable { rc: i32, out: String },
}

impl Branch {
    pub(crate) fn code(&self) -> i32 {
        match self {
            Self::Clear | Self::Preserved(_) => 0,
            Self::Collision { .. } => EX_COLLISION,
            Self::Unavailable { .. } => EX_PROBE_UNAVAILABLE,
        }
    }

    /// The diagnostic the script printed for this answer, if any.
    fn note(&self, branch: &str) -> Option<String> {
        match self {
            Self::Clear => None,
            Self::Preserved(out) => Some(format!("BRANCH OK: {out}")),
            Self::Unavailable { rc, out } => Some(format!(
                "ABORT: BRANCH_PROBE_UNAVAILABLE -- loom-daemon forge check-branch exited {rc} \
                 (missing binary, a loom-daemon too old for check-branch --branch/--closed-pr-head, \
                 or a refused --branch name: {out}). NOT a branch collision and NOT an all-clear -- \
                 do not push; upgrade loom-daemon and re-run (#10027)."
            )),
            Self::Collision { rc, out } => Some(format!(
                "ABORT: BRANCH_COLLISION -- remote branch {branch} may already exist on origin \
                 and this worktree has not pushed it (loom-daemon forge check-branch exit {rc}: \
                 {out}). Aborting BEFORE push/PR-open (Issue #9447, #9453 Phase 4). NEVER create \
                 a suffix branch past it (e.g. {branch}-*) -- if it is genuinely this claim's own \
                 branch from an earlier session, adopt it via create-pr.sh's adopt-first path \
                 instead; otherwise comment on the issue and stand down."
            )),
        }
    }
}

/// The lease leg's answer: the script's `check_lease`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Lease {
    /// Every pass but the outage's.
    Pass,
    /// An expired own lease passed on a live renewer's outage heartbeat
    /// (#16969): a `WARN:` line, not a silent one.
    OutagePass,
    Expired,
    Superseded,
}

impl Lease {
    pub(crate) fn code(&self) -> i32 {
        match self {
            Self::Pass | Self::OutagePass => 0,
            Self::Expired => EX_EXPIRED,
            Self::Superseded => EX_SUPERSEDED,
        }
    }
}

/// One fence: the stderr diagnostics in order, and the two verdicts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Run {
    pub(crate) notes: Vec<String>,
    pub(crate) branch: Branch,
    pub(crate) lease: Lease,
}

impl Run {
    /// The contract's exit status: `5`, then a lease abort (3/4), then `6`,
    /// then `0`.
    pub(crate) fn code(&self) -> i32 {
        let branch = self.branch.code();
        if branch == EX_COLLISION || self.lease.code() == 0 {
            branch
        } else {
            self.lease.code()
        }
    }

    /// The one line that reports both legs.
    pub(crate) fn verdict_line(&self, r: &Resolved) -> String {
        format!(
            "VERDICT: issue #{} branch-exit={} ({}) lease-exit={}",
            r.issue,
            self.branch.code(),
            r.branch,
            self.lease.code()
        )
    }
}

/// The branch question, behind a trait so the decision is testable against a
/// canned probe while the real one runs `git` and `forge check-branch`'s own
/// code.
pub(crate) trait BranchProbe {
    /// Whether this worktree's upstream is already `origin/<branch>`.
    fn own_upstream(&mut self, branch: &str) -> bool;
    /// `forge check-branch <issue> --branch <branch> --closed-pr-head`.
    fn check(&mut self, issue: u64, branch: &str) -> BranchVerdict;
}

/// What the probe said, as the script's `$(... 2>&1)` captured it: its
/// stdout (a timestamp, a SHA or a PR number), then its stderr.
fn probe_output(verdict: &BranchVerdict) -> String {
    if verdict.stdout.is_empty() {
        verdict.stderr.clone()
    } else if verdict.stderr.is_empty() {
        verdict.stdout.clone()
    } else {
        format!("{}\n{}", verdict.stdout, verdict.stderr)
    }
}

/// The script's `check_branch_collision`: this worktree's own push is not a
/// collision and is never probed; the daemon's `1` (absent) and `6` (a dead
/// PR's preserved head) clear the branch; its `2` (a refused name) is
/// BRANCH_PROBE_UNAVAILABLE; every other answer, a collision included, fails
/// closed.
pub(crate) fn check_branch(probe: &mut dyn BranchProbe, issue: u64, branch: &str) -> Branch {
    if probe.own_upstream(branch) {
        return Branch::Clear;
    }
    let verdict = probe.check(issue, branch);
    match verdict.code {
        forge_check_branch::EX_BRANCH_ABSENT => Branch::Clear,
        forge_check_branch::EX_CLOSED_PR_HEAD => Branch::Preserved(probe_output(&verdict)),
        forge_check_branch::EX_USAGE => Branch::Unavailable {
            rc: verdict.code,
            out: probe_output(&verdict),
        },
        rc => Branch::Collision {
            rc,
            out: probe_output(&verdict),
        },
    }
}

/// A renewer's heartbeat that says its last cycle could not renew the lease
/// (#16969).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Heartbeat {
    pub(crate) cycle_at: i64,
    pub(crate) interval: i64,
    pub(crate) detail: String,
}

/// The freshest lease among `records`: the last row of the listing among
/// equal stamps, as jq's stable `sort_by(.updated_at) | last` picked.
fn freshest<'a>(records: &[&'a LeaseRecord]) -> Option<&'a LeaseRecord> {
    records
        .iter()
        .fold(None, |best: Option<&'a LeaseRecord>, record| match best {
            Some(best) if record.row.updated_at < best.row.updated_at => Some(best),
            _ => Some(record),
        })
}

/// The lease legs over the issue's trusted records. `records` is `None` when
/// the listing was unreadable or unauthenticated (`unreadable`, when the
/// reason is known, names it): the fence fails open, as on a `gh` failure.
/// `heartbeat` is asked at most once, and only for an EXPIRED lease of this
/// sweep's own: a peer's lease never consults this host's heartbeats.
pub(crate) fn check_lease(
    r: &Resolved,
    records: Option<&[LeaseRecord]>,
    now_epoch: i64,
    unreadable: Option<&str>,
    mut heartbeat: impl FnMut(u64, &str, &str, i64) -> Option<Heartbeat>,
) -> (Lease, Vec<String>) {
    let issue = r.issue;
    let ttl = &r.ttl_minutes;
    let mut notes = Vec::new();
    let Some(records) = records else {
        notes.push(match unreadable {
            Some(why) => format!(
                "PASS: lease comments on issue #{issue} could not be read ({why}) -- \
                 unverifiable, failing open (proceeding with push/PR-open)"
            ),
            None => format!(
                "PASS: could not fetch comments for issue #{issue} -- unverifiable, failing open \
                 (proceeding with push/PR-open)"
            ),
        });
        return (Lease::Pass, notes);
    };

    // Lease records only; the yield records are the exclusion set (#6485).
    // A lease whose own marker is malformed is kept, as the script kept it:
    // it can still be the freshest, and then passes as unparseable.
    let yielded: BTreeSet<(String, String)> = records
        .iter()
        .filter_map(|record| parse_yield_marker_line(&record.row.body))
        .collect();
    let candidates: Vec<&LeaseRecord> = records
        .iter()
        .filter(|record| record.row.body.starts_with(LEASE_MARKER_PREFIX))
        .filter(|record| {
            SweepRegistry::parse_lease_marker_line(&record.row.body)
                .is_none_or(|pair| !yielded.contains(&pair))
        })
        .collect();

    if candidates.is_empty() {
        notes.push(
            if records
                .iter()
                .any(|record| record.row.body.starts_with(LEASE_MARKER_PREFIX))
            {
                format!(
                "PASS: every lease comment found on issue #{issue} belongs to a (host, sweep) that \
                 has since posted its own loom:lease-yield standdown record for this issue (#6485) \
                 -- no non-yielded evidence to fence against; proceeding with push/PR-open"
            )
            } else {
                format!(
                "PASS: no lease comment found on issue #{issue} (predates the lease feature, a \
                 manually-launched sweep, or a lease write that failed) -- no evidence to fence \
                 against; proceeding with push/PR-open"
            )
            },
        );
        return (Lease::Pass, notes);
    }

    let Some(freshest) = freshest(&candidates) else {
        notes.push(format!(
            "PASS: lease comments on issue #{issue} failed to parse -- no evidence to fence \
             against; proceeding with push/PR-open"
        ));
        return (Lease::Pass, notes);
    };
    let first_line = freshest.row.body.lines().next().unwrap_or("");
    let Some((lease_host, lease_sweep)) = SweepRegistry::parse_lease_marker_line(first_line) else {
        notes.push(format!(
            "PASS: freshest lease comment on issue #{issue} has a malformed marker \
             ('{first_line}') -- no evidence to fence against; proceeding with push/PR-open"
        ));
        return (Lease::Pass, notes);
    };

    // Ownership (Issue #15043): the host always; the sweep too when one was
    // given, so two dispatches sharing one host= are told apart.
    let owned = lease_host == r.host && (r.sweep_id.is_empty() || lease_sweep == r.sweep_id);
    let updated_at = freshest
        .row
        .updated_at
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let age_seconds = (now_epoch - freshest.row.updated_at.timestamp()).max(0);
    let age_minutes = format!("{:.2}", age_seconds as f64 / 60.0);
    let expired = age_seconds > r.ttl_seconds;

    let heartbeat = if expired && owned {
        heartbeat(issue, &lease_host, &lease_sweep, now_epoch)
    } else {
        None
    };

    if expired {
        if owned {
            if let Some(h) = heartbeat {
                let cycle_when = DateTime::<Utc>::from_timestamp(h.cycle_at, 0)
                    .map(|t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string())
                    .unwrap_or_else(|| format!("epoch {}", h.cycle_at));
                notes.push(format!(
                    "WARN: lease fence for issue #{issue} is PASSING an EXPIRED own lease -- the \
                     freshest lease comment (host={lease_host} sweep={lease_sweep}) was last \
                     renewed at {updated_at}, age {age_minutes} min > ttl {ttl} min, but this \
                     host's renewal loop for that (host, sweep) ran at {cycle_when} (interval {}s) \
                     and its last cycle did not renew it ({}): a live owner in a forge write \
                     outage, not a dead one (#16969). Proceeding with push/PR-open; the lease is \
                     stale on the forge's clock, so a peer whose own writes the outage does not \
                     block may meanwhile have reclaimed the claim.",
                    h.interval,
                    if h.detail.is_empty() {
                        "renewal failed"
                    } else {
                        &h.detail
                    }
                ));
                return (Lease::OutagePass, notes);
            }
            notes.push(format!(
                "ABORT: EXPIRED -- lease fence failed for issue #{issue}. Freshest lease comment \
                 (host={lease_host} sweep={lease_sweep}) was last renewed at {updated_at}, age \
                 {age_minutes} min > ttl {ttl} min. This sweep (host={}) is aborting BEFORE \
                 push/PR-open (Epic #6165 Phase 3, #6309) rather than proceed on a stale claim it \
                 can no longer trust as its own. Not contesting or cleaning up the peer/lease -- \
                 the loom:building label and claim are left alone.",
                r.host
            ));
            return (Lease::Expired, notes);
        }
        if !r.sweep_id.is_empty() && lease_host == r.host {
            notes.push(format!(
                "PASS: freshest lease comment on issue #{issue} (host={lease_host} \
                 sweep={lease_sweep}) is EXPIRED (last renewed at {updated_at}, age {age_minutes} \
                 min > ttl {ttl} min) and belongs to a DIFFERENT dispatch on this SAME host than \
                 this sweep (host={} sweep={}) -- an abandoned same-host peer's lease (#15043) is \
                 no longer live evidence of a peer's claim; proceeding with push/PR-open",
                r.host, r.sweep_id
            ));
        } else {
            notes.push(format!(
                "PASS: freshest lease comment on issue #{issue} (host={lease_host} \
                 sweep={lease_sweep}) is EXPIRED (last renewed at {updated_at}, age {age_minutes} \
                 min > ttl {ttl} min) and belongs to a DIFFERENT host than this sweep \
                 (host={}) -- an abandoned peer lease is no longer live evidence of a peer's \
                 claim; proceeding with push/PR-open",
                r.host
            ));
        }
        return (Lease::Pass, notes);
    }

    if !owned {
        if !r.sweep_id.is_empty() && lease_host == r.host {
            notes.push(format!(
                "ABORT: SUPERSEDED -- lease fence failed for issue #{issue}. The freshest lease \
                 comment (updated_at={updated_at}, age {age_minutes} min <= ttl {ttl} min) is \
                 held by host={lease_host} sweep={lease_sweep} -- the SAME host as this sweep \
                 (host={} sweep={}) but a DIFFERENT dispatch. Another dispatch on this shared \
                 host has superseded this sweep's claim (#15043). Aborting BEFORE push/PR-open \
                 (Epic #6165 Phase 3, #6309). Not contesting or cleaning up the peer's claim -- \
                 the loom:building label is left alone.",
                r.host, r.sweep_id
            ));
        } else {
            notes.push(format!(
                "ABORT: SUPERSEDED -- lease fence failed for issue #{issue}. The freshest lease \
                 comment (updated_at={updated_at}, age {age_minutes} min <= ttl {ttl} min) is \
                 held by host={lease_host} sweep={lease_sweep}, not this sweep's own host={}. \
                 Another host's dispatch or reclaim has superseded this sweep's claim. Aborting \
                 BEFORE push/PR-open (Epic #6165 Phase 3, #6309). Not contesting or cleaning up \
                 the peer's claim -- the loom:building label is left alone.",
                r.host
            ));
        }
        return (Lease::Superseded, notes);
    }

    if r.sweep_id.is_empty() {
        notes.push(format!(
            "PASS: lease fence OK for issue #{issue} -- freshest lease (host={lease_host} \
             sweep={lease_sweep}) updated_at={updated_at}, age {age_minutes} min <= ttl {ttl} min, \
             host matches this sweep (host={}). Proceeding with push/PR-open.",
            r.host
        ));
    } else {
        notes.push(format!(
            "PASS: lease fence OK for issue #{issue} -- freshest lease (host={lease_host} \
             sweep={lease_sweep}) updated_at={updated_at}, age {age_minutes} min <= ttl {ttl} min, \
             host and sweep both match this sweep (host={} sweep={}). Proceeding with \
             push/PR-open.",
            r.host, r.sweep_id
        ));
    }
    (Lease::Pass, notes)
}

/// The whole fence: both legs always run (#10027), the branch diagnostics
/// first, as the script printed them.
pub(crate) fn fence(
    r: &Resolved,
    probe: &mut dyn BranchProbe,
    records: Option<&[LeaseRecord]>,
    now_epoch: i64,
    unreadable: Option<&str>,
    heartbeat: impl FnMut(u64, &str, &str, i64) -> Option<Heartbeat>,
) -> Run {
    let branch = check_branch(probe, r.issue, &r.branch);
    let mut notes: Vec<String> = branch.note(&r.branch).into_iter().collect();
    let (lease, lease_notes) = check_lease(r, records, now_epoch, unreadable, heartbeat);
    notes.extend(lease_notes);
    Run {
        notes,
        branch,
        lease,
    }
}

// ---------------------------------------------------------------------------
// The heartbeat (#16969)
// ---------------------------------------------------------------------------

/// Where `sweep-lease-renew.sh start`'s loop keeps one heartbeat per (issue,
/// host, sweep): `<LOOM_LEASE_RENEW_STATE_DIR or ~\/.loom/lease-renew>/heartbeat`.
fn heartbeat_dir(env: Env<'_>) -> PathBuf {
    let base = env_non_empty(env, RENEW_STATE_DIR_ENV).unwrap_or_else(|| {
        format!(
            "{}/.loom/lease-renew",
            env_non_empty(env, "HOME").unwrap_or_else(|| "/tmp".to_string())
        )
    });
    PathBuf::from(base).join("heartbeat")
}

/// The heartbeat file of the renewer for `(issue, host, sweep)`, at the path
/// and in the format the renewer writes (`lease_heartbeat_path` there: the
/// first 16 hex chars of `sha256("<host>|<sweep>")`). Read here, never written.
pub(crate) fn heartbeat_path(dir: &Path, issue: u64, host: &str, sweep: &str) -> PathBuf {
    let digest = Sha256::digest(format!("{host}|{sweep}").as_bytes());
    dir.join(format!("issue-{issue}-{}.heartbeat", &hex::encode(digest)[..16]))
}

/// Does a LIVE renewer for exactly this `(issue, host, sweep)` report that it
/// could not renew the lease? Only when the heartbeat's cycle ran within two
/// renew intervals of `now_epoch` and did not renew (`renewal=failed`); `None`
/// for a missing, stale, unreadable or `ok` heartbeat, so the EXPIRED abort
/// stands as before.
pub(crate) fn outage_heartbeat(
    dir: &Path,
    issue: u64,
    host: &str,
    sweep: &str,
    now_epoch: i64,
) -> Option<Heartbeat> {
    let text = std::fs::read_to_string(heartbeat_path(dir, issue, host, sweep)).ok()?;
    let (mut cycle_at, mut interval, mut renewal, mut detail) = (None, None, "", "");
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("cycle_at=") {
            cycle_at = Some(v);
        } else if let Some(v) = line.strip_prefix("interval=") {
            interval = Some(v);
        } else if let Some(v) = line.strip_prefix("renewal=") {
            renewal = v;
        } else if let Some(v) = line.strip_prefix("detail=") {
            detail = v;
        }
    }
    if renewal != "failed" {
        return None;
    }
    let digits = |v: &str| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit());
    let cycle_at: i64 = cycle_at.filter(|v| digits(v))?.parse().ok()?;
    let interval: i64 = interval.filter(|v| digits(v))?.parse().ok()?;
    if interval <= 0 {
        return None;
    }
    let age = now_epoch.checked_sub(cycle_at)?;
    if !(0..=interval.checked_mul(2)?).contains(&age) {
        return None;
    }
    Some(Heartbeat {
        cycle_at,
        interval,
        detail: detail.to_string(),
    })
}

// ---------------------------------------------------------------------------
// The real probe and forge
// ---------------------------------------------------------------------------

/// The branch question of a real checkout: this worktree's push-tracking
/// state, then `forge check-branch --closed-pr-head` in-process. `LOOM_GIT_BIN`
/// overrides the `git` binary the upstream lookup runs, the seam the probe
/// itself already takes.
struct CheckoutBranch {
    root: PathBuf,
    git_bin: PathBuf,
}

impl BranchProbe for CheckoutBranch {
    fn own_upstream(&mut self, branch: &str) -> bool {
        let mut cmd = Command::new(&self.git_bin);
        cmd.args(["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"])
            .current_dir(&self.root)
            .stderr(Stdio::null());
        crate::proc_exec::output(&mut cmd)
            .ok()
            .filter(|out| out.status.success())
            .is_some_and(|out| {
                String::from_utf8_lossy(&out.stdout).trim() == format!("origin/{branch}")
            })
    }

    fn check(&mut self, issue: u64, branch: &str) -> BranchVerdict {
        let Ok(issue) = u32::try_from(issue) else {
            return BranchVerdict {
                code: forge_check_branch::EX_USAGE,
                stdout: String::new(),
                stderr: format!(
                    "loom-daemon forge check-branch: issue number {issue} is too large for the \
                     branch probe"
                ),
            };
        };
        forge_check_branch::run(CheckBranchArgs {
            issue,
            branch: Some(branch.to_string()),
            closed_pr_head: true,
        })
    }
}

/// This host's published lease id, as the script's default `--host` resolved
/// it: opaque unless `LOOM_LEASE_PUBLISH_HOSTNAME` opts into the raw name
/// (#6322), the id every lease writer publishes.
fn published_host() -> String {
    super::pr_lease::published_host()
}

/// Report a fence the way the script did — every diagnostic on stderr, the
/// `VERDICT:` line last — and exit with the contract's status.
fn report(r: &Resolved, run: &Run) -> ! {
    for note in &run.notes {
        eprintln!("{note}");
    }
    eprintln!("{}", run.verdict_line(r));
    std::process::exit(run.code())
}

impl LeaseFenceArgs {
    pub(crate) fn run(self) -> Result<()> {
        self.run_with(None)
    }

    /// `loom-tools lease fence` on a `mode` it could not resolve: the lease
    /// leg fails open, as on any unreadable answer, and the branch leg — which
    /// needs no forge route — still decides. Neither a bare "failing open"
    /// exit 0 (the branch was never asked) nor the generic error exit may
    /// stand in for the fence's own code.
    pub(crate) fn run_lease_unavailable(self, why: String) -> ! {
        self.run_with(Some(why))
    }

    fn run_with(self, unreadable: Option<String>) -> ! {
        let request = match Request::parse(&self.args) {
            Ok(request) => request,
            Err(why) => {
                eprintln!("ERROR: {why}");
                std::process::exit(EX_USAGE);
            }
        };
        let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let resolved = match resolve(&request, published_host(), &process_env) {
            Ok(resolved) => resolved,
            Err(why) => {
                eprintln!("ERROR: {why}");
                std::process::exit(EX_USAGE);
            }
        };
        let records = if unreadable.is_some() {
            None
        } else {
            let gh_bin = PathBuf::from(
                env_non_empty(&process_env, GH_BIN_ENV).unwrap_or_else(|| "gh".into()),
            );
            let policy = TrustPolicy::for_root(&super::forge_identity_cmd::workspace_of(&root));
            read_records(&gh_bin, &root, resolved.issue, READ_TIMEOUT, &policy)
        };
        let mut probe = CheckoutBranch {
            root,
            git_bin: PathBuf::from(
                env_non_empty(&process_env, GIT_BIN_ENV).unwrap_or_else(|| "git".into()),
            ),
        };
        let heartbeats = heartbeat_dir(&process_env);
        let run = fence(
            &resolved,
            &mut probe,
            records.as_deref(),
            now(&process_env),
            unreadable.as_deref(),
            |issue, host, sweep, now| outage_heartbeat(&heartbeats, issue, host, sweep, now),
        );
        report(&resolved, &run)
    }
}

#[cfg(test)]
mod tests;
