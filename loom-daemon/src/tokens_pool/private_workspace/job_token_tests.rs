//! #17933: renewing a running job's token. Fake clock, fake tokens, no
//! container and no GitHub. `tests/job_token_renewal.rs` runs the real `gh`
//! front and credential helper on the result.
#![allow(clippy::unwrap_used)]

use super::*;
use std::sync::atomic::{AtomicU64, AtomicUsize};
use std::sync::Mutex;

const FIRST: &str = "ghs_firstTESTONLY17933";
const SECOND: &str = "ghs_secondTESTONLY17933";

fn at(minutes: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(minutes * 60)
}

fn writer(token: &str, owner: &str, app_id: &str, expires: u64) -> Writer {
    Writer {
        token: token.into(),
        owner: owner.into(),
        app_id: app_id.into(),
        expires: at(expires),
    }
}

/// One renewal attempt at minute `now` for a job whose token ends at minute
/// 60: whether it goes on, what was delivered, and what it now holds.
fn tick(
    now: u64,
    published: impl Fn() -> Option<Writer> + Sync,
    leased: bool,
    deliver: impl Fn() -> Result<()> + Sync,
) -> (bool, Vec<String>, String) {
    let sent = Mutex::new(Vec::new());
    let channel = Channel {
        published: &published,
        deliver: &|dir, token| {
            assert_eq!(dir, "/tmp/loom-job-token-x");
            deliver()?;
            sent.lock().unwrap().push(token.to_owned());
            Ok(())
        },
        leased: &|| leased,
        now: &|| at(now),
        poll: Duration::ZERO,
    };
    let mut renewal = Renewal {
        channel: &channel,
        dir: "/tmp/loom-job-token-x".into(),
        held: writer(FIRST, "acme", "1", 60),
        reported: None,
    };
    let on = renewal.tick();
    let held = renewal.held.token;
    (on, sent.into_inner().unwrap(), held)
}

#[test]
fn a_newer_token_is_delivered_only_when_the_jobs_own_is_running_out() {
    let next = || Some(writer(SECOND, "Acme", "1", 110));
    let sent = vec![SECOND.to_owned()];
    assert_eq!(tick(29, next, true, || Ok(())), (true, vec![], FIRST.into()));
    assert_eq!(tick(31, next, true, || Ok(())), (true, sent.clone(), SECOND.into()));
    // Late is still worth it: the job gets its access back.
    assert_eq!(tick(70, next, true, || Ok(())), (true, sent, SECOND.into()));
}

#[test]
fn a_token_for_another_owner_or_app_is_never_delivered() {
    for (owner, app) in [("other", "1"), ("acme", "2")] {
        let next = || Some(writer(SECOND, owner, app, 110));
        assert_eq!(tick(50, next, true, || Ok(())), (true, vec![], FIRST.into()));
    }
}

#[test]
fn a_failed_renewal_keeps_the_current_token_and_tries_again() {
    let next = || Some(writer(SECOND, "acme", "1", 110));
    let refused = || bail!("Docker exec failed");
    assert_eq!(tick(50, next, true, refused), (true, vec![], FIRST.into()));
    assert_eq!(tick(58, || None, true, || Ok(())), (true, vec![], FIRST.into()));
    // An image without the verb will not learn it during this job.
    let old = || Err(Unsupported.into());
    assert_eq!(tick(50, next, true, old), (false, vec![], FIRST.into()));
}

#[test]
fn a_job_that_lost_its_lease_gets_no_renewal() {
    let next = || Some(writer(SECOND, "acme", "1", 110));
    assert_eq!(tick(50, next, false, || Ok(())), (false, vec![], FIRST.into()));
}

fn host_args() -> HostArgs {
    HostArgs {
        owner_pid: None,
        container: "c".into(),
        workdir: REPO.into(),
        env: vec!["GH_TOKEN".into()],
        child_env: vec![("GH_TOKEN".into(), FIRST.into())],
        stderr_file: None,
        codex_stdout_id: None,
        command: vec!["codex".into()],
    }
}

