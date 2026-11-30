//! `loom-daemon operator-decision` (#9344): clap shim over
//! [`crate::operator_decision`], which documents the contract and the
//! exit codes. Lives here, not in `main.rs`, for the frozen-`main.rs` reason
//! `PremiseCheckArgs` gives.

use crate::operator_decision::cli::{
    self, apply, default_repo_root, read_input, validate_cmd, ApplyRequest, Target, WorkflowWriter,
};
use crate::operator_decision::resolve::Unattended;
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
    Resolve {
        /// Issue whose published decision is being resolved.
        #[arg(value_name = "ISSUE", required_unless_present = "from")]
        issue: Option<u64>,

        /// The approved option's `id` from the decision block.
        #[arg(long, value_name = "ID", required_unless_present = "from")]
        option: Option<String>,

        /// Batch mode (#15108): a file of `owner/repo#issue=option` lines
        /// (blank lines and `#` comments ignored; `-` reads stdin, which only
        /// works with `--dry-run` — a recording run needs the terminal on
        /// stdin for its confirmation). Every item is reviewed, ONE typed
        /// confirmation (`resolve <reviewed count>`) records them all.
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
}

/// Run the operator-decision action through the one shared handler.
///
/// # Errors
/// Whatever the handler returns; it exits the process with its own code.
pub fn handle_operator_decision_command(cli: OperatorDecisionCli) -> Result<()> {
    let writer = WorkflowWriter::for_tools(cli.reaches_forge())?;
    cli.command.run(writer)
}

impl OperatorDecisionCommand {
    /// Whether this invocation can reach the forge. `validate` and
    /// `apply --new --dry-run` render offline; an existing-issue `apply`
    /// (including its preview) reads the body and labels; `apply --new` files.
    /// `resolve` reads the decision even as a preview, but a recording run that
    /// is not attended, or names an unknown effect, refuses before any forge
    /// call, so it must not be turned into a mode error first (exit 5/2 stay).
    pub(crate) fn reaches_forge(&self) -> bool {
        match self {
            OperatorDecisionCommand::Validate { .. } => false,
            OperatorDecisionCommand::Apply { new, dry_run, .. } => !(*new && *dry_run),
            OperatorDecisionCommand::Resolve {
                effect, dry_run, ..
            } => {
                crate::operator_decision::resolution::Effect::parse(effect).is_ok()
                    && (*dry_run || crate::operator_decision::resolve::require_attended().is_ok())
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
                repo,
            } => match (issue, option, from) {
                (Some(n), Some(opt), None) => {
                    run_resolve(writer, n, opt, &effect, release, dry_run, repo, &mut out, &mut err)
                }
                (None, None, Some(path)) => {
                    run_resolve_batch(writer, path, &effect, release, dry_run, &mut out, &mut err)
                }
                _ => {
                    eprintln!("ERROR: pass an ISSUE and --option ID, or --from FILE|- (not both)");
                    cli::exit::USAGE
                }
            },
        };
        std::process::exit(code)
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
    let mut forge = writer
        .forge(root, repo)
        .with_call_site("operator_decision.resolve");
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
                .forge(root.clone(), Some(repo.to_string()))
                .with_call_site("operator_decision.resolve"),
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
    let mut text = format!(
        "operator-decision: REFUSED - an operator resolution is an attended action: {why}\n"
    );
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
