//! `accounts session start|stop|status --provider claude|opencode` (issues
//! #14371 and #14370) and `accounts list --provider claude|opencode`: the
//! per-seat Claude and OpenCode session container surfaces. Kept out of
//! `accounts_session.rs`, whose Codex lifecycle (profile directories, hooks,
//! private clones) a seat shares none of. The two kinds differ only in their
//! lifecycle and status types, which [`SeatLifecycle`] and [`SeatStatus`] wrap
//! so that one driver serves both; the provider parser is the one place that
//! knows OpenCode is not a pool account.
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Result};
use serde::Serialize;

use crate::tokens_pool::account_registry::AccountProvider;
use crate::tokens_pool::claude_seat::{self, ClaudeSeatLifecycle, SeatStatus as ClaudeSeatStatus};
use crate::tokens_pool::opencode_seat::{
    self, OpenCodeSeatLifecycle, SeatStatus as OpenCodeSeatStatus,
};
use crate::tokens_pool::session_image::SessionImageConfig;
use crate::tokens_pool::session_lifecycle::{ProcessContainerRunner, DEFAULT_SESSION_IMAGE};

/// The per-seat runtimes a seat-aware command routes to: every provider the
/// seat-aware vocabulary names except Codex, whose lifecycle is
/// `accounts_session.rs`'s own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SeatProvider {
    Claude,
    OpenCode,
}

impl SeatProvider {
    /// Resolve a `--provider` value: `Ok(Some(..))` for a seat runtime,
    /// `Ok(None)` for Codex (the default, which every caller handles itself),
    /// and an error listing the vocabulary for anything else.
    ///
    /// OpenCode is matched before the pool vocabulary is parsed, since it has
    /// no pool [`AccountProvider`] to be (issue #16095): one parser, so no
    /// caller can check the pool first and reject `"opencode"` as unknown.
    pub(crate) fn parse_non_codex(provider: &str) -> Result<Option<Self>> {
        if provider.eq_ignore_ascii_case(opencode_seat::RUNTIME) {
            return Ok(Some(Self::OpenCode));
        }
        match provider.parse::<AccountProvider>() {
            Ok(AccountProvider::Claude) => Ok(Some(Self::Claude)),
            Ok(AccountProvider::Codex) => Ok(None),
            Err(_) => {
                bail!("invalid provider {provider:?}; expected one of: {}", accepted_providers())
            }
        }
    }

    /// Why `session start --private-clone` is refused for this seat.
    pub(crate) fn private_clone_refusal(self) -> &'static str {
        match self {
            Self::Claude => {
                "--private-clone is Codex-only; a Claude seat mounts its own state directory"
            }
            Self::OpenCode => {
                "--private-clone is Codex-only; an OpenCode seat mounts its own state directories"
            }
        }
    }

    /// What `accounts list` says when the kind has nothing to list.
    fn empty_list_message(self) -> &'static str {
        match self {
            Self::Claude => "No Claude accounts in the token pool.",
            Self::OpenCode => "No OpenCode seats registered.",
        }
    }

    /// The seat-state root, or the message that says the seats are disabled.
    fn seat_root(self) -> Result<PathBuf> {
        let (root, name, env) = match self {
            Self::Claude => (claude_seat::seat_root(), "Claude", claude_seat::SEAT_ROOT_ENV),
            Self::OpenCode => {
                (opencode_seat::seat_root(), "OpenCode", opencode_seat::SEAT_ROOT_ENV)
            }
        };
        root.ok_or_else(|| anyhow!("{name} seats are disabled: {env} is set but empty"))
    }
}

/// The `--provider` names the seat-aware commands accept, comma-separated in
/// the wording of `InvalidAccountProvider`: every pool [`AccountProvider`]
/// plus the OpenCode seat runtime, which has no pool account to be.
fn accepted_providers() -> String {
    let mut names: Vec<String> = AccountProvider::ALL
        .iter()
        .map(ToString::to_string)
        .collect();
    names.push(opencode_seat::RUNTIME.to_string());
    names.join(", ")
}