/// A job that runs past its first token's expiry can still use GitHub at the
/// end, and nothing reaches it afterwards.
#[test]
fn a_job_outlives_its_first_token_and_gets_nothing_after_it_ends() {
    let base = tempfile::tempdir().unwrap();
    let job_dir = base.path().join("loom-job-token-a");
    let (clock, deliveries) = (AtomicU64::new(0), AtomicUsize::new(0));
    let channel = Channel {
        // Always one with 50 minutes left, so any later tick would deliver.
        published: &|| {
            let now = clock.load(Ordering::SeqCst);
            Some(writer(&format!("{SECOND}_{now}"), "acme", "1", now + 50))
        },
        deliver: &|_, token| {
            deliveries.fetch_add(1, Ordering::SeqCst);
            store(&job_dir, token)
        },
        leased: &|| true,
        now: &|| at(clock.load(Ordering::SeqCst)),
        poll: Duration::from_millis(5),
    };
    let first = writer(FIRST, "acme", "1", 60);
    let code = supervise_with(host_args(), Some(first), &channel, |args| {
        let argv = format!("{:?}", crate::session_exec::exec_command(&args, "id").get_args());
        assert!(argv.contains(DIR_ENV) && !argv.contains(FIRST), "{argv}");
        let value = |name: &str| {
            args.child_env
                .iter()
                .find(|(n, _)| n == name)
                .unwrap()
                .1
                .clone()
        };
        // What the seat does with them, for a process started before renewal.
        let _dir = JobDir::create(base.path(), job_dir.to_str()).unwrap();
        let env = |name: &str| match name {
            DIR_ENV => job_dir.to_str().map(str::to_owned),
            name => Some(value(name)),
        };
        assert!(newer(&env).is_none(), "nothing to renew yet");
        clock.store(75, Ordering::SeqCst);
        let started = std::time::Instant::now();
        let token = loop {
            if let Some((token, _)) = newer(&env) {
                break token;
            }
            assert!(started.elapsed() < Duration::from_secs(20), "never renewed");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(token, format!("{SECOND}_75"));
        Ok(7)
    })
    .unwrap();
    assert_eq!(code, 7);
    let sent = deliveries.load(Ordering::SeqCst);
    clock.store(500, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(deliveries.load(Ordering::SeqCst), sent);
    assert_eq!(std::fs::read_dir(base.path()).unwrap().count(), 0, "no token left behind");
}

/// A token this host did not resolve, or cannot prove, changes nothing.
#[test]
fn an_unproved_token_is_not_renewed() {
    let channel = Channel {
        published: &|| panic!("looked for a token"),
        deliver: &|_, _| panic!("delivered a token"),
        leased: &|| true,
        now: &SystemTime::now,
        poll: Duration::from_millis(1),
    };
    let run = |args: HostArgs| {
        assert_eq!(args.env, ["GH_TOKEN"]);
        std::thread::sleep(Duration::from_millis(20));
        Ok(0)
    };
    assert_eq!(supervise_with(host_args(), None, &channel, run).unwrap(), 0);
}

#[test]
fn a_later_job_cannot_read_an_earlier_jobs_token() {
    use std::os::unix::fs::MetadataExt as _;
    let base = tempfile::tempdir().unwrap();
    let path = |name: &str| base.path().join(name);
    let first = path("loom-job-token-1");
    let held = JobDir::create(base.path(), first.to_str()).unwrap();
    store(&first, FIRST).unwrap();
    let mode = |p: &Path| std::fs::metadata(p).unwrap().mode() & 0o777;
    assert_eq!((mode(&first), mode(&first.join(FILE))), (0o700, 0o600));
    drop(held);
    // A renewal in flight when the job ended has nowhere to land.
    assert!(store(&first, SECOND).is_err());
    assert!(!first.exists());

    // A killed supervisor never dropped its directory: the next job removes it.
    let killed = JobDir::create(base.path(), first.to_str()).unwrap();
    store(&first, FIRST).unwrap();
    std::mem::forget(killed);
    std::fs::create_dir(path("unrelated")).unwrap();
    let _second = JobDir::create(base.path(), path("loom-job-token-2").to_str()).unwrap();
    assert!(!first.exists() && path("unrelated").exists());

    // Only a directory of ours, directly under the base.
    for name in ["other", "sub/loom-job-token-3", "../loom-job-token-3"] {
        assert!(JobDir::create(base.path(), path(name).to_str()).is_none(), "{name}");
    }
}

/// A token the caller chose itself (a reader's, a personal one) is not ours
/// to replace, and neither is a missing one.
#[test]
fn only_the_jobs_own_token_is_replaced() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(FILE), SECOND).unwrap();
    let with = |token: Option<&str>| {
        newer(&|name| match name {
            DIR_ENV => dir.path().to_str().map(str::to_owned),
            DIGEST_ENV => Some(digest(FIRST)),
            _ => token.map(str::to_owned),
        })
    };
    assert_eq!(with(Some(FIRST)), Some((SECOND.into(), digest(SECOND))));
    assert_eq!(with(Some("ghp_chosen")), None);
    assert_eq!(with(None), None);
    std::fs::write(dir.path().join(FILE), "two\nlines").unwrap();
    assert_eq!(with(Some(FIRST)), None);
}

