//! #18027: a read the work-finder tick's deadline cut off says nothing about
//! the gateway: it neither counts toward its withdrawal nor resets the count,
//! and is not rerun.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::{
    paged, read_deadline, telemetry, AccessIntent, GhCompletion, GhInvocation, GhTarget, Operation,
    OutputContract, ParentContext,
};
use crate::forge_gateway::{outage, GATEWAY_APP_ID};
use crate::forge_identity::{Placement, ReadClass, RouteDecision, RouteRequest};
use crate::observability::ops::capture::capture;
use crate::proc_exec::Completion;
use std::cell::Cell;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// How long a slow attempt is given before it is killed: its own timeout
/// ([`Attempt::Full`]) or what is left of the tick ([`Attempt::Clamped`]).
const SHORT: Duration = Duration::from_millis(700);
const LONG: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy)]
enum Attempt {
    /// The read uses its own full timeout.
    Full,
    /// The tick deadline cuts its timeout short.
    Clamped,
    /// The tick deadline has passed: nothing is sent.
    Unsent,
}

/// A `gh` that logs the basename of its `GH_CONFIG_DIR`; the gateway hangs.
fn hanging_gateway(dir: &Path) -> (PathBuf, PathBuf) {
    let log = dir.join("calls.log");
    let gh = dir.join("gh-stub");
    std::fs::write(
        &gh,
        format!(
            "#!/bin/sh\nwho=${{GH_CONFIG_DIR##*/}}\necho \"$who\" >> '{}'\n\
             [ \"$who\" = gw ] && exec sleep 5\necho '{{}}'\n",
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    (gh, log)
}

/// One gateway-first read, with a reader a rerun would reach. Returns the
/// completion and how often the router was asked (2 means it was rerun).
fn read(dir: &Path, gh: &Path, attempt: Attempt) -> (GhCompletion, u32) {
    let now = Instant::now();
    let (timeout, deadline) = match attempt {
        Attempt::Full => (SHORT, None),
        Attempt::Clamped => (LONG, Some(now + SHORT)),
        Attempt::Unsent => (LONG, now.checked_sub(Duration::from_secs(1))),
    };
    let _scope = deadline.map(read_deadline::enter);
    let asked = Cell::new(0);
    let lookup = |_: &RouteRequest<'_>| {
        asked.set(asked.get() + 1);
        let (name, app) = if asked.get() == 1 {
            ("gw", GATEWAY_APP_ID)
        } else {
            ("reader", "app-18027")
        };
        RouteDecision::Reader {
            dir: dir.join(name),
            app_id: app.into(),
            placement: Placement::Home,
        }
    };
    let out = GhInvocation::new(
        Operation::new("issue.view"),
        AccessIntent::Read,
        GhTarget::repo("acme/r18027").unwrap(),
        timeout,
    )
    .parent(ParentContext::Missing)
    .program(gh)
    .args(["api", "repos/acme/r18027/issues/1"])
    .read_class(ReadClass::Gate)
    .execute_routed_v2_at(&lookup, &|_, _, _, _| {}, SystemTime::now())
    .unwrap();
    (out, asked.get())
}

#[test]
fn clamped_reads_never_withdraw_the_gateway_and_are_not_rerun() {
    let tmp = tempfile::tempdir().unwrap();
    let (gh, log) = hanging_gateway(tmp.path());
    outage::note_answered();
    let _ = outage::take_test_outages();
    for n in 0..=outage::RERUNS_BEFORE_WITHDRAW {
        let (out, asked) = read(tmp.path(), &gh, Attempt::Clamped);
        assert!(matches!(out, GhCompletion::DeadlineCut { .. }), "{n}: {out:?}");
        assert_eq!(asked, 1, "{n}: not rerun on a reader");
    }
    assert!(outage::take_test_outages().is_empty());
    let calls = std::fs::read_to_string(log).unwrap();
    assert!(calls.lines().all(|c| c == "gw"), "{calls}");
}

#[test]
fn full_length_timeouts_still_withdraw_the_gateway() {
    let tmp = tempfile::tempdir().unwrap();
    let (gh, _log) = hanging_gateway(tmp.path());
    outage::note_answered();
    let _ = outage::take_test_outages();
    for n in 1..=outage::RERUNS_BEFORE_WITHDRAW {
        let (out, asked) = read(tmp.path(), &gh, Attempt::Full);
        assert_eq!(asked, 2, "{n}: rerun on the reader");
        assert!(matches!(out, GhCompletion::Captured(Completion::Exited(_))), "{out:?}");
        let withdrawn = !outage::take_test_outages().is_empty();
        assert_eq!(withdrawn, n == outage::RERUNS_BEFORE_WITHDRAW, "attempt {n}");
    }
}

#[test]
fn a_clamped_or_unsent_read_does_not_reset_the_count() {
    let tmp = tempfile::tempdir().unwrap();
    let (gh, _log) = hanging_gateway(tmp.path());
    outage::note_answered();
    let _ = outage::take_test_outages();
    for attempt in [
        Attempt::Full,
        Attempt::Full,
        Attempt::Clamped,
        Attempt::Unsent,
    ] {
        let _ = read(tmp.path(), &gh, attempt);
        assert!(outage::take_test_outages().is_empty(), "{attempt:?}");
    }
    let (out, _) = read(tmp.path(), &gh, Attempt::Unsent);
    assert!(matches!(out, GhCompletion::DeadlineReached), "{out:?}");
    let _ = read(tmp.path(), &gh, Attempt::Full);
    assert_eq!(outage::take_test_outages().len(), 1, "the third full-length timeout");
}

#[test]
fn a_clamped_timeout_reports_deadline_and_a_full_length_one_timeout() {
    let tmp = tempfile::tempdir().unwrap();
    let (gh, _log) = hanging_gateway(tmp.path());
    for (attempt, expected) in [
        (Attempt::Clamped, telemetry::Outcome::Deadline),
        (Attempt::Full, telemetry::Outcome::Timeout),
    ] {
        let (_, captured) = capture(|| read(tmp.path(), &gh, attempt));
        assert_eq!(
            captured.spans[0]
                .attributes
                .get("github.outcome")
                .map(String::as_str),
            Some(expected.as_str()),
            "{attempt:?}"
        );
    }
}

fn listing(program: &Path) -> GhInvocation {
    GhInvocation::new(
        Operation::new("verdict.pr_comments"),
        AccessIntent::Read,
        GhTarget::None,
        LONG,
    )
    .parent(ParentContext::Missing)
    .program(program)
    .args(["api", "repos/o/r/issues", "--paginate"])
}

/// A whole page, then a next page that never answers: a real walk whose
/// second page the tick deadline kills.
#[test]
fn a_paginated_read_cut_off_by_the_deadline_is_clamped() {
    let tmp = tempfile::tempdir().unwrap();
    let gh = tmp.path().join("gh-pages");
    std::fs::write(
        &gh,
        "#!/bin/sh\ncase \"$*\" in *page=2*) exec sleep 5;; esac\n\
         printf 'HTTP/2.0 200 OK\\r\\nLink: <https://api.github.com/x?page=2>; rel=\"next\"\\r\\n\\r\\n[1]'\n",
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    paged::set_test_walk(Some("1"));
    let scope = read_deadline::enter(Instant::now() + SHORT * 2);
    let out = listing(&gh).execute_direct().unwrap();
    drop(scope);
    paged::set_test_walk(None);
    let GhCompletion::DeadlineCut { stdout, .. } = out else {
        panic!("expected a deadline cut, got {out:?}");
    };
    assert_eq!(String::from_utf8_lossy(&stdout), "[1");
}

/// The deadline passing between pages leaves the next one unsent; before the
/// first page, nothing was sent at all. A walk that runs out of its own
/// timeout stays a timeout.
#[test]
fn a_walk_tells_the_deadline_from_its_own_timeout() {
    use std::os::unix::process::ExitStatusExt;
    let page = || {
        GhCompletion::Captured(Completion::Exited(std::process::Output {
            status: std::process::ExitStatus::from_raw(0),
            stdout: b"HTTP/2.0 200 OK\r\nLink: <https://api.github.com/x?page=2>; rel=\"next\"\r\n\r\n[1]"
                .to_vec(),
            stderr: Vec::new(),
        }))
    };
    let walk = |first: bool| {
        let mut pages = 0;
        paged::walk_completion(&listing(Path::new("gh")), 1, LONG, |_| {
            pages += 1;
            Ok(if first && pages == 1 {
                page()
            } else {
                GhCompletion::DeadlineReached
            })
        })
        .unwrap()
    };
    let out = walk(true);
    assert!(
        matches!(&out, GhCompletion::DeadlineCut { stdout, .. } if stdout == b"[1"),
        "{out:?}"
    );
    let out = walk(false);
    assert!(matches!(out, GhCompletion::DeadlineReached), "{out:?}");

    let own = paged::walk_completion(&listing(Path::new("gh")), 1, LONG, |page| {
        assert!(matches!(page.contract, OutputContract::Captured { .. }));
        Ok(GhCompletion::Captured(Completion::TimedOut {
            stdout: Vec::new(),
            stderr: Vec::new(),
        }))
    })
    .unwrap();
    assert!(matches!(own, GhCompletion::Captured(Completion::TimedOut { .. })), "{own:?}");
}
