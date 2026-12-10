//! `loom-daemon operator-decision` (#9344): clap shim over
//! [`crate::operator_decision`], which documents the contract and the
//! exit codes. Lives here, not in `main.rs`, for the frozen-`main.rs` reason
//! `PremiseCheckArgs` gives.

use crate::operator_decision::attest::KEY_CONFIG_PATH;
use crate::operator_decision::cli::{
    self, apply, default_repo_root, read_input, validate_cmd, ApplyRequest, Target, WorkflowWriter,
};
use crate::operator_decision::resolution::Effect;
use crate::operator_decision::resolve::{self, ResolveForge, Unattended};
use crate::shell_quote::shell_quote;
use anyhow::Result;
use std::path::{Path, PathBuf};

#[derive(clap::Subcommand, Debug)]
pub(crate) enum OperatorDecisionCommand {
    /// Check decision JSON against the ranked-options contract. Exit 0 valid,
    /// 1 refused (every reason on stderr), 2 unreadable input.
    Validate {
        /// Decision JSON file, or `-` for stdin.
        #[arg(long, value_name = "FILE|-")]
        input: PathBuf,
    },
    /// Write a validated decision onto an issue (or file a new one) and label
    /// it loom:operator (#11795). Refuses, touching nothing, on any contract
    /// failure.
    Apply {
        /// Existing issue to rewrite and relabel (relabel mode).
        #[arg(value_name = "ISSUE", required_unless_present = "new")]
        issue: Option<u64>,

        /// File a new issue instead (filing mode); requires --title.
        #[arg(long, requires = "title", conflicts_with_all = ["issue", "remove_label"])]
        new: bool,

        /// Title for --new.
        #[arg(long, value_name = "TEXT", requires = "new")]
        title: Option<String>,

        /// Decision JSON file, or `-` for stdin.
        #[arg(long, value_name = "FILE|-")]
        input: PathBuf,

        /// Extra label to add with loom:operator (repeatable), e.g.
        /// loom:important. A retired name is added as its replacement.
        #[arg(long = "also-label", value_name = "LABEL")]
        also_label: Vec<String>,

        /// Label to remove after the body and labels are written
        /// (repeatable), e.g. loom:building. Relabel mode only.
        #[arg(long = "remove-label", value_name = "LABEL")]
        remove_label: Vec<String>,

        /// Print the planned body and label changes; mutate nothing.
        #[arg(long = "dry-run")]
        dry_run: bool,

        /// Target repository; defaults to the checkout's remote.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
    },
    /// Record the operator's choice of one ranked option on an issue's
    /// published decision (#14399), bound to the exact decision and proposal
    /// reviewed. Attended only: needs a terminal and a typed confirmation, and
    /// refuses under a dispatched sweep. `premise-check` then lets a deliberate
    /// reversal proceed for an `--effect proceed` resolution it can verify.
    ///
    /// An attended chat session has no terminal (#15384): `--prepare` prints
    /// the reviewed slate for a trusted client to show the operator, and
    /// `--confirmation` records a client-issued attestation over that slate.
    ///
    /// An attended session records its operator's ruling directly (#16032):
    /// `--attended-session --round R --question Q` names the `/fleet:decide`
    /// round and question, needs no terminal and no key, and is refused
    /// under a dispatched run.
    Resolve {
        /// Issue whose published decision is being resolved.
        #[arg(
            value_name = "ISSUE",
            required_unless_present_any = ["from", "confirmation"]
        )]
        issue: Option<u64>,

        /// The approved option's `id` from the decision block.
        #[arg(
            long,
            value_name = "ID",
            required_unless_present_any = ["from", "confirmation"]
        )]
        option: Option<String>,

        /// Batch mode (#15108): a file of `owner/repo#issue=option` lines
        /// (blank lines and `#` comments ignored; `-` reads stdin, which only
        /// works with `--dry-run` or `--attended-session` — a terminal
        /// recording run needs the terminal on stdin for its confirmation).
        /// Every item is reviewed, ONE confirmation (typed, or the attended
        /// session's ruling) records them all.
        #[arg(
            long,
            value_name = "FILE|-",
            conflicts_with_all = ["issue", "option", "repo"]
        )]
        from: Option<PathBuf>,

        /// What the choice means: `proceed` approves the proposal as filed;
        /// `reject`, `defer` and `rescope` are recorded but never open the gate.
        #[arg(long, value_name = "EFFECT", default_value = "proceed")]
        effect: String,

        /// After the resolution verifies, remove the loom:operator hold
        /// (`--effect proceed` only).
        #[arg(long)]
        release: bool,

        /// Show the review (option, scope digests) and record nothing.
        #[arg(long = "dry-run")]
        dry_run: bool,

        /// Print the reviewed slate (#15384) for a trusted client to show the
        /// operator before it attests: every item's repo, issue, option and
        /// digests, the effect, the release choice and a one-time nonce.
        /// Records nothing and needs no terminal; the slate is what
        /// `--confirmation` verifies an attestation over.
        #[arg(long, conflicts_with_all = ["dry_run", "confirmation"])]
        prepare: bool,

        /// Record a trusted client's attestation over a `--prepare` slate
        /// (#15384): a file holding the marker line
        /// `<!-- loom:operator-attestation … -->` followed by that slate
        /// verbatim. Verified against the key named by
        /// `operatorDecision.trustedClientKey` in config; with no key
        /// configured this is refused. Refused under a dispatched sweep. The
        /// effect and release choice come from the slate, not from flags.
        #[arg(
            long,
            value_name = "FILE",
            conflicts_with_all = [
                "issue", "option", "from", "repo", "dry_run", "prepare", "release", "effect"
            ]
        )]
        confirmation: Option<PathBuf>,

        /// Record an attended session's ruling (#16032): the operator's
        /// answer in a `/fleet:decide` round is the approval, so no terminal
        /// is typed and no key signs. Needs --round and --question, which
        /// every receipt carries as `via=attended-session`. Refused under a
        /// dispatched run (exit 5).
        #[arg(
            long,
            requires_all = ["round", "question"],
            conflicts_with_all = ["dry_run", "prepare", "confirmation"]
        )]
        attended_session: bool,

        /// The /fleet:decide round the ruling was given in (letters, digits,
        /// . _ : -), e.g. 20261126-r21. Only with --attended-session.
        #[arg(long, value_name = "ROUND", requires = "attended_session")]
        round: Option<String>,

        /// The question in that round (letters, digits, . _ : -), e.g.
        /// r21-od1. Only with --attended-session.
        #[arg(long, value_name = "ID", requires = "attended_session")]
        question: Option<String>,

        /// Target repository; defaults to the checkout's remote.
        #[arg(long, value_name = "OWNER/REPO")]
        repo: Option<String>,
    },
}