/// The operator-facing actions a seat supports.
pub(crate) enum Op {
    Start {
        name: String,
        image: Option<String>,
        mount_workspace: Option<PathBuf>,
    },
    Stop {
        name: String,
        force: bool,
    },
    Status {
        name: String,
    },
}

/// `accounts session start|stop|status --provider <seat>`.
pub(crate) fn run(provider: SeatProvider, op: Op, workspace: PathBuf, json: bool) -> Result<()> {
    let root = provider.seat_root()?;
    // Invalid `accounts.session` config refuses outright: a seat created from
    // the stock image because its override failed to parse would be a
    // fail-open (#14019). The operator's explicit `--image` beats the
    // configured override, which beats the stock image.
    let session_config = crate::tokens_pool::session_image::read_session_image_config(&workspace)?;
    let (explicit_image, mount_workspace) = match &op {
        Op::Start {
            image,
            mount_workspace,
            ..
        } => (image.clone(), mount_workspace.clone()),
        _ => (None, None),
    };
    let image = explicit_image.or_else(|| session_config.image.clone());
    let lifecycle = SeatLifecycle::new(provider, workspace, root, image.clone(), session_config);
    let status = match op {
        Op::Start { name, .. } => {
            if let Err(error) = crate::tokens_pool::operator_interrupt::install() {
                eprintln!("note: Ctrl-C will not reach the `docker` command ({error:#})");
            }
            if lifecycle.status(&name)?.common().container_id.is_none() {
                crate::tokens_pool::docker_cli::ensure_image_for_operator(
                    image.as_deref().unwrap_or(DEFAULT_SESSION_IMAGE),
                )?;
            }
            lifecycle.start(&name, mount_workspace.as_deref())?
        }
        Op::Stop { name, force } => lifecycle.stop(&name, force)?,
        Op::Status { name } => lifecycle.status(&name)?,
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&status)?);
    } else {
        println!("{}", status.status_line());
    }
    Ok(())
}

/// `accounts list --provider <seat>`: one line per pool account (Claude,
/// whose unregistered accounts are listed too, as having no seat) or per
/// registered seat (OpenCode, which has no pool of unregistered accounts),
/// showing the seat's runtime and image (#14371 AC8, #14370). Read-only;
/// starts nothing.
pub(crate) fn list(provider: SeatProvider, workspace: PathBuf, json: bool) -> Result<()> {
    let root = provider.seat_root()?;
    let session_config = crate::tokens_pool::session_image::read_session_image_config(&workspace)?;
    let seats = SeatLifecycle::new(provider, workspace, root, None, session_config).list()?;
    if json {
        println!("{}", serde_json::to_string_pretty(&seats)?);
    } else if seats.is_empty() {
        println!("{}", provider.empty_list_message());
    } else {
        for seat in &seats {
            println!("{}", seat.list_line());
        }
    }
    Ok(())
}

/// The per-seat lifecycle behind a [`SeatProvider`], over each kind's own
/// status type.
enum SeatLifecycle {
    Claude(ClaudeSeatLifecycle<ProcessContainerRunner>),
    OpenCode(OpenCodeSeatLifecycle<ProcessContainerRunner>),
}

impl SeatLifecycle {
    /// A lifecycle for `workspace` whose creates use `image` (the resolved
    /// `--image` or configured override) and the resolved `accounts.session`
    /// settings.
    fn new(
        provider: SeatProvider,
        workspace: PathBuf,
        root: PathBuf,
        image: Option<String>,
        config: SessionImageConfig,
    ) -> Self {
        match provider {
            SeatProvider::Claude => Self::Claude(
                ClaudeSeatLifecycle::new(workspace, root, ProcessContainerRunner, image)
                    .with_session_config(Some(config)),
            ),
            SeatProvider::OpenCode => Self::OpenCode(
                OpenCodeSeatLifecycle::new(workspace, root, ProcessContainerRunner, image)
                    .with_session_config(Some(config)),
            ),
        }
    }

