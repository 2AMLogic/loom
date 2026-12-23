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
//! disk in the daemon's reconciled workspace. Its tick ties it to the commit it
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
//! | `3` | refused: this is a private-clone session, which has no daemon control socket. The first stdout line is `LOOM-MAIN-CI-WATCH REFUSED pr=<N> head=<sha> reason=host_checkout_required`, and the dispatcher places the retry on a host checkout ([`placement`]) |

use anyhow::Result;

use crate::main_ci_watch::placement;
use crate::main_ci_watch::record::{Store, Watch};
use crate::types::{Request, Response};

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

/// How a registration that was not an error ended.
#[derive(Debug, PartialEq, Eq)]
enum Registration {
    /// The daemon acknowledged the watch on its own store.
    Registered,
    /// Nothing was written: only a host checkout can register it.
    HostCheckoutRequired,
}

impl MainCiWatchCommand {
    pub(crate) async fn run(self) -> Result<()> {
        match self {
            MainCiWatchCommand::Register(args) => args.run().await,
            MainCiWatchCommand::List => list(),
            MainCiWatchCommand::Tick => tick_once(),
        }
    }
}

/// The calling checkout's identity for registration, or its store for local
/// inspection and manual reconciliation.
fn workspace_root() -> std::path::PathBuf {
    crate::forge_cmd::canonical_repo_root(None)
}

impl RegisterArgs {
    async fn run(self) -> Result<()> {
        let (pr, head) = (self.pr, self.head.trim().to_owned());
        let private = placement::private_seat(|name| std::env::var_os(name));
        match self
            .run_at(&workspace_root(), &super::common::resolve_socket_path()?, private)
            .await?
        {
            Registration::Registered => Ok(()),
            Registration::HostCheckoutRequired => {
                println!("{}", placement::refusal_line(pr, &head));
                eprintln!(
                    "main CI watch registration refused: {}",
                    placement::HOST_CHECKOUT_CONTAINMENT_NOTE
                );
                std::process::exit(placement::REFUSED_EXIT);
            }
        }
    }