/// `loom-tools operator-decision <action>`: the [`OperatorDecisionCommand`]
/// tree, unchanged (#14464, epic #12708 Phase 3b); see
/// [`ParkRecordCli`](super::park_record::ParkRecordCli).
#[derive(clap::Args)]
pub struct OperatorDecisionCli {
    #[command(subcommand)]
    command: OperatorDecisionCommand,
}

impl OperatorDecisionCli {
    /// Whether this invocation can reach the forge, and so must pass the mode
    /// gate (design §10.3) before it runs. See
    /// [`OperatorDecisionCommand::reaches_forge`].
    #[must_use]
    pub fn reaches_forge(&self) -> bool {
        self.command.reaches_forge()
    }

    /// Whether this invocation files a new issue, which runs
    /// `create-issue.sh` (duplicate check, filing lock) and a nested
    /// `forge create-issue`.
    #[must_use]
    pub fn files_new_issue(&self) -> bool {
        matches!(
            self.command,
            OperatorDecisionCommand::Apply {
                new: true,
                dry_run: false,
                ..
            }
        )
    }

    /// Whether this invocation edits an existing issue's marker record — the
    /// one write the fleet route carries through the scoped broker (#14464).
    /// A preview, a nested filing and a resolution are not it.
    #[must_use]
    pub fn edits_marker(&self) -> bool {
        self.command.edits_marker()
    }
}

/// Run the operator-decision action through the one shared handler.
///
/// # Errors
/// Whatever the handler returns; it exits the process with its own code.
pub fn handle_operator_decision_command(cli: OperatorDecisionCli) -> Result<()> {
    let writer = WorkflowWriter::for_tools(cli.reaches_forge(), cli.edits_marker())?;
    cli.command.run(writer)
}

impl OperatorDecisionCommand {
    /// Whether this invocation can reach the forge. `validate` and
    /// `apply --new --dry-run` render offline; an existing-issue `apply`
    /// (including its preview) reads the body and labels; `apply --new` files.
    /// `resolve` reads the decision even as a preview, but a recording run that
    /// is not attended, or names an unknown effect, refuses before any forge
    /// call, so it must not be turned into a mode error first (exit 5/2 stay).
    /// `--prepare` is read-only like `--dry-run`, and `--confirmation` refuses
    /// a dispatched or keyless run itself (exit 5), so neither is gated here;
    /// `--attended-session` (#16032) refuses a dispatched run itself too.
    pub(crate) fn reaches_forge(&self) -> bool {
        match self {
            OperatorDecisionCommand::Validate { .. } => false,
            OperatorDecisionCommand::Apply { new, dry_run, .. } => !(*new && *dry_run),
            OperatorDecisionCommand::Resolve {
                effect,
                dry_run,
                prepare,
                confirmation,
                attended_session,
                ..
            } => {
                crate::operator_decision::resolution::Effect::parse(effect).is_ok()
                    && (*dry_run
                        || *prepare
                        || confirmation.is_some()
                        || *attended_session
                        || crate::operator_decision::resolve::require_attended().is_ok())
            }
        }
    }

    /// See [`OperatorDecisionCli::edits_marker`].
    pub(crate) fn edits_marker(&self) -> bool {
        match self {
            OperatorDecisionCommand::Apply { new, dry_run, .. } => !new && !dry_run,
            OperatorDecisionCommand::Validate { .. } | OperatorDecisionCommand::Resolve { .. } => {
                false
            }
        }
    }