    fn status(&self, name: &str) -> Result<SeatStatus> {
        Ok(match self {
            Self::Claude(lifecycle) => SeatStatus::Claude(lifecycle.status(name)?),
            Self::OpenCode(lifecycle) => SeatStatus::OpenCode(lifecycle.status(name)?),
        })
    }

    fn start(&self, name: &str, workspace: Option<&Path>) -> Result<SeatStatus> {
        Ok(match self {
            Self::Claude(lifecycle) => SeatStatus::Claude(lifecycle.start(name, workspace)?),
            Self::OpenCode(lifecycle) => SeatStatus::OpenCode(lifecycle.start(name, workspace)?),
        })
    }

    fn stop(&self, name: &str, force: bool) -> Result<SeatStatus> {
        Ok(match self {
            Self::Claude(lifecycle) => SeatStatus::Claude(lifecycle.stop(name, force)?),
            Self::OpenCode(lifecycle) => SeatStatus::OpenCode(lifecycle.stop(name, force)?),
        })
    }

    fn list(&self) -> Result<Vec<SeatStatus>> {
        Ok(match self {
            Self::Claude(lifecycle) => lifecycle
                .list()?
                .into_iter()
                .map(SeatStatus::Claude)
                .collect(),
            Self::OpenCode(lifecycle) => lifecycle
                .list()?
                .into_iter()
                .map(SeatStatus::OpenCode)
                .collect(),
        })
    }
}

/// One seat's status, whichever kind reported it. Serialized as the kind's own
/// document, so `--json` output does not change with the wrapping.
#[derive(Serialize)]
#[serde(untagged)]
enum SeatStatus {
    Claude(ClaudeSeatStatus),
    OpenCode(OpenCodeSeatStatus),
}

impl SeatStatus {
    /// The fields both kinds report alike.
    fn common(&self) -> Common<'_> {
        match self {
            Self::Claude(status) => Common {
                name: &status.name,
                running: status.running,
                restarting: status.restarting,
                runtime: status.runtime,
                containment: status.containment,
                container_name: &status.container_name,
                container_id: status.container_id.as_deref(),
                started_at: status.started_at.as_deref(),
                image: status.image.as_deref(),
                seat_registered: status.seat_registered,
                workspace: status.workspace.as_deref(),
            },
            Self::OpenCode(status) => Common {
                name: &status.name,
                running: status.running,
                restarting: status.restarting,
                runtime: status.runtime,
                containment: status.containment,
                container_name: &status.container_name,
                container_id: status.container_id.as_deref(),
                started_at: status.started_at.as_deref(),
                image: status.image.as_deref(),
                seat_registered: status.seat_registered,
                workspace: status.workspace.as_deref(),
            },
        }
    }

    /// The text form of one `accounts list` row: a registered seat names its
    /// container's runtime, containment shape and image; an unregistered
    /// account (a Claude pool account not yet started, which dispatches on
    /// the host or per-sweep) says it has no seat.
    fn list_line(&self) -> String {
        let common = self.common();
        match self {
            Self::Claude(status) if !status.seat_registered => format!(
                "{}: no seat (runtime={}, host or per-sweep dispatch)",
                common.name, common.runtime
            ),
            _ => registered_row(&common),
        }
    }

    /// The text form of one status line: the shared prefix, the kind's own
    /// fields, then registration, workspace and the kind's trailing fields.
    fn status_line(&self) -> String {
        let common = self.common();
        let (fields, tail) = match self {
            Self::Claude(status) => (
                format!(
                    "claude_home={}, mount={}",
                    status.claude_home.display(),
                    status.mount_path
                ),
                String::new(),
            ),
            Self::OpenCode(status) => (
                format!(
                    "data_home={}, config_home={}, mount={}+{}",
                    status.data_dir.display(),
                    status.config_dir.display(),
                    status.data_mount,
                    status.config_mount
                ),
                format!(", login={}", login_state(status)),
            ),
        };
        format!(
            "{}: {} (runtime={}, containment={}, container={}, id={}, image={}, started_at={}, \
             {}, seat_registered={}, workspace={}{})",
            common.name,
            seat_state_label(common.running, common.restarting),
            common.runtime,
            common.containment,
            common.container_name,
            common.container_id.unwrap_or("-"),
            common.image.unwrap_or("-"),
            common.started_at.unwrap_or("-"),
            fields,
            common.seat_registered,
            common
                .workspace
                .map_or_else(|| "-".to_string(), |w| w.display().to_string()),
            tail,
        )
    }
}

