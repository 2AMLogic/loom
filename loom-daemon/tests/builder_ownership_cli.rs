//! Fresh Builder admission through the native CLI and real lease publisher.
//! Only forge transport and renewal are fake; no live forge or detached work.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use serde_json::Value;

fn executable(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// The sweep a dispatched Builder runs as (`LOOM_SWEEP_ID`).
const OWN_SWEEP: &str = "step-builder-42-1";

/// Rows per page of the daemon's comment walk (`lease_co_occupancy::PER_PAGE`).
const PER_PAGE: usize = 100;

struct Fixture(tempfile::TempDir);

impl Fixture {
    fn new() -> Self {
        let f = Self(tempfile::tempdir().unwrap());
        let root = f.root();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join(".loom/scripts")).unwrap();
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(root.join("comments"), "").unwrap();
        let publisher = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("defaults/scripts/sweep-lease-publish.sh");
        executable(
            &root.join(".loom/scripts/sweep-lease-publish.sh"),
            &format!(
                "#!/bin/sh\necho attempt >> attempts\nexec '{}' \"$@\"\n",
                publisher.display()
            ),
        );
        executable(
            &root.join(".loom/scripts/sweep-lease-renew.sh"),
            "#!/bin/sh\necho renewed > renewed\necho 424242\n",
        );
        // A full `comments?per_page=100&page=N` page is answered without a
        // `Link: ...; rel="next"` header even when more pages exist (the
        // 2AMLogic/sg13g2-lc-pll#97 response shape), and a `--paginate`
        // projection is served from the NDJSON `comments` file.
        executable(
            &root.join("bin/gh"),
            r#"#!/bin/sh
echo "$*" >> gh-calls
case " $* " in *' --include '*) printf 'HTTP/2.0 200 OK\r\n\r\n';; esac
case "$*" in
  *--method\ POST*)
    [ ! -f write-failed ] || exit 1
    cat > posted || exit 1
    comment=$(jq -Rsc '{
      id: 1, body: ., updated_at: (now | todateiso8601),
      user: {login: "fixture-owner", type: "User"}, author_association: "OWNER"
    }' posted) || exit 1
    printf '%s\n' "$comment" | tee -a comments;;
  *'/comments?per_page='*)
    page=${*##*page=}; page=${page%% *}
    echo "$page" >> pages-read
    [ ! -f "page-$page-failed" ] || exit 1
    [ ! -f "page-$page-malformed" ] || { echo 'not a listing'; exit 0; }
    [ ! -f "page-$page-hang" ] || exec sleep 30
    if [ -f "pages/$page.json" ]; then cat "pages/$page.json"; else echo '[]'; fi;;
  *comments*) [ ! -f read-failed ] || exit 1; cat comments;;
  'repo view '*) echo acme/widget;;
  *'/pulls?'*) echo '[]';;
  'issue view '*) echo '{"state":"OPEN","url":"https://github.com/acme/widget/issues/42","labels":[{"name":"loom:building"}],"body":""}' ;;
  'pr list '*) echo '[]';;
  *) echo "unexpected fake gh: $*" >&2; exit 97;;
esac
"#,
        );
        executable(
            &root.join("bin/trust"),
            r#"#!/bin/sh
case "$*" in
  'forge trusted-comments') [ ! -f trust-failed ] || exit 2; exec jq -c '.';;
  'forge may-write'*) echo acme/widget;;
  *) exit 97;;