    /// Never returns: exits with the command's own code.
    pub(crate) fn run(self, writer: WorkflowWriter) -> Result<()> {
        let mut out = std::io::stdout();
        let mut err = std::io::stderr();
        let code = match self {
            OperatorDecisionCommand::Validate { input } => match read_input(&input) {
                Ok(text) => validate_cmd(&text, &mut out, &mut err),
                Err(e) => {
                    eprintln!("ERROR: {e}");
                    cli::exit::USAGE
                }
            },
            OperatorDecisionCommand::Apply {
                issue,
                new,
                title,
                input,
                also_label,
                remove_label,
                dry_run,
                repo,
            } => {
                let target = match (new, issue, title) {
                    (true, _, Some(title)) => Target::New { title },
                    (false, Some(n), _) => Target::Existing(n),
                    _ => {
                        eprintln!("ERROR: pass an ISSUE number, or --new --title TEXT");
                        std::process::exit(cli::exit::USAGE);
                    }
                };
                match read_input(&input) {
                    Ok(text) => {
                        let mut forge = writer.forge(default_repo_root(), repo);
                        let req = ApplyRequest {
                            target,
                            also_labels: also_label,
                            remove_labels: remove_label,
                            dry_run,
                        };
                        let code = apply(&mut forge, &text, &req, &mut out, &mut err);
                        // #12027: best-effort, never the exit code.
                        crate::operator_decision::cli::journal_applied(&req, code);
                        code
                    }
                    Err(e) => {
                        eprintln!("ERROR: {e}");
                        cli::exit::USAGE
                    }
                }
            }
            OperatorDecisionCommand::Resolve {
                issue,
                option,
                from,
                effect,
                release,
                dry_run,
                prepare,
                confirmation,
                attended_session,
                round,
                question,
                repo,
            } => {
                if let Some(path) = confirmation {
                    run_resolve_attested(writer, path, &mut out, &mut err)
                } else if attended_session {
                    match session_from(round, question) {
                        Ok(session) => match (issue, option, from) {
                            (Some(n), Some(opt), None) => run_resolve_session(
                                writer,
                                SessionForm::Single {
                                    issue: n,
                                    option: &opt,
                                    repo: repo.as_deref(),
                                },
                                &effect,
                                release,
                                &session,
                                &mut out,
                                &mut err,
                            ),
                            (None, None, Some(path)) => run_resolve_session(
                                writer,
                                SessionForm::Batch { from: &path },
                                &effect,
                                release,
                                &session,
                                &mut out,
                                &mut err,
                            ),
                            _ => {
                                eprintln!(
                                    "ERROR: pass an ISSUE and --option ID, or --from FILE|- (not both)"
                                );
                                cli::exit::USAGE
                            }
                        },
                        Err(why) => {
                            eprintln!("ERROR: {why}");
                            cli::exit::USAGE
                        }
                    }
                } else {
                    match (issue, option, from) {
                        (Some(n), Some(opt), None) if prepare => {
                            run_prepare(writer, n, opt, &effect, release, repo, &mut out, &mut err)
                        }
                        (Some(n), Some(opt), None) => run_resolve(
                            writer, n, opt, &effect, release, dry_run, repo, &mut out, &mut err,
                        ),
                        (None, None, Some(path)) if prepare => {
                            run_prepare_batch(writer, path, &effect, release, &mut out, &mut err)
                        }
                        (None, None, Some(path)) => run_resolve_batch(
                            writer, path, &effect, release, dry_run, &mut out, &mut err,
                        ),
                        _ => {
                            eprintln!(
                                "ERROR: pass an ISSUE and --option ID, or --from FILE|- (not both)"
                            );
                            cli::exit::USAGE
                        }
                    }
                }
            }
        };
        std::process::exit(code)
    }
}

/// The forge an attended `resolve` write goes through (#17347). The repository
/// the receipt names, the write-scope check, and the write itself are bound
/// to one `OWNER/REPO`: an omitted `repo` is resolved here once and pinned, so
/// `GH_REPO`/`LOOM_REPO` can never send the write elsewhere. The no-workspace
/// waiver is only for a target the operator named (`explicit`); an inferred
/// one keeps full `origin` + managed scope.
fn attended_forge(
    writer: &WorkflowWriter,
    root: &Path,
    repo: Option<String>,
    explicit: bool,
) -> crate::operator_decision::cli::GhForge {
    let named = repo.filter(|r| !r.trim().is_empty());
    let pinned = match named {
        Some(r) => Some(r),
        None => writer
            .clone()
            .forge(root.to_path_buf(), None)
            .repo()
            .ok()
            .map(|r| r.to_ascii_lowercase()),
    };
    let forge = writer
        .clone()
        .forge(root.to_path_buf(), pinned)
        .with_call_site("operator_decision.resolve");
    if explicit {
        forge.with_attended_explicit_repo()
    } else {
        forge
    }
}

/// The `resolve` shim: parse the effect, insist on an attended session unless
/// this is a read-only `--dry-run`, and confirm by having the operator type the
/// option id.
#[allow(clippy::too_many_arguments)]
fn run_resolve(
    writer: WorkflowWriter,
    issue: u64,
    option: String,
    effect: &str,
    release: bool,
    dry_run: bool,
    repo: Option<String>,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> i32 {
    use crate::operator_decision::{resolution::Effect, resolve};
    let effect = match Effect::parse(effect) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("ERROR: {e}");
            return cli::exit::USAGE;
        }
    };
    if !dry_run {
        if let Err(why) = resolve::require_attended() {
            eprint!(
                "{}",
                unattended_refusal(
                    why,
                    ResolveForm::Single {
                        issue,
                        option: &option,
                        repo: repo.as_deref(),
                    },
                    effect.as_str(),
                    release,
                )
            );
            return resolve::UNATTENDED;
        }
    }
    let root = default_repo_root();
    let policy = crate::comment_trust::TrustPolicy::for_root(&root);
    let explicit = repo.as_deref().is_some_and(|r| !r.trim().is_empty());
    let mut forge = attended_forge(&writer, &root, repo, explicit);
    let req = resolve::ResolveRequest {
        issue,
        option,
        effect,
        release,
        dry_run,
    };
    let mut confirm = |expected: &str| {
        eprint!("Type the option id `{expected}` to record this resolution: ");
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).is_ok() && line.trim() == expected
    };
    resolve::resolve(&mut forge, &policy, &req, &mut confirm, out, err)
}