/// The fields both seat kinds' status carry alike: all the shared text forms
/// print, borrowed from one status.
struct Common<'a> {
    name: &'a str,
    running: bool,
    restarting: bool,
    runtime: &'static str,
    containment: &'static str,
    container_name: &'a str,
    container_id: Option<&'a str>,
    started_at: Option<&'a str>,
    image: Option<&'a str>,
    seat_registered: bool,
    workspace: Option<&'a Path>,
}

/// The one-word state of a seat. `restarting` is checked before `running`,
/// as `tokens_pool::seat::start_container` checks it (#16155): Docker reports
/// `Running=true, Restarting=true` while backing off a crashed container, and
/// a seat status forwards both booleans as-is, so a crash-looping seat must
/// not read as `running`.
fn seat_state_label(running: bool, restarting: bool) -> &'static str {
    if restarting {
        "restarting"
    } else if running {
        "running"
    } else {
        "stopped"
    }
}

/// The text form of a registered seat's `accounts list` row.
fn registered_row(seat: &Common<'_>) -> String {
    format!(
        "{}: {} (runtime={}, containment={}, container={}, image={})",
        seat.name,
        seat_state_label(seat.running, seat.restarting),
        seat.runtime,
        seat.containment,
        seat.container_name,
        seat.image.unwrap_or("-"),
    )
}

