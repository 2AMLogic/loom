//! `accounts session start|stop|status --provider opencode` (issue #14370):
//! the per-seat OpenCode session container surface. Kept out of
//! `accounts_session.rs`, whose Codex lifecycle (profile directories, hooks,
//! private clones) an OpenCode seat shares none of, and beside the Claude
//! seat surface (`accounts_session_claude.rs`), whose shape it follows.
use std::path::PathBuf;

use anyhow::{bail, Result};

use crate::tokens_pool::opencode_seat::{
    seat_root, OpenCodeSeatLifecycle, SeatStatus, SEAT_ROOT_ENV,
};
use crate::tokens_pool::session_lifecycle::{ProcessContainerRunner, DEFAULT_SESSION_IMAGE};

/// `Ok(true)` when `--provider` names OpenCode. Unlike the Claude predicate
/// this never fails: the provider vocabulary (`AccountProvider`) has no
/// OpenCode member — a seat has no pool account to be — so the name is
/// matched literally, and anything else falls through to the Codex/Claude
/// paths, which report an unknown provider in their own words.
#[must_use]
pub(crate) fn is_opencode(provider: &str) -> bool {
    provider.eq_ignore_ascii_case(crate::tokens_pool::opencode_seat::RUNTIME)
}

/// The operator-facing actions an OpenCode seat supports.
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

pub(crate) fn run(op: Op, workspace: PathBuf, json: bool) -> Result<()> {
    let Some(root) = seat_root() else {
        bail!("OpenCode seats are disabled: {} is set but empty", SEAT_ROOT_ENV);
    };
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
    let lifecycle =
        OpenCodeSeatLifecycle::new(workspace, root, ProcessContainerRunner, image.clone())
            .with_session_config(Some(session_config));
    let status = match op {
        Op::Start { name, .. } => {
            if let Err(error) = crate::tokens_pool::operator_interrupt::install() {
                eprintln!("note: Ctrl-C will not reach the `docker` command ({error:#})");
            }
            if lifecycle.status(&name)?.container_id.is_none() {
                crate::tokens_pool::docker_cli::ensure_image_for_operator(
                    image.as_deref().unwrap_or(DEFAULT_SESSION_IMAGE),
                )?;
            }
            lifecycle.start(&name, mount_workspace.as_deref())?
        }
        Op::Stop { name, force } => lifecycle.stop(&name, force)?,
        Op::Status { name } => lifecycle.status(&name)?,
    };
    print_status(&status, json)
}

/// `accounts list --provider opencode`: one line per registered seat, showing
/// its runtime and image (#14370). Read-only; starts nothing. An OpenCode
/// seat has no pool of unregistered accounts, so only registered seats are
/// listed.
pub(crate) fn list(workspace: PathBuf, json: bool) -> Result<()> {
    let Some(root) = seat_root() else {
        bail!("OpenCode seats are disabled: {} is set but empty", SEAT_ROOT_ENV);
    };
    let session_config = crate::tokens_pool::session_image::read_session_image_config(&workspace)?;
    let lifecycle = OpenCodeSeatLifecycle::new(workspace, root, ProcessContainerRunner, None)
        .with_session_config(Some(session_config));
    let seats = lifecycle.list()?;
    if json {
        println!("{}", serde_json::to_string_pretty(&seats)?);
    } else if seats.is_empty() {
        println!("No OpenCode seats registered.");
    } else {
        for seat in &seats {
            println!("{}", list_line(seat));
        }
    }
    Ok(())
}

/// The text form of one `accounts list` row: the seat's runtime, containment
/// shape, container and image.
fn list_line(seat: &SeatStatus) -> String {
    format!(
        "{}: {} (runtime={}, containment={}, container={}, image={})",
        seat.name,
        if seat.running {
            "running"
        } else if seat.restarting {
            "restarting"
        } else {
            "stopped"
        },
        seat.runtime,
        seat.containment,
        seat.container_name,
        seat.image.as_deref().unwrap_or("-"),
    )
}

fn print_status(status: &SeatStatus, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(status)?);
        return Ok(());
    }
    println!(
        "{}: {} (runtime={}, containment={}, container={}, id={}, image={}, started_at={}, \
         data_home={}, config_home={}, mount={}+{}, seat_registered={}, workspace={}, login={})",
        status.name,
        if status.running {
            "running"
        } else if status.restarting {
            "restarting"
        } else {
            "stopped"
        },
        status.runtime,
        status.containment,
        status.container_name,
        status.container_id.as_deref().unwrap_or("-"),
        status.image.as_deref().unwrap_or("-"),
        status.started_at.as_deref().unwrap_or("-"),
        status.data_dir.display(),
        status.config_dir.display(),
        status.data_mount,
        status.config_mount,
        status.seat_registered,
        status
            .workspace
            .as_ref()
            .map_or_else(|| "-".to_string(), |w| w.display().to_string()),
        login_state(status),
    );
    Ok(())
}

/// Whether the seat holds a login yet, by presence only: `auth.json` is
/// never read here, so the status line stays secret-free. The file lives at
/// `<data_home>/opencode/auth.json` once `opencode auth login` has run inside
/// the container.
fn login_state(status: &SeatStatus) -> &'static str {
    if status.data_dir.join("opencode").join("auth.json").is_file() {
        "present"
    } else {
        "none (run `opencode auth login` inside the container)"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seat(registered: bool, running: bool, image: Option<&str>, login: bool) -> SeatStatus {
        let data = std::env::temp_dir()
            .join(format!("opencode-seat-status-{}-{login}", std::process::id()));
        let auth = data.join("opencode/auth.json");
        if login {
            std::fs::create_dir_all(auth.parent().unwrap()).unwrap();
            std::fs::write(&auth, "{}").unwrap();
        } else {
            let _ = std::fs::remove_file(&auth);
        }
        SeatStatus {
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
            data_dir: data,
            data_mount: "/home/loom/.loom-opencode-seat/data",
            config_dir: PathBuf::from("/seats/alice/config"),
            config_mount: "/home/loom/.loom-opencode-seat/config",
            seat_registered: registered,
            workspace: None,
        }
    }

    #[test]
    fn provider_matches_opencode_case_insensitively_and_nothing_else() {
        assert!(is_opencode("opencode"));
        assert!(is_opencode("OpenCode"));
        assert!(!is_opencode("claude"));
        assert!(!is_opencode("codex"));
        assert!(!is_opencode(""));
    }

    #[test]
    fn a_registered_seat_row_names_runtime_containment_and_image() {
        let line = list_line(&seat(true, true, Some("ghcr.io/x/session-opencode@sha256:1"), false));
        assert_eq!(
            line,
            "alice: running (runtime=opencode, containment=opencode-session, \
             container=loom-opencode-session-alice, image=ghcr.io/x/session-opencode@sha256:1)"
        );
    }

    #[test]
    fn a_stopped_seat_shows_no_image_rather_than_a_stale_one() {
        let status = seat(true, false, None, false);
        assert!(list_line(&status).contains("stopped (runtime=opencode"));
        assert!(list_line(&status).ends_with("image=-)"));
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
        assert_eq!(login_state(&seat(true, true, None, true)), "present");
        assert!(login_state(&seat(true, true, None, false)).starts_with("none"));
    }
}
