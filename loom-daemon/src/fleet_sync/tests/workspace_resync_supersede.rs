//! A newer resync closes the older daemon resync pull requests (#13488).

use serde_json::json;

use super::*;

/// Put an open PR in the fake forge, as if a host had opened it.
fn open_pr(fx: &Fixture, number: u64, title: &str, head: &str, body: &str) {
    fx.forge.pulls.borrow_mut().push((
        head.to_string(),
        json!({"number": number, "title": title, "body": body, "head": {"ref": head}}),
    ));
    fx.forge
        .set_ref(&format!("refs/heads/{head}"), &"a".repeat(40));
}

/// A resync PR exactly as the daemon opens one for `version`.
fn resync_pr(fx: &Fixture, number: u64, version: &str) {
    let message = git::resync_message("host-z", version);
    let (title, body) = message.split_once("\n\n").unwrap();
    open_pr(fx, number, title, &git::resync_branch(version), body);
}

fn comments(fx: &Fixture) -> Vec<(u64, String)> {
    fx.forge.comments.borrow().clone()
}

#[test]
fn opening_the_newer_resync_pull_request_closes_the_older_one() {
    let fx = Fixture::new(STALE);
    refuse_main_only(&fx);
    resync_pr(&fx, 7, "0.19.879");
    let host = Host::new(&fx, "host-a");

    let pass = host.pass();
    assert!(reason(only(&pass)).contains("resync pull request open: #2 "), "{pass:?}");
    assert_eq!(*fx.forge.closed.borrow(), vec![7]);
    let said = comments(&fx);
    assert_eq!(said.len(), 1, "{said:?}");
    assert_eq!(said[0].0, 7);
    assert!(said[0].1.contains(&format!("#2 (v{RUNNING})")), "{said:?}");
    assert_eq!(fx.forge.ref_sha("refs/heads/chore/loom-resync-v0.19.879"), None);
    assert_eq!(fx.forge.pulls.borrow().len(), 1, "only the newest stays open");
}

#[test]
fn an_older_pull_request_is_closed_when_a_later_pass_finds_the_newest_open() {
    let fx = Fixture::new(STALE);
    refuse_main_only(&fx);
    let host = Host::new(&fx, "host-a");
    assert_eq!(only(&host.pass()).state, WState::W1);
    resync_pr(&fx, 9, "0.19.700");
    host.now.set(t0() + ChronoDuration::hours(7));
    host.pass();
    assert_eq!(*fx.forge.closed.borrow(), vec![9]);
}

#[test]
fn a_checkout_already_at_the_version_closes_the_resync_pull_request() {
    let fx = Fixture::new(STALE);
    resync_pr(&fx, 4, RUNNING);
    let host = Host::new(&fx, "host-a");
    // The resync lands between classification and the re-read under the claim.
    *host.before_claim.borrow_mut() = Some(Box::new(|| fx.resync_from_seed()));
    let pass = host.pass();
    assert_eq!(reason(only(&pass)), "already current once the claim was held; no commit");
    assert_eq!(*fx.forge.closed.borrow(), vec![4]);
    let said = comments(&fx);
    assert!(said[0].1.contains(&format!("already v{RUNNING}")), "{said:?}");
    assert_eq!(
        fx.forge
            .ref_sha(&format!("refs/heads/chore/loom-resync-v{RUNNING}")),
        None
    );
}

fn fill_first_page(fx: &Fixture) {
    for n in 1..=100 {
        open_pr(fx, n, "docs: unrelated", &format!("topic-{n}"), "");
    }
}

fn assert_no_resync_branch(fx: &Fixture) {
    let branch = format!("refs/heads/chore/loom-resync-v{RUNNING}");
    assert!(git(&fx.origin, &["for-each-ref", &branch]).is_empty(), "{branch} was pushed");
}

#[test]
fn a_newer_resync_on_a_later_page_prevents_the_older_branch_and_pr() {
    let fx = Fixture::new(STALE);
    refuse_main_only(&fx);
    fill_first_page(&fx);
    resync_pr(&fx, 101, "0.19.881");
    let host = Host::new(&fx, "host-a");
    let pass = host.pass();
    assert_no_resync_branch(&fx);
    assert_eq!(fx.forge.pulls.borrow().len(), 101);
    let why = reason(only(&pass));
    assert!(why.contains("#101") && why.contains("0.19.881"), "{why}");
    assert!(host.memory.borrow().backoff.is_empty());
    assert!(fx.forge.closed.borrow().is_empty());
    assert!(comments(&fx).is_empty());
    assert!(fx
        .forge
        .ref_sha("refs/heads/chore/loom-resync-v0.19.881")
        .is_some());
}