/// The batch `resolve` shim (#15108): parse the effect, insist on an attended
/// session (checked ONCE, before the slate is read) unless this is a
/// read-only `--dry-run`, parse the `owner/repo#issue=option` lines, and
/// confirm the whole reviewed batch with one typed `resolve <N>`.
fn run_resolve_batch(
    writer: WorkflowWriter,
    from: PathBuf,
    effect: &str,
    release: bool,
    dry_run: bool,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> i32 {
    use crate::operator_decision::{resolution::Effect, resolve};
    let effect = match Effect::parse(effect) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("ERROR: {e}");
            return cli::exit::USAGE;
        }
    };
    if !dry_run {
        if let Err(why) = resolve::require_attended() {
            eprint!(
                "{}",
                unattended_refusal(
                    why,
                    ResolveForm::Batch { from: &from },
                    effect.as_str(),
                    release,
                )
            );
            return resolve::UNATTENDED;
        }
    }
    let text = match read_input(&from) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("ERROR: {e}");
            return cli::exit::USAGE;
        }
    };
    let items = match resolve::parse_items(&text) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("ERROR: --from: {e}");
            return cli::exit::USAGE;
        }
    };
    let root = default_repo_root();
    let policy = crate::comment_trust::TrustPolicy::for_root(&root);
    let mut forge_for = |repo: &str| -> Box<dyn resolve::ResolveForge> {
        Box::new(
            writer
                .clone()
                .forge(root.clone(), Some(repo.to_string()))
                .with_call_site("operator_decision.resolve")
                .with_attended_explicit_repo(),
        )
    };
    let req = resolve::BatchRequest {
        items,
        effect,
        release,
        dry_run,
    };
    let mut confirm = |expected: &str| {
        eprint!("Type `{expected}` to record these resolutions: ");
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).is_ok() && line.trim() == expected
    };
    resolve::resolve_batch(&mut forge_for, &policy, &req, &mut confirm, out, err)
}

/// `--prepare` on the single form (#15384): review the issue and print its
/// one-item slate. Needs no terminal; records nothing but the nonce.
#[allow(clippy::too_many_arguments)]
fn run_prepare(
    writer: WorkflowWriter,
    issue: u64,
    option: String,
    effect: &str,
    release: bool,
    repo: Option<String>,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> i32 {
    let effect = match Effect::parse(effect) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("ERROR: {e}");
            return cli::exit::USAGE;
        }
    };
    let root = default_repo_root();
    let repo = match writer.clone().forge(root.clone(), repo).repo() {
        Ok(r) => r.to_ascii_lowercase(),
        Err(e) => {
            let _ = writeln!(err, "operator-decision: could not determine the repository: {e}");
            return cli::exit::FORGE;
        }
    };
    let item = resolve::ResolveItem {
        repo,
        issue,
        option,
    };
    run_prepare_items(writer, &root, vec![item], effect, release, out, err)
}

/// `--prepare --from` (#15384): review the slate file and print its items.
fn run_prepare_batch(
    writer: WorkflowWriter,
    from: PathBuf,
    effect: &str,
    release: bool,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> i32 {
    let effect = match Effect::parse(effect) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("ERROR: {e}");
            return cli::exit::USAGE;
        }
    };
    let text = match read_input(&from) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("ERROR: {e}");
            return cli::exit::USAGE;
        }
    };
    let items = match resolve::parse_items(&text) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("ERROR: --from: {e}");
            return cli::exit::USAGE;
        }
    };
    let root = default_repo_root();
    run_prepare_items(writer, &root, items, effect, release, out, err)
}