/// Whether an OpenCode seat holds a login yet, by presence only: `auth.json`
/// is never read here, so the status line stays secret-free. The file lives at
/// `<data_home>/opencode/auth.json` once `opencode auth login` has run inside
/// the container.
fn login_state(status: &OpenCodeSeatStatus) -> &'static str {
    if status.data_dir.join("opencode").join("auth.json").is_file() {
        "present"
    } else {
        "none (run `opencode auth login` inside the container)"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claude_seat(registered: bool, running: bool, image: Option<&str>) -> SeatStatus {
        SeatStatus::Claude(ClaudeSeatStatus {
            schema_version: 1,
            runtime: "claude",
            containment: "claude-session",
            name: "alice".into(),
            container_name: "loom-claude-session-alice".into(),
            running,
            restarting: false,
            container_id: running.then(|| "abc".to_string()),
            started_at: None,
            image: image.map(str::to_string),
            claude_home: PathBuf::from("/seats/alice/home"),
            mount_path: "/home/loom/.claude",
            seat_registered: registered,
            workspace: None,
        })
    }

    /// An OpenCode seat whose data home is `data`; `login` plants the
    /// `auth.json` a logged-in seat holds.
    fn opencode_seat(
        data: &Path,
        registered: bool,
        running: bool,
        image: Option<&str>,
        login: bool,
    ) -> SeatStatus {
        if login {
            let auth = data.join("opencode/auth.json");
            std::fs::create_dir_all(auth.parent().unwrap()).unwrap();
            std::fs::write(&auth, "{}").unwrap();
        }
        SeatStatus::OpenCode(OpenCodeSeatStatus {
            schema_version: 1,
            runtime: "opencode",
            containment: "opencode-session",
            name: "alice".into(),
            container_name: "loom-opencode-session-alice".into(),
            running,
            restarting: false,
            container_id: running.then(|| "abc".to_string()),
            started_at: None,
            image: image.map(str::to_string),
            data_dir: data.to_path_buf(),
            data_mount: "/home/loom/.loom-opencode-seat/data",
            config_dir: PathBuf::from("/seats/alice/config"),
            config_mount: "/home/loom/.loom-opencode-seat/config",
            seat_registered: registered,
            workspace: None,
        })
    }

    /// A crash-looping seat: Docker reports both flags while it backs off.
    fn restarting(mut seat: SeatStatus) -> SeatStatus {
        match &mut seat {
            SeatStatus::Claude(status) => status.restarting = true,
            SeatStatus::OpenCode(status) => status.restarting = true,
        }
        seat
    }

    #[test]
    fn a_known_provider_resolves_to_its_seat_or_codex() {
        for (provider, seat) in [
            ("claude", SeatProvider::Claude),
            ("opencode", SeatProvider::OpenCode),
            // No pool provider spells OpenCode, so its name is matched
            // literally, case-insensitively.
            ("OpenCode", SeatProvider::OpenCode),
        ] {
            assert_eq!(SeatProvider::parse_non_codex(provider).unwrap(), Some(seat));
        }
        assert_eq!(SeatProvider::parse_non_codex("codex").unwrap(), None);
    }

    #[test]
    fn an_unknown_provider_is_rejected_in_the_vocabulary_the_seat_commands_accept() {
        for typo in ["opencdoe", "", "Claude"] {
            assert_eq!(
                SeatProvider::parse_non_codex(typo).unwrap_err().to_string(),
                format!(r#"invalid provider {typo:?}; expected one of: claude, codex, opencode"#)
            );
        }
    }

    #[test]
    fn a_registered_seat_row_names_runtime_containment_and_image() {
        let data = tempfile::tempdir().unwrap();
        assert_eq!(
            claude_seat(true, true, Some("ghcr.io/x/loom-worker-session@sha256:1")).list_line(),
            "alice: running (runtime=claude, containment=claude-session, \
             container=loom-claude-session-alice, image=ghcr.io/x/loom-worker-session@sha256:1)"
        );
        assert_eq!(
            opencode_seat(
                data.path(),
                true,
                true,
                Some("ghcr.io/x/session-opencode@sha256:1"),
                false
            )
            .list_line(),
            "alice: running (runtime=opencode, containment=opencode-session, \
             container=loom-opencode-session-alice, image=ghcr.io/x/session-opencode@sha256:1)"
        );
    }

    #[test]
    fn a_stopped_seat_shows_no_image_rather_than_a_stale_one() {
        let data = tempfile::tempdir().unwrap();
        let claude = claude_seat(true, false, None).list_line();
        let opencode = opencode_seat(data.path(), true, false, None, false).list_line();
        assert!(
            claude.contains("stopped (runtime=claude") && claude.ends_with("image=-)"),
            "{claude}"
        );
        assert!(
            opencode.contains("stopped (runtime=opencode") && opencode.ends_with("image=-)"),
            "{opencode}"
        );
    }

    #[test]
    fn an_unregistered_account_is_listed_as_having_no_seat() {
        let line = claude_seat(false, false, None).list_line();
        assert!(line.starts_with("alice: no seat"), "{line}");
        assert!(!line.contains("containment="), "{line}");
    }

    #[test]
    fn a_crash_looping_seat_reads_restarting_not_running() {
        // Docker reports `Running=true, Restarting=true` while backing off a
        // crashed container (#16155); the label agrees with
        // `tokens_pool::seat::start_container`.
        assert_eq!(seat_state_label(true, true), "restarting");
        assert_eq!(seat_state_label(true, false), "running");
        assert_eq!(seat_state_label(false, false), "stopped");
        let data = tempfile::tempdir().unwrap();
        let claude = restarting(claude_seat(true, true, None)).list_line();
        let opencode = restarting(opencode_seat(data.path(), true, true, None, false)).list_line();
        assert!(claude.starts_with("alice: restarting ("), "{claude}");
        assert!(opencode.starts_with("alice: restarting ("), "{opencode}");
    }

    #[test]
    fn a_status_line_keeps_each_runtimes_fields() {
        assert_eq!(
            claude_seat(true, true, Some("img:1")).status_line(),
            "alice: running (runtime=claude, containment=claude-session, \
             container=loom-claude-session-alice, id=abc, image=img:1, started_at=-, \
             claude_home=/seats/alice/home, mount=/home/loom/.claude, seat_registered=true, \
             workspace=-)"
        );
        let data = tempfile::tempdir().unwrap();
        assert_eq!(
            opencode_seat(data.path(), true, true, None, true).status_line(),
            format!(
                "alice: running (runtime=opencode, containment=opencode-session, \
                 container=loom-opencode-session-alice, id=abc, image=-, started_at=-, \
                 data_home={}, config_home=/seats/alice/config, \
                 mount=/home/loom/.loom-opencode-seat/data+/home/loom/.loom-opencode-seat/config, \
                 seat_registered=true, workspace=-, login=present)",
                data.path().display()
            )
        );
    }

    #[test]
    fn a_wrapped_status_serializes_as_its_kinds_own_document() {
        let data = tempfile::tempdir().unwrap();
        let seats = [
            claude_seat(true, true, None),
            opencode_seat(data.path(), true, true, None, false),
        ];
        let documents: Vec<String> = seats
            .iter()
            .map(|seat| serde_json::to_string(seat).unwrap())
            .collect();
        assert!(
            documents[0].starts_with("{\"schema_version\":1,\"runtime\":\"claude\","),
            "{}",
            documents[0]
        );
        assert!(
            documents[1].starts_with("{\"schema_version\":1,\"runtime\":\"opencode\","),
            "{}",
            documents[1]
        );
    }

    #[test]
    fn the_label_keys_match_the_claude_seat_keys() {
        // One label vocabulary for every seat kind, so a reader never needs
        // to know which runtime it is inspecting.
        assert_eq!(
            crate::tokens_pool::opencode_seat::RUNTIME_LABEL,
            crate::tokens_pool::claude_seat::RUNTIME_LABEL
        );
        assert_eq!(
            crate::tokens_pool::opencode_seat::CONTAINMENT_LABEL,
            crate::tokens_pool::claude_seat::CONTAINMENT_LABEL
        );
        assert_ne!(
            crate::tokens_pool::opencode_seat::CONTAINMENT,
            crate::tokens_pool::claude_seat::CONTAINMENT
        );
        assert_eq!(crate::tokens_pool::opencode_seat::ACTIVE_ENV, "LOOM_OPENCODE_SEAT_ACTIVE");
    }

    #[test]
    fn login_state_is_presence_only() {
        let data = tempfile::tempdir().unwrap();
        let SeatStatus::OpenCode(logged_in) = opencode_seat(data.path(), true, true, None, true)
        else {
            panic!("fixture is an OpenCode seat")
        };
        let data = tempfile::tempdir().unwrap();
        let SeatStatus::OpenCode(logged_out) = opencode_seat(data.path(), true, true, None, false)
        else {
            panic!("fixture is an OpenCode seat")
        };
        assert_eq!(login_state(&logged_in), "present");
        assert!(login_state(&logged_out).starts_with("none"));
    }

    #[test]
    fn each_runtimes_operator_messages_keep_their_wording() {
        for (provider, refusal, empty) in [
            (
                SeatProvider::Claude,
                "--private-clone is Codex-only; a Claude seat mounts its own state directory",
                "No Claude accounts in the token pool.",
            ),
            (
                SeatProvider::OpenCode,
                "--private-clone is Codex-only; an OpenCode seat mounts its own state directories",
                "No OpenCode seats registered.",
            ),
        ] {
            assert_eq!(provider.private_clone_refusal(), refusal);
            assert_eq!(provider.empty_list_message(), empty);
        }
    }
}
