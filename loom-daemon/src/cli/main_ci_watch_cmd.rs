//! `loom-daemon main-ci-watch` — register a protected merge, inspect the
//! watches, or run one pass by hand (#16710).
//!
//! `register` is the one call Champion's protected-merge path makes before
//! the merge:
//!
//! ```bash
//! loom-daemon main-ci-watch register --pr 16710 --head <full-sha>
//! ```
//!
//! Exit 0 means, and only means, that a watch for `<pr>` at `<head>` is on
//! disk in this workspace and the daemon's tick will tie it to the commit it
//! lands as. Everything else — a usage error (clap's 2), a head that is not
//! the PR's current head, a PR that cannot be read, a workspace that is not
//! a GitHub checkout — exits non-zero having written nothing, so the caller
//! keeps the PR on hold rather than merging unwatched.
//!
//! | Exit | Meaning |
//! |---|---|
//! | `0` | registered (or already registered at exactly this head) |
//! | `1` | refused: the reason is on stderr |
//! | `2` | usage |

use anyhow::Result;

use crate::main_ci_watch::record::{Store, Watch};
use crate::main_ci_watch::tick::{self, Registered};

/// One `main-ci-watch` verb.
#[derive(clap::Subcommand)]
pub(crate) enum MainCiWatchCommand {
    /// Register a protected merge for the post-merge main-CI watch (#16710).
    /// Exit 0 once the watch for `--pr` at `--head` is on disk; the PR must
    /// be at exactly that head. Idempotent for the same head.
    Register(RegisterArgs),
    /// Print every stored watch of this workspace, one line each. Always exit 0.
    List,
    /// Run one pass of the watch over this workspace now, exactly as the
    /// daemon's tick does. Always exit 0; the log says what each watch did.
    Tick,
}

#[derive(clap::Args)]
pub(crate) struct RegisterArgs {
    /// The PR about to merge through the protected path.
    #[arg(long, value_name = "N")]
    pr: u64,
    /// The admitted PR head: the full 40-character commit SHA Champion
    /// vouched for. The landed commit is tied to exactly this head.
    #[arg(long, value_name = "SHA")]
    head: String,
    /// Target repository; defaults to the checkout's. A value that is not
    /// this checkout's repository is refused: the watch is stored where the
    /// daemon that reads this checkout will find it.
    #[arg(long, value_name = "OWNER/REPO")]
    repo: Option<String>,
    /// Who is registering — a role name or `human`.
    #[arg(long, value_name = "ROLE", default_value = "champion")]
    by: String,
}

impl MainCiWatchCommand {
    pub(crate) fn run(self) -> Result<()> {
        match self {
            MainCiWatchCommand::Register(args) => args.run(),
            MainCiWatchCommand::List => list(),
            MainCiWatchCommand::Tick => tick_once(),
        }
    }
}

/// The workspace root a registration belongs to: the canonical main
/// checkout, never a linked worktree, so the daemon's tick — which visits
/// registered roots — reads what a role running in a worktree wrote.
fn workspace_root() -> std::path::PathBuf {
    crate::forge_cmd::canonical_repo_root(None)
}

impl RegisterArgs {
    /// Never returns: exits with the command's own code.
    fn run(self) -> Result<()> {
        let root = workspace_root();
        let gh_bin = std::path::PathBuf::from(crate::gh_invocation::gh_bin());
        let Some(mut forge) = crate::main_ci_watch::forge::GhForge::resolve(&gh_bin, &root) else {
            eprintln!(
                "LOOM-MAIN-CI-WATCH REFUSED reason=no_github_repository root={} — the watch \
                 needs a GitHub checkout whose repository can be named",
                root.display()
            );
            std::process::exit(1);
        };
        let nwo = forge.nwo().to_string();
        if let Some(repo) = &self.repo {
            if !repo.trim().eq_ignore_ascii_case(&nwo) {
                eprintln!(
                    "LOOM-MAIN-CI-WATCH REFUSED reason=other_repository --repo {repo} is not \
                     this checkout's repository ({nwo})"
                );
                std::process::exit(1);
            }
        }
        let store = Store::for_root(&root);
        match tick::register(
            &mut forge,
            &store,
            &nwo,
            self.pr,
            self.head.trim(),
            &self.by,
            chrono::Utc::now(),
        ) {
            Ok(Registered::New(w)) | Ok(Registered::Already(w)) => {
                println!(
                    "LOOM-MAIN-CI-WATCH REGISTERED pr={} head={} state={} root={}",
                    w.pr,
                    w.head,
                    w.state.token(),
                    root.display()
                );
                std::process::exit(0);
            }
            Err(why) => {
                eprintln!("LOOM-MAIN-CI-WATCH REFUSED reason=registration {why}");
                std::process::exit(1);
            }
        }
    }
}