/// The shared half of both `--prepare` forms (#15384): the nonce ledger, a
/// note when no key could ever verify a confirmation, then the review.
fn run_prepare_items(
    writer: WorkflowWriter,
    root: &Path,
    items: Vec<resolve::ResolveItem>,
    effect: Effect,
    release: bool,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> i32 {
    use crate::operator_decision::attest;
    if attest::TrustedKey::from_config(&crate::config_resolver::resolve_effective_config(root))
        .is_none()
    {
        let _ = writeln!(
            err,
            "operator-decision: no trusted client key is configured ({KEY_CONFIG_PATH}), so a \
             --confirmation over this slate cannot verify until one is named"
        );
    }
    let store = match attest::NonceStore::open() {
        Ok(s) => s,
        Err(why) => {
            let _ = writeln!(err, "operator-decision: REFUSED - {why}; nothing was recorded");
            return cli::exit::REFUSED;
        }
    };
    let policy = crate::comment_trust::TrustPolicy::for_root(root);
    let mut forge_for = |repo: &str| -> Box<dyn resolve::ResolveForge> {
        Box::new(
            writer
                .clone()
                .forge(root.to_path_buf(), Some(repo.to_string()))
                .with_call_site("operator_decision.resolve"),
        )
    };
    resolve::prepare(
        &mut forge_for,
        &policy,
        &resolve::PrepareRequest {
            items,
            effect,
            release,
        },
        &store,
        attest::now_unix(),
        out,
        err,
    )
}

/// `--confirmation` (#15384): a dispatched run is refused before the
/// attestation is read; with no trusted client key the path is disabled and
/// the refusal is the terminal path's; otherwise the attestation is verified,
/// its nonce taken, and the attested items recorded.
fn run_resolve_attested(
    writer: WorkflowWriter,
    path: PathBuf,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> i32 {
    use crate::operator_decision::attest;
    if let Err(why) = resolve::require_not_dispatched() {
        eprint!("{}", unattended_refusal_head(why));
        return resolve::UNATTENDED;
    }
    let root = default_repo_root();
    let effective = crate::config_resolver::resolve_effective_config(&root);
    let Some(key) = attest::TrustedKey::from_config(&effective) else {
        eprint!("{}", no_trusted_key_refusal(resolve::require_attended().err()));
        return resolve::UNATTENDED;
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("ERROR: --confirmation {}: {e}", path.display());
            return cli::exit::USAGE;
        }
    };
    let att = match attest::parse_attestation(&text) {
        Ok(a) => a,
        Err(why) => {
            let _ = writeln!(
                err,
                "operator-decision: REFUSED - the attestation does not parse: {why}; nothing \
                 was recorded"
            );
            return cli::exit::REFUSED;
        }
    };
    let store = match attest::NonceStore::open() {
        Ok(s) => s,
        Err(why) => {
            let _ = writeln!(err, "operator-decision: REFUSED - {why}; nothing was recorded");
            return cli::exit::REFUSED;
        }
    };
    let policy = crate::comment_trust::TrustPolicy::for_root(&root);
    // The slate records only a repository name, not whether the operator named
    // it. The checkout's own inferred repository therefore keeps full scope;
    // any other repository on the slate could only have been named.
    let inferred = {
        writer
            .clone()
            .forge(root.clone(), None)
            .repo()
            .ok()
            .map(|r| r.to_ascii_lowercase())
    };
    let mut forge_for = |repo: &str| -> Box<dyn resolve::ResolveForge> {
        let explicit = inferred
            .as_deref()
            .is_none_or(|i| !i.eq_ignore_ascii_case(repo));
        Box::new(attended_forge(&writer, &root, Some(repo.to_string()), explicit))
    };
    let checker = attest::Checker {
        key: &key,
        store: &store,
    };
    resolve::resolve_attested(&mut forge_for, &policy, &checker, &att, attest::now_unix(), out, err)
}

/// `--round` / `--question` as a [`resolve::Session`]: both present (clap
/// insists on that too) and both ids a marker can carry.
fn session_from(
    round: Option<String>,
    question: Option<String>,
) -> Result<resolve::Session, String> {
    let (Some(round), Some(question)) = (round, question) else {
        return Err("--attended-session needs a --round and a --question".to_string());
    };
    resolve::Session::new(&round, &question)
}

/// What a `--attended-session` run resolves: the single or the batch form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionForm<'a> {
    /// `resolve <ISSUE> --option <ID>`.
    Single {
        issue: u64,
        option: &'a str,
        repo: Option<&'a str>,
    },
    /// `resolve --from <FILE|->`.
    Batch { from: &'a Path },
}

impl SessionForm<'_> {
    /// The slate always names a repository. Only a batch item or a single
    /// item with an explicit `--repo` may use it as the forge override.
    fn explicit_repo(self, item_repo: &str) -> Option<&str> {
        match self {
            Self::Single { repo, .. } if repo.is_none_or(|r| r.trim().is_empty()) => None,
            _ => Some(item_repo),
        }
    }
}

/// `--attended-session` (#16032), either form: a dispatched run is refused
/// before anything is read (the same gate as `--confirmation`); then the
/// items are reviewed and recorded with no terminal and no key, every
/// receipt carrying the session's round and question.
#[allow(clippy::too_many_arguments)]
fn run_resolve_session(
    writer: WorkflowWriter,
    form: SessionForm<'_>,
    effect: &str,
    release: bool,
    session: &resolve::Session,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> i32 {
    use crate::operator_decision::{resolution::Effect, resolve};
    if let Err(why) = resolve::require_not_dispatched() {
        eprint!("{}", unattended_refusal_head(why));
        return resolve::UNATTENDED;
    }
    let effect = match Effect::parse(effect) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("ERROR: {e}");
            return cli::exit::USAGE;
        }
    };
    let root = default_repo_root();
    let items = match form {
        SessionForm::Single {
            issue,
            option,
            repo,
        } => {
            let repo = match writer
                .clone()
                .forge(root.clone(), repo.map(str::to_string))
                .repo()
            {
                Ok(r) => r.to_ascii_lowercase(),
                Err(e) => {
                    let _ =
                        writeln!(err, "operator-decision: could not determine the repository: {e}");
                    return cli::exit::FORGE;
                }
            };
            vec![resolve::ResolveItem {
                repo,
                issue,
                option: option.to_string(),
            }]
        }
        SessionForm::Batch { from } => {
            let text = match read_input(from) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("ERROR: {e}");
                    return cli::exit::USAGE;
                }
            };
            match resolve::parse_items(&text) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("ERROR: --from: {e}");
                    return cli::exit::USAGE;
                }
            }
        }
    };
    let policy = crate::comment_trust::TrustPolicy::for_root(&root);
    let mut forge_for = |repo: &str| -> Box<dyn resolve::ResolveForge> {
        let explicit = form.explicit_repo(repo).is_some();
        Box::new(attended_forge(&writer, &root, Some(repo.to_string()), explicit))
    };
    resolve::resolve_session(
        &mut forge_for,
        &policy,
        &resolve::SessionRequest {
            items,
            effect,
            release,
        },
        session,
        out,
        err,
    )
}