#[test]
fn delivery_names_the_token_only_in_the_docker_childs_environment() {
    let argv = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let seen = argv.clone();
    let _fake = docker::fake::install(Box::new(move |args| {
        seen.borrow_mut().push(args.join(" "));
        Ok(String::new())
    }));
    deliver("id-1", "/tmp/loom-job-token-x", SECOND).unwrap();
    assert_eq!(
        *argv.borrow(),
        ["exec --env LOOM_RENEWED_GH_TOKEN id-1 loom-daemon private-workspace renew-token --dir \
          /tmp/loom-job-token-x"]
    );
    assert_eq!(docker::fake::seen_env(), [vec![(VALUE_ENV.to_owned(), SECOND.to_owned())]]);
}

/// An old image says so and is not asked again; a Docker hiccup is retried.
#[test]
fn a_refused_delivery_tells_an_old_image_from_a_failed_exec() {
    for (capabilities, unsupported) in [
        (Some(r#"{"sealed_trust":true}"#), true),
        (Some(r#"{"job_token_renewal":true}"#), false),
        (None, false),
    ] {
        let _fake = docker::fake::install_timed(Box::new(move |args, _| {
            if args.contains(&"capabilities") {
                return Ok((capabilities.is_some(), capabilities.unwrap_or("").to_owned()));
            }
            Ok((false, String::new()))
        }));
        let error = deliver("id-1", "/tmp/loom-job-token-x", SECOND).unwrap_err();
        assert_eq!(error.is::<Unsupported>(), unsupported, "{capabilities:?}");
        assert!(!format!("{error:#}").contains(SECOND));
    }
}

/// What the host proves about a published token before it calls it renewable.
#[test]
fn only_a_bound_writer_token_is_renewable() {
    let owner = "acme";
    let ws = forge_auth::published_owner_workspace(owner);
    let dir = crate::credential_preflight::github_app_gh_config_dir_for_owner(ws.path(), owner);
    forge_auth::publish_test_writer(&dir, "7", FIRST);
    let repo = format!("https://github.com/{owner}/widget");
    let resolve = |ambient: Option<&'static str>, read: &'static str| {
        forge_auth::ExecAuth::resolve_with(
            ws.path(),
            &repo,
            &|name| ambient.filter(|_| name == "GH_TOKEN").map(Into::into),
            &|_| Some(read.to_owned()),
        )
        .writer()
    };
    let bound = resolve(None, FIRST).unwrap();
    assert_eq!((bound.owner.as_str(), bound.app_id.as_str()), (owner, "7"));
    // Mid-rotation: the sidecar describes other bytes.
    assert!(resolve(None, SECOND).is_none());
    // A forwarded process token has no publisher to renew from.
    assert!(resolve(Some("ghp_ambient"), FIRST).is_none());
}

/// Both ways a job starts, the dispatched exec and `accounts session job`,
/// run their exec inside [`supervise`] and nowhere else.
#[test]
fn both_job_paths_run_under_renewal() {
    let production = |source: &'static str| {
        let source = source.split("#[cfg(test)]\nmod tests").next().unwrap();
        source.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let transport = production(include_str!("transport.rs"));
    let (_, launch) = transport.split_once("job_token::supervise(").unwrap();
    let (launch, _) = launch.split_once(';').unwrap();
    assert!(launch.contains("run_with_admission(args, admission)"), "{launch}");
    let lifecycle = production(include_str!("lifecycle.rs"));
    let (_, entry) = lifecycle.split_once("pub fn run_job(").unwrap();
    let (entry, helper) = entry.split_once("fn run_job_with(").unwrap();
    assert!(entry.contains("run_job_with(workspace, args, crate::session_exec::run_host)"));
    assert_eq!(lifecycle.matches("run_host").count(), 1);
    // The injected runner must be the callback supervised for this job.
    let (_, launch) = helper.split_once("job_token::supervise(").unwrap();
    let (launch, _) = launch.split_once(';').unwrap();
    assert!(launch.ends_with(", run, )?"), "{launch}");
}