/// One line per stored watch, oldest PR first.
fn list() -> Result<()> {
    let store = Store::for_root(&workspace_root());
    let watches = store.all();
    if watches.is_empty() {
        println!("LOOM-MAIN-CI-WATCH LIST none");
        return Ok(());
    }
    for w in watches {
        println!("LOOM-MAIN-CI-WATCH WATCH {}", render(&w));
    }
    Ok(())
}

/// A watch on one line: every field an operator needs to know where it
/// stands without opening the record.
#[must_use]
pub(crate) fn render(w: &Watch) -> String {
    let dash = |on: Option<String>| on.unwrap_or_else(|| "-".to_string());
    format!(
        "pr={} repo={} state={} head={} landed={} base={} required={} failed={} revert_pr={} \
         revert_head={} revert_commit={} registered_at={} updated_at={} detail={}",
        w.pr,
        w.repo,
        w.state.token(),
        w.head,
        w.landed.as_ref().map_or("-", |l| l.commit.as_str()),
        w.landed.as_ref().map_or("-", |l| l.base.as_str()),
        dash(
            w.landed
                .as_ref()
                .and_then(|l| l.required.as_ref())
                .map(|r| r.join(","))
        ),
        dash(w.landed.as_ref().map(|l| l.failed.join(","))),
        dash(
            w.revert
                .as_ref()
                .and_then(|r| r.pr)
                .map(|pr| pr.to_string())
        ),
        w.revert
            .as_ref()
            .and_then(|r| r.head.as_deref())
            .unwrap_or("-"),
        w.revert
            .as_ref()
            .and_then(|r| r.commit.as_deref())
            .unwrap_or("-"),
        w.registered_at,
        w.updated_at,
        w.detail.as_deref().unwrap_or("-"),
    )
}

fn tick_once() -> Result<()> {
    let root = workspace_root();
    let gh_bin = std::path::PathBuf::from(crate::gh_invocation::gh_bin());
    crate::main_ci_watch::reconcile(&gh_bin, &root);
    println!("LOOM-MAIN-CI-WATCH TICK root={}", root.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::main_ci_watch::record::{Landed, Revert};

    #[test]
    fn a_watch_reprints_every_field_on_one_line() {
        let mut w =
            Watch::registered("o/r", 7, &"a".repeat(40), "champion", "2026-12-03T23:00:00Z")
                .unwrap();
        let line = render(&w);
        assert!(line.contains("pr=7 repo=o/r state=registered"));
        assert!(line.contains("landed=- base=- required=- failed=-"));
        assert!(line.contains("revert_pr=- revert_head=- revert_commit=-"));
        assert!(line.ends_with("detail=-"));

        w.state = crate::main_ci_watch::record::WatchState::Reverting;
        w.landed = Some(Landed {
            commit: "b".repeat(40),
            merged_at: "2026-12-04T00:00:00Z".into(),
            tied_at: "2026-12-04T00:10:00Z".into(),
            base: "main".into(),
            required: Some(vec!["CI Result".into()]),
            required_failures: 0,
            failed: vec!["CI Result".into()],
        });
        w.revert = Some(Revert::new("loom/revert/pr-7-b".into(), "2026-12-04T00:30:00Z".into()));
        w.detail = Some("x".into());
        let line = render(&w);
        assert!(line.contains("state=reverting"));
        assert!(line.contains(&format!("landed={}", "b".repeat(40))));
        assert!(line.contains("base=main required=CI Result failed=CI Result"));
        assert!(line.contains("revert_pr=- revert_head=- revert_commit=-"));
        assert!(!line.contains('\n'), "one line");
    }

    #[test]
    fn the_verbs_parse_as_top_level_commands() {
        use crate::cli::script_ports::ScriptPortCommand;
        use crate::cli::{whole_cli_parse::try_parse_cli, Commands};
        let parsed = |args: &[&str]| {
            matches!(
                try_parse_cli(args),
                Ok(clap_cli) if matches!(
                    clap_cli.command,
                    Some(Commands::ScriptPorts(ScriptPortCommand::MainCiWatch(_)))
                )
            )
        };
        // The one line Champion's protected-merge path runs before merging.
        assert!(parsed(&[
            "loom-daemon",
            "main-ci-watch",
            "register",
            "--pr",
            "16710",
            "--head",
            &"a".repeat(40)
        ]));
        assert!(parsed(&["loom-daemon", "main-ci-watch", "list"]));
        assert!(parsed(&["loom-daemon", "main-ci-watch", "tick"]));
        // A missing head is clap's usage error (exit 2), never a registration.
        assert!(try_parse_cli(&["loom-daemon", "main-ci-watch", "register", "--pr", "7"]).is_err());
        assert!(try_parse_cli(&["loom-daemon", "main-ci-watch"]).is_err());
    }
}