/// What a `--from -` slate is reprinted as: a recording run needs the
/// terminal on stdin for its confirmation.
const STDIN_SLATE_PLACEHOLDER: &str = "<slate-file>";

/// The `resolve` invocation a no-terminal refusal reprints for the operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolveForm<'a> {
    /// `resolve <ISSUE> --option <ID>`.
    Single {
        issue: u64,
        option: &'a str,
        repo: Option<&'a str>,
    },
    /// `resolve --from <FILE|->`.
    Batch { from: &'a Path },
}

impl ResolveForm<'_> {
    /// `--from -`: the slate came from stdin, which a recording run cannot
    /// also use for its typed confirmation.
    fn reads_stdin(self) -> bool {
        matches!(self, Self::Batch { from } if from == Path::new("-"))
    }

    /// The command line to paste into a terminal, rebuilt from the arguments
    /// the operator gave.
    fn command(self, effect: &str, release: bool) -> String {
        let mut cmd = String::from("loom-daemon operator-decision resolve");
        match self {
            Self::Single {
                issue,
                option,
                repo,
            } => {
                cmd.push_str(&format!(" {issue} --option {}", shell_quote(option)));
                if let Some(repo) = repo {
                    cmd.push_str(&format!(" --repo {}", shell_quote(repo)));
                }
            }
            Self::Batch { from } => {
                let from = if self.reads_stdin() {
                    shell_quote(STDIN_SLATE_PLACEHOLDER)
                } else {
                    shell_quote(&from.to_string_lossy())
                };
                cmd.push_str(&format!(" --from {from}"));
            }
        }
        cmd.push_str(&format!(" --effect {effect}"));
        if release {
            cmd.push_str(" --release");
        }
        cmd
    }
}

/// The first line of every unattended `resolve` refusal: the refusal itself,
/// with its cause. A dispatched run gets this line and nothing else.
fn unattended_refusal_head(why: Unattended) -> String {
    format!("operator-decision: REFUSED - an operator resolution is an attended action: {why}\n")
}

/// The stderr text of an unattended `resolve` refusal (#15973). A dispatched
/// run gets the bare refusal alone — it must not be coached — while a shell
/// with no terminal also gets the fix: the exact command to paste into a
/// terminal, rebuilt from the arguments the operator gave.
fn unattended_refusal(
    why: Unattended,
    form: ResolveForm<'_>,
    effect: &str,
    release: bool,
) -> String {
    let mut text = unattended_refusal_head(why);
    if let Unattended::NoTerminal = why {
        text.push_str(
            "operator-decision: this shell has no terminal on stdin/stderr, so the attended \
             check cannot pass here. An agent harness's shell passthrough (for example a `!` \
             prefix) runs commands without a terminal. Paste this exact command into a separate \
             terminal window, in the same checkout, to record the resolution:\n",
        );
        text.push_str(&format!("  {}\n", form.command(effect, release)));
        if form.reads_stdin() {
            text.push_str(
                "operator-decision: `--from -` reads the slate from stdin, but a recording run \
                 needs the terminal on stdin for its typed confirmation: save the slate to a \
                 file and pass its path in place of the placeholder.\n",
            );
        }
    }
    text
}