#[test]
fn an_unreadable_later_page_aborts_and_retries_on_the_next_tick() {
    // A 200 with a JSON object instead of the PR array is also an unreadable page.
    for fault in [Fault::Status(503), Fault::Status(200), Fault::Unreachable] {
        let fx = Fixture::new(STALE);
        refuse_main_only(&fx);
        fill_first_page(&fx);
        fx.forge.fault("per_page=100&page=2", fault);
        let host = Host::new(&fx, "host-a");

        let pass = host.pass();
        assert_no_resync_branch(&fx);
        assert_eq!(fx.forge.pulls.borrow().len(), 100);
        assert!(reason(only(&pass)).contains("page 2"), "{pass:?}");
        host.now.set(t0() + ChronoDuration::seconds(60));
        let retry = host.pass();
        assert!(reason(only(&retry)).contains("resync pull request open"), "{retry:?}");
    }
}

#[test]
fn pull_requests_that_are_not_this_daemons_resync_are_left_alone() {
    let fx = Fixture::new(STALE);
    refuse_main_only(&fx);
    let trailer = "Loom-Resync-Version: 0.19.870\n";
    let title = "chore(loom): resync installed Loom to v0.19.870";
    // A person's PR with the title but not the branch, the branch but not the
    // trailer, and an unrelated one.
    open_pr(&fx, 11, title, "somebody/resync", trailer);
    open_pr(&fx, 12, title, "chore/loom-resync-v0.19.870", "no trailer here");
    open_pr(&fx, 13, "docs: unrelated", "chore/loom-resync-v0.19.870x", trailer);
    open_pr(
        &fx,
        14,
        "chore(loom): resync installed Loom to vnext",
        "chore/loom-resync-vnext",
        trailer,
    );
    // A lookalike at a higher version must not block the real PR either.
    open_pr(
        &fx,
        15,
        "chore(loom): resync installed Loom to v0.19.990",
        "chore/loom-resync-v0.19.990",
        "no trailer here",
    );
    let host = Host::new(&fx, "host-a");
    let pass = host.pass();
    assert!(reason(only(&pass)).contains("resync pull request open"), "{pass:?}");
    assert!(fx.forge.closed.borrow().is_empty(), "{:?}", fx.forge.closed);
    assert!(comments(&fx).is_empty());
}

/// #18046: a comment a hold turned away is not lost to the close after it.
#[test]
fn a_held_comment_leaves_the_pull_request_open_for_the_next_pass() {
    let fx = Fixture::new(STALE);
    refuse_main_only(&fx);
    resync_pr(&fx, 7, "0.19.879");
    fx.forge
        .fault("POST repos/acme/app/issues/7/comments", Fault::ContentBlock);
    let host = Host::new(&fx, "host-a");

    host.pass();
    assert!(fx.forge.closed.borrow().is_empty());
    assert!(comments(&fx).is_empty());

    host.now.set(t0() + ChronoDuration::hours(7));
    host.pass();
    assert_eq!(*fx.forge.closed.borrow(), vec![7]);
    assert_eq!(comments(&fx).len(), 1);
}

/// #18046: the cleanup is still owed when the next pass finds nothing to
/// resync.
#[test]
fn a_held_cleanup_is_retried_once_the_workspace_is_current() {
    let fx = Fixture::new(STALE);
    resync_pr(&fx, 4, RUNNING);
    fx.forge
        .fault("POST repos/acme/app/issues/4/comments", Fault::ContentBlock);
    let host = Host::new(&fx, "host-a");
    *host.before_claim.borrow_mut() = Some(Box::new(|| fx.resync_from_seed()));

    assert_eq!(only(&host.pass()).state, WState::W0);
    assert!(fx.forge.closed.borrow().is_empty());

    host.now.set(t0() + ChronoDuration::hours(7));
    assert_eq!(only(&host.pass()).state, WState::W0);
    assert_eq!(*fx.forge.closed.borrow(), vec![4]);
    assert_eq!(comments(&fx).len(), 1);
    assert!(host.memory.borrow().unswept.is_empty());
}

#[test]
fn a_failed_close_is_logged_and_does_not_change_the_pass() {
    let fx = Fixture::new(STALE);
    refuse_main_only(&fx);
    resync_pr(&fx, 7, "0.19.879");
    fx.forge
        .fault("PATCH repos/acme/app/pulls/7", Fault::Status(500));
    let host = Host::new(&fx, "host-a");
    let mut pass = None;
    let logs = crate::test_log_capture::capture_logs(|| pass = Some(host.pass()));
    let pass = pass.unwrap();
    assert_eq!(only(&pass).state, WState::W1, "{pass:?}");
    assert!(reason(only(&pass)).contains("resync pull request open: #2 "));
    assert!(fx.forge.closed.borrow().is_empty());
    assert!(
        logs.iter()
            .any(|l| l.0 == log::Level::Warn && l.1.contains("could not close superseded")),
        "{logs:?}"
    );
    // The branch stays with its still-open PR.
    assert!(fx
        .forge
        .ref_sha("refs/heads/chore/loom-resync-v0.19.879")
        .is_some());
}