esac
"#,
        );
        f
    }

    fn root(&self) -> &Path {
        self.0.path()
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_loom-daemon"));
        cmd.env_clear()
            .current_dir(self.root())
            .env(
                "PATH",
                format!("{}:{}", self.root().join("bin").display(), std::env::var("PATH").unwrap()),
            )
            .env("HOME", self.root())
            .env("LOOM_GH_BIN", self.root().join("bin/gh"))
            .env("LOOM_DAEMON_BIN", self.root().join("bin/trust"))
            .env("LOOM_REPO", "acme/widget")
            .env("LOOM_REPO_FACTS", "0")
            .env("LOOM_HOST_ID", "fixture-host")
            .env("LOOM_LEASE_PUBLISH_HOSTNAME", "1")
            .env("LOOM_AGENT_SESSION_PID", std::process::id().to_string());
        cmd
    }

    fn ensure(&self) -> Output {
        self.command()
            .args([
                "lease",
                "ensure",
                "42",
                "--require-ownership",
                "--watch-pid",
                &std::process::id().to_string(),
                "--max-age",
                "1",
            ])
            .output()
            .unwrap()
    }

    /// Strict admission of a daemon-dispatched Builder: the daemon already
    /// published the lease (#6179), so `LOOM_SWEEP_LEASE_RENEW_DISPATCHED`
    /// names the issue and `LOOM_SWEEP_ID` names the claimant whose live
    /// lease the read must find. `page_walk` sets `LOOM_GH_PAGE_WALK`.
    fn dispatched_ensure(&self, page_walk: Option<&str>) -> Output {
        let mut cmd = self.command();
        cmd.env("LOOM_SWEEP_LEASE_RENEW_DISPATCHED", "42")
            .env("LOOM_SWEEP_ID", OWN_SWEEP)
            .args([
                "lease",
                "ensure",
                "42",
                "--require-ownership",
                "--watch-pid",
                &std::process::id().to_string(),
                "--max-age",
                "1",
            ]);
        if let Some(walk) = page_walk {
            cmd.env("LOOM_GH_PAGE_WALK", walk);
        }
        cmd.output().unwrap()
    }

    fn lease(&self, sweep: &str) {
        fs::write(
            self.root().join("comments"),
            serde_json::json!({
            "updated_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            "body": format!("<!-- loom:lease host=fixture-host sweep={sweep} -->"),
                "user": {"login":"fixture-owner", "type":"User"},
                "author_association":"OWNER"
            })
            .to_string(),
        )
        .unwrap();
    }

    /// Serve `pages` as the issue's raw REST comment pages (`pages/<n>.json`);
    /// a page beyond them is empty.
    fn pages(&self, pages: &[Vec<Value>]) {
        fs::create_dir_all(self.root().join("pages")).unwrap();
        for (n, page) in pages.iter().enumerate() {
            fs::write(
                self.root().join("pages").join(format!("{}.json", n + 1)),
                serde_json::to_string(page).unwrap(),
            )
            .unwrap();
        }
    }

    fn pages_read(&self) -> Vec<String> {
        fs::read_to_string(self.root().join("pages-read"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn gh_calls(&self) -> Vec<String> {
        fs::read_to_string(self.root().join("gh-calls"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn assert_refused(&self, out: Output, code: i32, token: &str) {
        assert_eq!(out.status.code(), Some(code), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), token);
        assert!(!self.root().join("posted").exists());
        assert!(!self.root().join("renewed").exists());
        let log =
            fs::read_to_string(self.root().join(".loom/logs/lease-ensure/issue-42.log")).unwrap();
        assert!(!log.contains("deferred publisher"), "{log}");
        assert_eq!(fs::read_to_string(self.root().join("attempts")).unwrap(), "attempt\n");
    }

    /// A dispatched strict admission's verdict: whatever it decides, the
    /// claim stays the daemon's to lease — no publish, no renewal, no
    /// deferred publisher.
    fn assert_dispatched(&self, out: Output, code: i32, token: &str) {
        assert_eq!(out.status.code(), Some(code), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), token);
        for untouched in ["posted", "renewed", "attempts"] {
            assert!(
                !self.root().join(untouched).exists(),
                "{untouched}: a dispatched admission leases nothing itself"
            );
        }
        let log =
            fs::read_to_string(self.root().join(".loom/logs/lease-ensure/issue-42.log")).unwrap();
        assert!(!log.contains("deferred publisher"), "{log}");
    }
}

/// One raw REST comment of the listing, `who` being `"owner"` (a repo
/// insider), `"fleet"` (this fleet's App) or `"outsider"` (no write access).
fn comment(id: usize, body: &str, who: &str) -> Value {
    let (login, kind, association) = match who {
        "owner" => ("fixture-owner", "User", "OWNER"),
        "fleet" => ("loom-fleet-dispatch[bot]", "Bot", "NONE"),
        _ => ("mallory", "User", "NONE"),
    };
    serde_json::json!({
        "id": id,
        "updated_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "body": body,
        "user": {"login": login, "type": kind},
        "author_association": association
    })
}

/// `n` ordinary comments of the thread, numbered from `first`: none is a
/// record, so a lease-filtered projection of such a page is empty while the
/// page itself is full.
fn prose(first: usize, n: usize) -> Vec<Value> {
    (first..first + n)
        .map(|i| comment(i, &format!("comment {i}"), "owner"))
        .collect()
}

fn lease(id: usize, host: &str, sweep: &str, who: &str) -> Value {
    comment(id, &format!("<!-- loom:lease host={host} sweep={sweep} -->"), who)
}

fn yield_record(id: usize, host: &str, sweep: &str, who: &str) -> Value {
    comment(
        id,
        &format!(
            "<!-- loom:lease-yield host={host} sweep={sweep} earliest_host=h0 earliest_sweep=s0 \
             -->"
        ),
        who,
    )
}

#[test]
fn strict_cli_does_not_adopt_a_different_same_host_session() {
    let f = Fixture::new();
    f.lease("peer-session");
    let before = fs::read(f.root().join("comments")).unwrap();
    f.assert_refused(f.ensure(), 4, "PEER_OWNED");
    assert_eq!(fs::read(f.root().join("comments")).unwrap(), before);
}

#[test]
fn strict_cli_indeterminate_ownership_never_defers() {
    for failure in ["read-failed", "trust-failed", "write-failed"] {
        let f = Fixture::new();
        fs::write(f.root().join(failure), "").unwrap();
        f.assert_refused(f.ensure(), 2, "INDETERMINATE");
    }
}

#[test]
fn strict_cli_acquires_an_uncontested_attended_claim() {
    let f = Fixture::new();
    let out = f.ensure();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "OWNED");
    assert!(f.root().join("posted").is_file());
    assert!(f.root().join("renewed").is_file());
}

#[test]
fn strict_cli_reattaches_only_the_explicit_preflight_identity() {
    let f = Fixture::new();
    f.lease("proven-preflight");
    let out = f
        .command()
        .env("LOOM_SWEEP_RUN_ID", "proven-preflight")
        .args([
            "lease",
            "ensure",
            "42",
            "--require-ownership",
            "--watch-pid",
            &std::process::id().to_string(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "OWNED");
    assert!(!f.root().join("posted").exists(), "reattach must not post a duplicate");
    assert!(f.root().join("renewed").is_file());
}

#[test]
fn attended_check_cannot_hide_a_peer_with_an_inherited_sweep_string() {
    let f = Fixture::new();
    f.lease("peer-session");
    let out = f
        .command()
        .env("LOOM_SWEEP_ID", "peer-session")
        .args(["forge", "check-claim", "42", "--attended-claim"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("LEASE_ALREADY_HELD"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

// ---- #17520: a dispatched Builder's lease record past the 100th comment ----

#[test]
fn strict_dispatched_cli_finds_its_own_lease_past_a_full_first_page() {
    // 2AMLogic/sg13g2-lc-pll#97: 100 ordinary comments answered with no
    // `rel="next"`, and the dispatch's own lease is the third row of page 2.
    for page_walk in [None, Some("1")] {
        let f = Fixture::new();
        f.pages(&[
            prose(1, PER_PAGE),
            [
                prose(101, 2),
                vec![lease(103, "fixture-host", OWN_SWEEP, "fleet")],
            ]
            .concat(),
        ]);
        let out = f.dispatched_ensure(page_walk);
        f.assert_dispatched(out, 0, "OWNED");
        assert_eq!(f.pages_read(), ["1", "2"], "page_walk={page_walk:?}");
        assert!(
            f.gh_calls().iter().all(|c| !c.contains("--paginate")),
            "the listing is walked by page number: {:?}",
            f.gh_calls()
        );
    }
}

#[test]
fn strict_dispatched_cli_refuses_a_peer_found_on_a_later_page() {
    // Page 1 already carries the caller's own lease: a read that stopped
    // there would have answered OWNED.
    let f = Fixture::new();
    f.pages(&[
        [
            prose(1, PER_PAGE - 1),
            vec![lease(100, "fixture-host", OWN_SWEEP, "owner")],
        ]
        .concat(),
        vec![lease(101, "other-host", "step-builder-42-0", "owner")],
    ]);
    f.assert_dispatched(f.dispatched_ensure(None), 4, "PEER_OWNED");
    assert_eq!(f.pages_read(), ["1", "2"]);
}

#[test]
fn strict_dispatched_cli_does_not_take_its_matching_lease_from_an_untrusted_author() {
    let f = Fixture::new();
    f.pages(&[
        prose(1, PER_PAGE),
        vec![lease(101, "fixture-host", OWN_SWEEP, "outsider")],
    ]);
    f.assert_dispatched(f.dispatched_ensure(None), 2, "INDETERMINATE");
}

#[test]
fn strict_dispatched_cli_honours_a_trusted_yield_on_another_page() {
    // The peer's lease and its yield are on different pages; only both
    // together stand the peer down.
    let f = Fixture::new();
    f.pages(&[
        [
            prose(1, PER_PAGE - 2),
            vec![
                lease(99, "fixture-host", OWN_SWEEP, "owner"),
                lease(100, "other-host", "step-builder-42-0", "owner"),
            ],
        ]
        .concat(),
        vec![yield_record(
            101,
            "other-host",
            "step-builder-42-0",
            "owner",
        )],
    ]);
    f.assert_dispatched(f.dispatched_ensure(None), 0, "OWNED");
    assert_eq!(f.pages_read(), ["1", "2"]);

    // An outsider's yield on that page excuses nothing.
    let f = Fixture::new();
    f.pages(&[
        [
            prose(1, PER_PAGE - 2),
            vec![
                lease(99, "fixture-host", OWN_SWEEP, "owner"),
                lease(100, "other-host", "step-builder-42-0", "owner"),
            ],
        ]
        .concat(),
        vec![yield_record(
            101,
            "other-host",
            "step-builder-42-0",
            "outsider",
        )],
    ]);
    f.assert_dispatched(f.dispatched_ensure(None), 4, "PEER_OWNED");
}

#[test]
fn strict_dispatched_cli_is_indeterminate_when_a_required_page_is_unreadable() {
    // Page 1 is full and already holds the caller's own lease: that partial
    // read must never be taken for the listing.
    for failure in ["failed", "malformed", "hang"] {
        let f = Fixture::new();
        f.pages(&[
            [
                prose(1, PER_PAGE - 1),
                vec![lease(100, "fixture-host", OWN_SWEEP, "owner")],
            ]
            .concat(),
            prose(101, 2),
        ]);
        fs::write(f.root().join(format!("page-2-{failure}")), "").unwrap();
        let start = Instant::now();
        let out = f.dispatched_ensure(None);
        f.assert_dispatched(out, 2, "INDETERMINATE");
        assert_eq!(f.pages_read(), ["1", "2"], "{failure}");
        assert!(start.elapsed() < Duration::from_secs(30), "{failure}: the walk stays bounded");
    }
}

#[test]
fn strict_dispatched_cli_reads_an_exact_multiple_listing_to_its_empty_page() {
    let f = Fixture::new();
    f.pages(
        &([
            prose(1, PER_PAGE),
            [
                prose(101, PER_PAGE - 1),
                vec![lease(200, "fixture-host", OWN_SWEEP, "owner")],
            ]
            .concat(),
        ]),
    );
    f.assert_dispatched(f.dispatched_ensure(None), 0, "OWNED");
    assert_eq!(f.pages_read(), ["1", "2", "3"], "a full page 2 needs the empty page 3");
}

#[test]
fn strict_dispatched_cli_reads_a_short_first_page_once() {
    let f = Fixture::new();
    f.pages(&[[
        prose(1, 2),
        vec![lease(3, "fixture-host", OWN_SWEEP, "owner")],
    ]
    .concat()]);
    f.assert_dispatched(f.dispatched_ensure(None), 0, "OWNED");
    assert_eq!(f.pages_read(), ["1"]);
}

#[test]
fn strict_dispatched_cli_stays_indeterminate_on_a_complete_listing_without_its_lease() {
    let f = Fixture::new();
    f.pages(&[prose(1, 3)]);
    f.assert_dispatched(f.dispatched_ensure(None), 2, "INDETERMINATE");
    assert_eq!(f.pages_read(), ["1"]);
}

#[allow(dead_code)]
#[path = "../src/live_gh_guard.rs"]
mod live_gh_guard;