/// The stderr text of a `--confirmation` run with no trusted client key
/// configured (#15384): the attested path is disabled, so the terminal path is
/// the only one. `unattended` is what the terminal gate said about this
/// session — `None` when it would pass, so the caller is told to type the
/// confirmation instead.
fn no_trusted_key_refusal(unattended: Option<Unattended>) -> String {
    let mut text = format!(
        "operator-decision: REFUSED - no trusted client key is configured \
         ({KEY_CONFIG_PATH} in .loom/config.json), so a --confirmation attestation cannot be \
         verified: the terminal path is the only one\n"
    );
    match unattended {
        None => text.push_str(
            "operator-decision: this session has a terminal: run the same resolve without \
             --confirmation and type the confirmation\n",
        ),
        Some(why) => {
            text.push_str(&unattended_refusal_head(why));
            if let Unattended::NoTerminal = why {
                text.push_str(
                    "operator-decision: this shell has no terminal on stdin/stderr. An agent \
                     harness's shell passthrough (for example a `!` prefix) runs commands \
                     without a terminal. Paste the resolve into a separate terminal window, in \
                     the same checkout: `resolve <ISSUE> --option <ID>` for one issue, \
                     `resolve --from <slate-file>` for a batch, and type the confirmation \
                     there.\n",
                );
            }
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attended_session_preserves_whether_the_operator_named_the_repository() {
        let single = |repo| SessionForm::Single {
            issue: 7,
            option: "a",
            repo,
        };
        let item_repo = "acme/widgets";
        assert_eq!(single(None).explicit_repo(item_repo), None);
        assert_eq!(single(Some(" ")).explicit_repo(item_repo), None);
        assert_eq!(single(Some("Acme/Widgets")).explicit_repo(item_repo), Some(item_repo));
        let batch = SessionForm::Batch {
            from: Path::new("-"),
        };
        assert_eq!(batch.explicit_repo(item_repo), Some(item_repo));
    }

    const NO_TERMINAL_CAUSE: &str = "operator-decision: REFUSED - an operator resolution is an \
                                    attended action: stdin/stderr is not a terminal: an operator \
                                    must run this interactively\n";

    fn single<'a>(option: &'a str, repo: Option<&'a str>) -> ResolveForm<'a> {
        ResolveForm::Single {
            issue: 454,
            option,
            repo,
        }
    }

    #[test]
    fn a_no_terminal_refusal_names_the_cause_the_passthrough_and_the_command() {
        let text = unattended_refusal(Unattended::NoTerminal, single("a", None), "proceed", false);
        assert!(text.starts_with(NO_TERMINAL_CAUSE), "{text}");
        assert!(text.contains("shell passthrough"), "{text}");
        assert!(text.contains("Paste this"), "{text}");
        assert!(
            text.contains(
                "\n  loom-daemon operator-decision resolve 454 --option 'a' --effect proceed\n"
            ),
            "{text}"
        );
        assert!(!text.contains("--release"), "{text}");
    }

    #[test]
    fn a_no_terminal_refusal_reproduces_release_and_repo() {
        let text = unattended_refusal(
            Unattended::NoTerminal,
            single("a", Some("Acme/Widgets")),
            "reject",
            true,
        );
        assert!(
            text.contains(
                "\n  loom-daemon operator-decision resolve 454 --option 'a' --repo 'Acme/Widgets' \
                 --effect reject --release\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn a_no_terminal_batch_refusal_reproduces_the_slate_path() {
        let text = unattended_refusal(
            Unattended::NoTerminal,
            ResolveForm::Batch {
                from: Path::new("/tmp/slate r21.txt"),
            },
            "proceed",
            true,
        );
        assert!(text.starts_with(NO_TERMINAL_CAUSE), "{text}");
        assert!(text.contains("shell passthrough"), "{text}");
        assert!(
            text.contains(
                "\n  loom-daemon operator-decision resolve --from '/tmp/slate r21.txt' --effect \
                 proceed --release\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn a_stdin_slate_is_reprinted_as_a_file_placeholder() {
        let text = unattended_refusal(
            Unattended::NoTerminal,
            ResolveForm::Batch {
                from: Path::new("-"),
            },
            "proceed",
            false,
        );
        assert!(text.contains("--from '<slate-file>' --effect proceed\n"), "{text}");
        assert!(!text.contains("--from '-'"), "{text}");
        assert!(text.contains("stdin"), "{text}");
    }

    #[test]
    fn a_dispatched_refusal_is_the_bare_refusal() {
        let text = unattended_refusal(
            Unattended::Dispatched("LOOM_SWEEP_ID"),
            ResolveForm::Batch {
                from: Path::new("-"),
            },
            "proceed",
            true,
        );
        assert_eq!(
            text,
            "operator-decision: REFUSED - an operator resolution is an attended action: \
             LOOM_SWEEP_ID is set: this is a dispatched run, not an attended session\n"
        );
    }

    #[test]
    fn a_reprinted_command_quotes_what_the_shell_would_read_differently() {
        let text =
            unattended_refusal(Unattended::NoTerminal, single("it's", None), "proceed", false);
        assert!(text.contains("--option 'it'\\''s'"), "{text}");
    }

    /// `loom-daemon operator-decision resolve <args>` as the binary parses it.
    fn resolve_args(args: &[&str]) -> Result<OperatorDecisionCommand, clap::Error> {
        use crate::cli::script_ports::ScriptPortCommand;
        use crate::cli::Commands;
        let argv: Vec<String> = std::iter::once("loom-daemon")
            .chain(["operator-decision", "resolve"])
            .chain(args.iter().copied())
            .map(String::from)
            .collect();
        let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        crate::cli::whole_cli_parse::try_parse_cli(&refs).map(|cli| match cli.command {
            Some(Commands::ScriptPorts(ScriptPortCommand::OperatorDecision(cmd))) => cmd,
            _ => panic!("not operator-decision"),
        })
    }

    #[test]
    fn prepare_and_confirmation_parse_and_conflict_with_what_they_replace() {
        for args in [
            vec!["7", "--option", "a", "--prepare"],
            vec![
                "7",
                "--option",
                "a",
                "--prepare",
                "--release",
                "--effect",
                "proceed",
            ],
            vec!["--from", "slate.txt", "--prepare"],
            vec!["--from", "-", "--prepare", "--effect", "defer"],
            vec!["--confirmation", "att.txt"],
        ] {
            assert!(resolve_args(&args).is_ok(), "{args:?}");
        }
        for args in [
            vec!["7", "--option", "a", "--prepare", "--dry-run"],
            vec![
                "7",
                "--option",
                "a",
                "--prepare",
                "--confirmation",
                "att.txt",
            ],
            vec!["--confirmation", "att.txt", "7", "--option", "a"],
            vec!["--confirmation", "att.txt", "--effect", "reject"],
            vec!["--confirmation", "att.txt", "--release"],
            vec!["--confirmation", "att.txt", "--repo", "o/r"],
            vec!["--confirmation", "att.txt", "--from", "s.txt"],
            vec!["--confirmation", "att.txt", "--dry-run"],
            vec!["--prepare"],
        ] {
            assert!(resolve_args(&args).is_err(), "{args:?}");
        }
    }

    /// Both new modes refuse for themselves (exit 5) rather than being turned
    /// into a mode error before they run (#15384).
    #[test]
    fn a_prepare_or_confirmation_run_reaches_the_forge_gate() {
        let prepare = resolve_args(&["7", "--option", "a", "--prepare"]).unwrap();
        assert!(prepare.reaches_forge());
        let batch = resolve_args(&["--from", "s.txt", "--prepare"]).unwrap();
        assert!(batch.reaches_forge());
        let confirmation = resolve_args(&["--confirmation", "att.txt"]).unwrap();
        assert!(confirmation.reaches_forge());
    }

    #[test]
    fn a_keyless_confirmation_is_refused_as_the_terminal_path_is() {
        let text = no_trusted_key_refusal(Some(Unattended::NoTerminal));
        assert!(text.contains("no trusted client key is configured"), "{text}");
        assert!(text.contains(KEY_CONFIG_PATH), "{text}");
        assert!(text.starts_with("operator-decision: REFUSED - "), "{text}");
        assert!(text.contains(NO_TERMINAL_CAUSE.trim_end()), "{text}");
        assert!(text.contains("resolve <ISSUE> --option <ID>"), "{text}");
        assert!(text.contains("resolve --from <slate-file>"), "{text}");

        let text = no_trusted_key_refusal(None);
        assert!(text.contains("run the same resolve without --confirmation"), "{text}");
        assert!(!text.contains("no terminal"), "{text}");

        let text = no_trusted_key_refusal(Some(Unattended::Dispatched("LOOM_SWEEP_ID")));
        assert!(text.contains("LOOM_SWEEP_ID is set"), "{text}");
        assert!(!text.contains("Paste"), "a dispatched run is not coached: {text}");
    }

    /// `--attended-session` (#16032) parses in both forms, needs both ids,
    /// and replaces the read-only and attested modes.
    #[test]
    fn an_attended_session_parses_needs_its_ids_and_replaces_the_other_modes() {
        for args in [
            vec![
                "7",
                "--option",
                "a",
                "--attended-session",
                "--round",
                "20261126-r21",
                "--question",
                "r21-od1",
            ],
            vec![
                "7",
                "--option",
                "a",
                "--attended-session",
                "--round",
                "r",
                "--question",
                "q",
                "--release",
                "--repo",
                "o/r",
            ],
            vec![
                "--from",
                "slate.txt",
                "--attended-session",
                "--round",
                "r",
                "--question",
                "q",
                "--effect",
                "defer",
            ],
            vec![
                "--from",
                "-",
                "--attended-session",
                "--round",
                "r",
                "--question",
                "q",
            ],
        ] {
            assert!(resolve_args(&args).is_ok(), "{args:?}");
        }
        for args in [
            vec!["7", "--option", "a", "--attended-session"],
            vec!["7", "--option", "a", "--attended-session", "--round", "r"],
            vec![
                "7",
                "--option",
                "a",
                "--attended-session",
                "--question",
                "q",
            ],
            vec!["7", "--option", "a", "--round", "r", "--question", "q"],
            vec!["7", "--option", "a", "--round", "r"],
            vec![
                "--from",
                "s.txt",
                "--attended-session",
                "--round",
                "r",
                "--question",
                "q",
                "--dry-run",
            ],
            vec![
                "7",
                "--option",
                "a",
                "--attended-session",
                "--round",
                "r",
                "--question",
                "q",
                "--prepare",
            ],
            vec![
                "--confirmation",
                "att.txt",
                "--attended-session",
                "--round",
                "r",
                "--question",
                "q",
            ],
            vec![
                "7",
                "--option",
                "a",
                "--prepare",
                "--attended-session",
                "--round",
                "r",
                "--question",
                "q",
            ],
            vec!["--attended-session", "--round", "r", "--question", "q"],
        ] {
            assert!(resolve_args(&args).is_err(), "{args:?}");
        }
    }

    /// `--attended-session` refuses a dispatched run itself (exit 5) rather
    /// than being turned into a mode error before it runs (#16032).
    #[test]
    fn an_attended_session_run_reaches_the_forge_gate() {
        let single = resolve_args(&[
            "7",
            "--option",
            "a",
            "--attended-session",
            "--round",
            "r",
            "--question",
            "q",
        ])
        .unwrap();
        assert!(single.reaches_forge());
        let batch = resolve_args(&[
            "--from",
            "s.txt",
            "--attended-session",
            "--round",
            "r",
            "--question",
            "q",
        ])
        .unwrap();
        assert!(batch.reaches_forge());
    }

    #[test]
    fn session_ids_come_from_the_flags_or_name_what_is_wrong() {
        let s = session_from(Some(" 20261126-r21 ".into()), Some("r21-od1".into())).unwrap();
        assert_eq!((s.round.as_str(), s.question.as_str()), ("20261126-r21", "r21-od1"));
        for (round, question) in [(None, Some("q".to_string())), (Some("r".to_string()), None)] {
            let err = session_from(round, question).unwrap_err();
            assert!(err.contains("--attended-session needs a --round and a --question"), "{err}");
        }
        let err = session_from(Some("r21 od1".into()), Some("q".into())).unwrap_err();
        assert!(err.contains("not a valid round id"), "{err}");
    }
}