    /// Register over `socket`. `private` says this is a private-clone
    /// session, where an absent control socket is a placement miss rather
    /// than a daemon that is down.
    async fn run_at(
        self,
        root: &std::path::Path,
        socket: &std::path::Path,
        private: bool,
    ) -> Result<Registration> {
        use super::common::{query_daemon_bounded, resolve_dispatch_ack_timeout};
        let repo = crate::release_resolve::host::repo_slug(root)
            .ok_or_else(|| anyhow::anyhow!("cannot identify this checkout's GitHub origin"))?;
        anyhow::ensure!(
            self.repo
                .as_ref()
                .is_none_or(|r| r.trim().eq_ignore_ascii_case(&repo)),
            "requested repository does not match this checkout's origin {repo}"
        );
        if let Err(reason) = crate::issue_state_read::client::check_socket_trust(socket, root) {
            if private {
                return Ok(Registration::HostCheckoutRequired);
            }
            anyhow::bail!("main CI watch registration refused: {reason}");
        }
        let head = self.head.trim();
        let request = Request::RegisterMainCiWatch {
            repo: repo.clone(),
            pr: self.pr,
            head: head.into(),
            by: self.by,
        };
        match query_daemon_bounded(socket, &request, resolve_dispatch_ack_timeout()).await? {
            Response::MainCiWatchRegistered {
                repo: confirmed,
                pr,
                head: pinned,
                state,
                root,
            } if repo.eq_ignore_ascii_case(&confirmed) && pr == self.pr && pinned == head => {
                println!(
                    "LOOM-MAIN-CI-WATCH REGISTERED pr={pr} head={pinned} state={state} root={}",
                    root.display()
                );
                Ok(Registration::Registered)
            }
            Response::Error { message } => {
                anyhow::bail!("main CI watch registration refused: {message}")
            }
            _ => anyhow::bail!("daemon did not acknowledge this repository, PR and head"),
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
                .map(|r| r
                    .iter()
                    .map(|c| c.context.as_str())
                    .collect::<Vec<_>>()
                    .join(","))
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
            required: Some(vec![crate::forge_wait_checks::requirements::RequiredCheck {
                context: "CI Result".into(),
                app_id: None,
            }]),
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

    #[tokio::test]
    #[serial_test::serial]
    async fn separate_clone_and_linked_worktree_receive_a_daemon_store_receipt() {
        use crate::test_git_helpers::run as git;
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let dir = tempfile::tempdir().unwrap();
        let owner = dir.path().join("owner");
        let gh = dir.path().join("forge");
        let head = "a".repeat(40);
        std::fs::write(&gh, format!(r#"#!/bin/sh
case "$*" in
    *"/pulls/"*) printf 'HTTP/2 200 OK\r\n\r\n'; echo '{{"merged":false,"state":"open","head":{{"sha":"{head}"}},"base":{{"ref":"main"}}}}' ;;
    *) exit 1 ;;
esac
"#)).unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
        let fixture = crate::write_scope_test_support::WritableRoot::register_with_gh(&owner, &gh);
        git(&owner, &["commit", "--allow-empty", "-m", "fixture"]);
        git(dir.path(), &["clone", "--local", "owner", "worker"]);
        let worker = dir.path().join("worker");
        git(
            &worker,
            &[
                "remote",
                "set-url",
                "origin",
                &format!("https://github.com/{}.git", fixture.repo),
            ],
        );
        git(&owner, &["worktree", "add", "--detach", "../linked", "HEAD"]);
        let socket = dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        let owner_root = owner.clone();
        let gh = fixture.gh.clone();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut frame = String::new();
                BufReader::new(&mut stream)
                    .read_line(&mut frame)
                    .await
                    .unwrap();
                let Request::RegisterMainCiWatch { repo, pr, head, by } =
                    serde_json::from_str(&frame).unwrap()
                else {
                    panic!("wrong request")
                };
                let reply = crate::main_ci_watch::registration::register_for_roots(
                    std::slice::from_ref(&owner_root),
                    &gh,
                    &repo,
                    pr,
                    &head,
                    &by,
                )
                .unwrap_or_else(|message| Response::Error { message });
                stream
                    .write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes())
                    .await
                    .unwrap();
            }
        });
        let args = |pr| RegisterArgs {
            pr,
            head: head.clone(),
            by: "champion".into(),
            repo: None,
        };
        for (cwd, pr) in [(&worker, 7), (&dir.path().join("linked"), 8)] {
            let root = crate::forge_cmd::canonical_repo_root(Some(cwd));
            let done = args(pr).run_at(&root, &socket, false).await.unwrap();
            assert_eq!(done, Registration::Registered);
            assert_eq!(Store::for_root(&owner).load(pr).unwrap().head, head);
        }
        server.await.unwrap();
        assert!(Store::for_root(&worker).all().is_empty());
        assert!(args(9).run_at(&worker, &socket, false).await.is_err());
        assert!(Store::for_root(&owner).load(9).is_none());

        // #16710: a private seat has no control socket. That is a typed
        // placement refusal there and an ordinary error on a host checkout
        // whose daemon is down; neither writes a watch anywhere.
        let absent = dir.path().join("absent.sock");
        let refused = args(10).run_at(&worker, &absent, true).await.unwrap();
        assert_eq!(refused, Registration::HostCheckoutRequired);
        assert!(args(10).run_at(&worker, &absent, false).await.is_err());
        assert!(Store::for_root(&owner).load(10).is_none());
        assert!(Store::for_root(&worker).all().is_empty());
        assert_eq!(
            placement::refusal_line(10, &head),
            format!("LOOM-MAIN-CI-WATCH REFUSED pr=10 head={head} reason=host_checkout_required")
        );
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
