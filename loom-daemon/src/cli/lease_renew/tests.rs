use super::*;
use sha2::Digest as _;

fn args(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| (*w).to_string()).collect()
}

fn comment(id: u64, body: &str) -> Comment {
    Comment {
        id: Some(id),
        body: body.to_string(),
        updated_at: None,
        created_at: None,
    }
}

#[derive(Default)]
struct MemoryForge {
    comments: Vec<Comment>,
    windows: Vec<Option<String>>,
    /// Rows each listing held that the trust filter dropped.
    filtered_out: usize,
    patches: Vec<(u64, String)>,
    /// Fail the next PATCH with this failure.
    patch_result: Option<PatchFailure>,
    listing_fails: bool,
    /// Answer the first N listings with no comments at all.
    miss_first: usize,
    /// The issue state word the next read answers; `open` unless set.
    state: Option<String>,
    /// Answer the state read with nothing, as a failed `gh api` does.
    state_unreadable: bool,
    state_reads: usize,
}

impl RenewForge for MemoryForge {
    fn comments(
        &mut self,
        _issue: u64,
        window: Option<&str>,
        _notes: &mut Vec<String>,
    ) -> Result<Listing, ()> {
        self.windows.push(window.map(str::to_string));
        if self.listing_fails {
            return Err(());
        }
        if self.miss_first > 0 {
            self.miss_first -= 1;
            return Ok(Listing::default());
        }
        let comments = window
            .map(|since| since.to_string())
            .and_then(|since| {
                self.comments
                    .first()
                    .and_then(|c| c.updated_at.clone())
                    .map(|at| (since, at))
            })
            .filter(|(since, at)| since == at)
            .or(Some((String::new(), String::new())))
            .map(|_| self.comments.clone())
            .unwrap_or_default();
        let listed = comments.len() + self.filtered_out;
        Ok(Listing { comments, listed })
    }

    fn issue_state(&mut self, _issue: u64, notes: &mut Vec<String>) -> Option<String> {
        self.state_reads += 1;
        if self.state_unreadable {
            notes.push("ERROR: issue state read failed".to_string());
            return None;
        }
        Some(self.state.clone().unwrap_or_else(|| "open".to_string()))
    }

    fn patch(
        &mut self,
        _issue: u64,
        comment_id: u64,
        body: &str,
        _notes: &mut Vec<String>,
    ) -> Result<(), PatchFailure> {
        if let Some(failure) = self.patch_result.take() {
            return Err(failure);
        }
        self.patches.push((comment_id, body.to_string()));
        Ok(())
    }
}

const MARKER: &str = "<!-- loom:lease host=h sweep=s -->";

#[test]
fn start_parses_the_script_argv_and_defaults_from_the_environment() {
    let request = StartRequest::parse(&args(&["6180", "--interval", "7", "--host", "h"])).unwrap();
    assert_eq!(request.issue, 6180);
    assert_eq!(request.interval, "7");
    assert_eq!(request.max_age, env_or(MAX_AGE_ENV, DEFAULT_MAX_AGE_SECS));
    let bare = StartRequest::parse(&args(&["6180"])).unwrap();
    assert_eq!(bare.interval, env_or(INTERVAL_ENV, DEFAULT_INTERVAL_SECS));
    assert!(bare.watch_pid.is_none() && bare.watch_ident.is_none());
    assert_eq!(request.host.as_deref(), Some("h"));
    assert!(request.sweep_id.is_none());
    for bad in [
        vec!["start"],
        vec!["start", "abc"],
        vec!["start", "6180", "--bogus", "x"],
    ] {
        assert!(StartRequest::parse(&args(&bad[1..])).is_err(), "{bad:?}");
    }
}

#[test]
fn start_refuses_an_identity_pair_that_could_never_match() {
    let ok = StartRequest {
        issue: 1,
        interval: "300".into(),
        watch_pid: None,
        watch_ident: None,
        max_age: "0".into(),
        host: Some("h".into()),
        sweep_id: Some("s".into()),
    };
    assert!(ok.validate().is_ok(), "neither flag given stays legal");
    let neither = StartRequest {
        host: None,
        sweep_id: None,
        ..ok.clone()
    };
    assert!(neither.validate().is_ok());
    for (host, sweep_id, needle) in [
        (
            Some("a b".to_string()),
            Some(String::new()),
            "--host must not contain whitespace",
        ),
        (Some("h".into()), Some("a b".into()), "--sweep-id must not contain whitespace"),
        (Some("h".into()), None, "without a non-empty --sweep-id"),
        (None, Some("s".into()), "without a non-empty --host"),
    ] {
        let request = StartRequest {
            host,
            sweep_id,
            ..ok.clone()
        };
        let why = request.validate().unwrap_err();
        assert!(why.starts_with("ERROR: start: ") && why.contains(needle), "{why}");
        assert!(why.contains("read -r LEASE_HOST LEASE_SWEEP"), "{why}");
    }
    for (field, value, needle) in [
        ("interval", "0", "--interval must be a positive integer"),
        ("interval", "abc", "--interval must be a positive integer"),
        ("max-age", "-1", "max age must be a non-negative integer"),
        ("max-age", "", "max age must be a non-negative integer"),
    ] {
        let mut request = ok.clone();
        match field {
            "interval" => request.interval = value.to_string(),
            _ => request.max_age = value.to_string(),
        }
        assert!(request.validate().unwrap_err().contains(needle), "{field}={value:?}");
    }
}

#[test]
fn renew_once_parses_its_flags_and_keeps_usage_errors_at_the_verb() {
    let request = OnceRequest::parse(&args(&[
        "6180",
        "--host",
        "h",
        "--sweep-id",
        "s",
        "--cached-lease",
        "42@2026-10-01T00:00:00Z",
    ]))
    .unwrap();
    assert_eq!(request.host.as_deref(), Some("h"));
    assert_eq!(request.sweep_id.as_deref(), Some("s"));
    assert_eq!(request.cached.as_deref(), Some("42@2026-10-01T00:00:00Z"));
    for bad in [
        vec!["renew-once"],
        vec!["renew-once", "x"],
        vec!["renew-once", "1", "--nope"],
    ] {
        assert!(OnceRequest::parse(&args(&bad[1..])).is_err(), "{bad:?}");
    }
    assert!(cache_is_well_formed("42@2026-10-01T05:00:00Z"));
    assert!(!cache_is_well_formed("42@null"));
    assert!(!cache_is_well_formed("4a@2026"));
    assert!(!cache_is_well_formed("42"));
    assert!(!cache_is_well_formed("42@2026-10-01T05:00:00Z&x=1"));
}

#[test]
fn a_renewal_rewrites_the_trailer_and_keeps_the_first_line_marker() {
    let now = DateTime::parse_from_rfc3339("2026-10-01T06:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let first = renewed_body(&format!("{MARKER}\nprose"), now);
    assert_eq!(
        first,
        format!(
            "{MARKER}\nprose\n\n<!-- loom:lease-renewed at=2026-10-01T06:00:00Z \
             by=sweep-lease-renew.sh (#6180) -->"
        )
    );
    let second = renewed_body(&first, now);
    assert_eq!(second, first, "a second renewal replaces the trailer");
    let trailing = renewed_body(&format!("{MARKER}\n\n\n"), now);
    assert!(trailing.starts_with(&format!("{MARKER}\n\n<!--")), "{trailing}");
}

#[test]
fn the_cycle_renews_the_newest_matching_lease_and_reports_its_cursor() {
    let mut forge = MemoryForge {
        comments: vec![
            comment(1, "unrelated"),
            comment(42, MARKER),
            comment(43, "<!-- loom:lease host=other sweep=x -->\nprose"),
        ],
        ..MemoryForge::default()
    };
    let mut notes = Vec::new();
    let outcome = renew_once(
        &OnceRequest {
            issue: 6180,
            host: None,
            sweep_id: None,
            cached: None,
        },
        &mut forge,
        Utc::now(),
        &mut notes,
    );
    assert_eq!(outcome, Outcome::Renewed { cache: None });
    assert_eq!(forge.patches.len(), 1);
    assert_eq!(forge.patches[0].0, 43, "newest wins without an exact pair");
    assert!(
        notes[0].starts_with("renewed lease comment 43 for issue #6180 at "),
        "{notes:?}"
    );
    assert!(notes[0].ends_with("lease-cache=43@null"), "{notes:?}");

    let mut forge = MemoryForge {
        comments: vec![
            comment(10, MARKER),
            comment(99, "<!-- loom:lease host=peer sweep=p -->"),
        ],
        ..MemoryForge::default()
    };
    let mut notes = Vec::new();
    let outcome = renew_once(
        &OnceRequest {
            issue: 6485,
            host: Some("h".into()),
            sweep_id: Some("s".into()),
            cached: None,
        },
        &mut forge,
        Utc::now(),
        &mut notes,
    );
    assert_eq!(outcome, Outcome::Renewed { cache: None });
    assert_eq!(forge.patches[0].0, 10, "an exact pair renews only its own lease");
}

#[test]
fn the_own_yield_guard_never_patches_and_exits_four() {
    let mut forge = MemoryForge {
        comments: vec![
            comment(55, MARKER),
            comment(
                56,
                "<!-- loom:lease-yield host=h sweep=s earliest_host=o earliest_sweep=p -->",
            ),
        ],
        ..MemoryForge::default()
    };
    let mut notes = Vec::new();
    let outcome = renew_once(
        &OnceRequest {
            issue: 6485,
            host: None,
            sweep_id: None,
            cached: None,
        },
        &mut forge,
        Utc::now(),
        &mut notes,
    );
    assert_eq!(outcome, Outcome::Yielded);
    assert!(forge.patches.is_empty());
    assert_eq!(OnceRequest::code(&outcome), EX_YIELDED);
    assert!(notes[0].contains("#6485 own-yield guard") && notes[0].contains("host=h sweep=s"));
}

#[test]
fn no_lease_is_exit_two_and_a_partial_pair_is_a_usage_error() {
    let mut forge = MemoryForge::default();
    let mut notes = Vec::new();
    let outcome = renew_once(
        &OnceRequest {
            issue: 6180,
            host: None,
            sweep_id: None,
            cached: None,
        },
        &mut forge,
        Utc::now(),
        &mut notes,
    );
    assert_eq!(outcome, Outcome::NoLease);
    assert_eq!(OnceRequest::code(&outcome), EX_NO_LEASE);
    assert!(notes[0].contains("nothing to renew (#6180)"), "{notes:?}");
    let outcome = renew_once(
        &OnceRequest {
            issue: 6180,
            host: Some("h".into()),
            sweep_id: None,
            cached: None,
        },
        &mut forge,
        Utc::now(),
        &mut notes,
    );
    assert_eq!(outcome, Outcome::Failed);
    assert!(notes[1].contains("--host and --sweep-id must both be given"), "{notes:?}");
}

#[test]
fn the_cached_window_relists_on_a_missing_comment_and_a_patch_404() {
    let mut forge = MemoryForge {
        comments: vec![Comment {
            id: Some(42),
            body: MARKER.to_string(),
            updated_at: Some("2026-10-01T05:00:00Z".into()),
            created_at: None,
        }],
        ..MemoryForge::default()
    };
    let request = OnceRequest {
        issue: 10021,
        host: None,
        sweep_id: None,
        cached: Some("42@2026-10-01T05:00:00Z".into()),
    };
    let mut notes = Vec::new();
    renew_once(&request, &mut forge, Utc::now(), &mut notes);
    assert_eq!(forge.windows, vec![Some("2026-10-01T05:00:00Z".to_string())]);
    assert_eq!(forge.patches.len(), 1);

    // The cached comment is gone from the window: one full re-list.
    let mut forge = MemoryForge::default();
    let mut notes = Vec::new();
    let outcome = renew_once(&request, &mut forge, Utc::now(), &mut notes);
    assert_eq!(outcome, Outcome::NoLease);
    assert_eq!(forge.windows, vec![Some("2026-10-01T05:00:00Z".to_string()), None]);
    assert!(notes[0].contains("lease-fallback=missing-comment"), "{notes:?}");

    // A PATCH 404 on the cached path re-lists too (#10021).
    let mut forge = MemoryForge {
        comments: vec![Comment {
            id: Some(42),
            body: MARKER.to_string(),
            updated_at: Some("2026-10-01T05:00:00Z".to_string()),
            created_at: None,
        }],
        patch_result: Some(PatchFailure::NotFound),
        ..MemoryForge::default()
    };
    let mut notes = Vec::new();
    let outcome = renew_once(&request, &mut forge, Utc::now(), &mut notes);
    assert_eq!(
        outcome,
        Outcome::Renewed {
            cache: Some("42@2026-10-01T05:00:00Z".into())
        }
    );
    assert_eq!(forge.windows.len(), 2);
    assert!(notes[0].contains("lease-fallback=patch-404"), "{notes:?}");
    assert_eq!(forge.patches.len(), 1, "the re-listed cycle PATCHed once");
}

#[test]
fn a_full_window_relists_even_when_the_filter_drops_rows_from_it() {
    let request = OnceRequest {
        issue: 10021,
        host: None,
        sweep_id: None,
        cached: Some("42@2026-10-01T05:00:00Z".into()),
    };
    for (filtered_out, listings) in [(WINDOW_PAGE - 2, 1), (WINDOW_PAGE - 1, 2)] {
        let mut forge = MemoryForge {
            comments: vec![Comment {
                updated_at: Some("2026-10-01T05:00:00Z".into()),
                ..comment(42, MARKER)
            }],
            filtered_out,
            ..MemoryForge::default()
        };
        let mut notes = Vec::new();
        renew_once(&request, &mut forge, Utc::now(), &mut notes);
        assert_eq!(forge.windows.len(), listings, "{filtered_out}: {notes:?}");
        assert_eq!(
            notes[0].contains("lease-fallback=full-window"),
            listings == 2,
            "{filtered_out}: {notes:?}"
        );
        assert_eq!(forge.patches.len(), 1);
    }
}

fn plan() -> LoopPlan {
    LoopPlan {
        issue: 6180,
        interval: 300,
        watch_pid: std::process::id(),
        watch_ident: None,
        max_age: 86400,
        host: "h".into(),
        sweep_id: "s".into(),
    }
}

#[test]
fn the_exit_line_names_its_reason_and_the_watched_pid() {
    assert_eq!(
        exit_line(6180, Exit::WatchEnded, 42, ""),
        "sweep-lease-renew: renewal loop for issue #6180 exiting: reason=watch-ended watched_pid=42"
    );
    assert_eq!(
        exit_line(6180, Exit::GateStop(None), 42, "lease renewer check exit 3 gate_receipt=none"),
        "sweep-lease-renew: renewal loop for issue #6180 exiting: reason=gate-stop watched_pid=42 lease renewer check exit 3 gate_receipt=none"
    );
    assert_eq!(Exit::GateStop(None).receipt(), None);
    assert_eq!(Exit::GateStop(Some("closed")).receipt(), Some("closed"));
    assert_eq!(Exit::AgeCap.receipt(), Some("age-cap"));
    let started = Utc::now();
    assert!(!age_cap_reached(started, started, 0), "0 is unbounded");
    assert!(!age_cap_reached(started, started, 60));
    assert!(age_cap_reached(started, started + chrono::Duration::seconds(60), 60));
}

#[test]
fn the_heartbeat_path_is_the_one_the_fence_reads() {
    let _serial = loop_tests().lock().unwrap_or_else(|p| p.into_inner());
    let dir = std::path::Path::new("/state/heartbeat");
    let path = heartbeat::path_in(dir, 10238, "y-host", "y-sweep-hb").unwrap();
    let name = path.file_name().unwrap().to_str().unwrap();
    assert!(name.starts_with("issue-10238-") && name.ends_with(".heartbeat"), "{name}");
    let digest = hex::encode(sha2::Sha256::digest(b"y-host|y-sweep-hb"));
    assert!(name.contains(&digest[..16]));
    let temp = tempfile::tempdir().unwrap();
    std::env::set_var(lease_renewer::STATE_DIR_ENV, temp.path());
    let mut beat = heartbeat::Heartbeat::of(&plan());
    assert!(beat.path.is_some());
    let mut warned = None;
    beat.write(&plan(), "failed", "renew-once-exit-1", |warn| warned = Some(warn.to_string()));
    assert!(warned.is_none());
    let text = std::fs::read_to_string(beat.path.as_ref().unwrap()).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines,
        [
            "issue=6180",
            "host=h",
            "sweep=s",
            lines[3],
            "interval=300",
            "renewal=failed",
            "detail=renew-once-exit-1",
        ]
    );
    assert!(text.lines().nth(3).unwrap().starts_with("cycle_at="));
    beat.forget();
    assert!(!beat.path.as_ref().unwrap().exists());
    std::env::remove_var(lease_renewer::STATE_DIR_ENV);
}

// --- The detached loop's decisions --------------------------------------------
//
// Each loop below runs on the real clock (its sleep is whole seconds, as the
// script's `sleep "$interval"` is) and is bounded by `--max-age`, so a test
// lasts as many seconds as its loop has cycles.

/// The loop tests set process-wide variables (the state directory, the
/// dispatch marker), so they take turns.
fn loop_tests() -> &'static std::sync::Mutex<()> {
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    &SERIAL
}

/// A forge the loop is handed by value while the test keeps a handle.
#[derive(Clone, Default)]
struct SharedForge(std::rc::Rc<std::cell::RefCell<MemoryForge>>);

impl RenewForge for SharedForge {
    fn comments(
        &mut self,
        issue: u64,
        window: Option<&str>,
        notes: &mut Vec<String>,
    ) -> Result<Listing, ()> {
        self.0.borrow_mut().comments(issue, window, notes)
    }

    fn issue_state(&mut self, issue: u64, notes: &mut Vec<String>) -> Option<String> {
        self.0.borrow_mut().issue_state(issue, notes)
    }

    fn patch(
        &mut self,
        issue: u64,
        comment_id: u64,
        body: &str,
        notes: &mut Vec<String>,
    ) -> Result<(), PatchFailure> {
        self.0.borrow_mut().patch(issue, comment_id, body, notes)
    }
}

const LOOP_TOKEN: &str = "loop-token";

/// One loop's argv: one-second cycles under a `max_age`-second cap, on the
/// "newest wins" identity (so no heartbeat and no receipt), watching `pid`.
fn loop_args(issue: u64, watch_pid: u32, watch_ident: Option<&str>, max_age: u64) -> LoopArgs {
    LoopArgs {
        issue,
        interval: 1,
        watch_pid,
        watch_ident: watch_ident.map(str::to_string),
        max_age,
        host: None,
        sweep_id: None,
        token: LOOP_TOKEN.to_string(),
    }
}

/// Run the loop over `forge`, on an empty renewer state directory, and hand
/// back its log.
fn run_loop_over(args: &LoopArgs, forge: &SharedForge) -> String {
    let state_dir = tempfile::tempdir().unwrap();
    std::env::set_var(lease_renewer::STATE_DIR_ENV, state_dir.path());
    let mut log = Vec::new();
    run_loop_with(args, &mut log, &|| forge.clone());
    std::env::remove_var(lease_renewer::STATE_DIR_ENV);
    String::from_utf8(log).unwrap()
}

#[test]
fn a_loop_stops_at_the_age_cap_while_its_watch_still_lives() {
    let _serial = loop_tests().lock().unwrap_or_else(|p| p.into_inner());
    let forge = SharedForge::default();
    let log = run_loop_over(&loop_args(176291, std::process::id(), None, 1), &forge);
    assert!(
        log.contains("exiting: reason=age-cap watched_pid=")
            && log.contains(
                "1s absolute lifetime cap (SWEEP_LEASE_RENEW_MAX_AGE_SECS / --max-age, #7825)"
            ),
        "{log}"
    );
    assert_eq!(forge.0.borrow().state_reads, 0, "the cap ends the loop before its first cycle");
}

#[test]
fn a_loop_ends_when_its_watch_does() {
    let _serial = loop_tests().lock().unwrap_or_else(|p| p.into_inner());
    let mut child = std::process::Command::new("sleep")
        .arg("0.2")
        .spawn()
        .unwrap();
    let watch = child.id();
    let reaper = std::thread::spawn(move || child.wait());
    let forge = SharedForge::default();
    let log = run_loop_over(&loop_args(176292, watch, None, 30), &forge);
    reaper.join().unwrap().unwrap();
    assert!(
        log.contains(&format!(
            "sweep-lease-renew: renewal loop for issue #176292 exiting: reason=watch-ended \
             watched_pid={watch}"
        )),
        "{log}"
    );
    assert_eq!(forge.0.borrow().state_reads, 0, "a dead watch is never read past");
}

#[test]
fn a_changed_watch_identity_reads_as_dead() {
    let _serial = loop_tests().lock().unwrap_or_else(|p| p.into_inner());
    let forge = SharedForge::default();
    let watch = std::process::id();
    let log = run_loop_over(&loop_args(176293, watch, Some("starttime:1"), 30), &forge);
    assert!(
        log.contains(&format!(
            "renewal loop for issue #176293 exiting: reason=watch-ended watched_pid={watch}"
        )),
        "a live pid under another identity is not the watched process: {log}"
    );
    assert_eq!(forge.0.borrow().state_reads, 0);
}

#[test]
fn a_closed_issue_stops_the_loop_at_the_gate() {
    let _serial = loop_tests().lock().unwrap_or_else(|p| p.into_inner());
    let forge = SharedForge::default();
    forge.0.borrow_mut().state = Some("closed".into());
    let log = run_loop_over(&loop_args(176294, std::process::id(), None, 20), &forge);
    assert!(log.contains("issue is closed (#10229)"), "the gate's reason is logged: {log}");
    assert!(
        log.contains("exiting: reason=gate-stop watched_pid=")
            && log.contains("lease renewer check exit 3 gate_receipt=closed"),
        "{log}"
    );
    assert!(forge.0.borrow().patches.is_empty(), "a closed issue is never PATCHed");
}

#[test]
fn an_unreadable_issue_state_skips_the_patch() {
    let _serial = loop_tests().lock().unwrap_or_else(|p| p.into_inner());
    let forge = SharedForge::default();
    forge.0.borrow_mut().state_unreadable = true;
    forge.0.borrow_mut().comments = vec![comment(42, MARKER)];
    let log = run_loop_over(&loop_args(176295, std::process::id(), None, 2), &forge);
    assert!(
        log.contains("ERROR: issue state read failed"),
        "the read's own diagnostic: {log}"
    );
    assert!(
        log.contains("issue state unverified this cycle; skipping renewal (#10229)"),
        "{log}"
    );
    assert!(
        log.contains("exiting: reason=age-cap"),
        "the loop outlives the skipped cycle: {log}"
    );
    let forge = forge.0.borrow();
    assert!(forge.patches.is_empty(), "no PATCH on an unverified state");
    assert!(forge.state_reads >= 1);
}

#[test]
fn two_consecutive_lease_misses_end_the_loop() {
    let _serial = loop_tests().lock().unwrap_or_else(|p| p.into_inner());
    let forge = SharedForge::default();
    let log = run_loop_over(&loop_args(176296, std::process::id(), None, 20), &forge);
    assert!(
        log.contains("exiting: reason=no-lease watched_pid=")
            && log.contains("no lease comment to renew on two consecutive cycles (#10229)"),
        "{log}"
    );
    assert_eq!(forge.0.borrow().state_reads, 2, "the second miss, not the age cap, ended it");
}

#[test]
fn a_successful_cycle_resets_the_miss_count() {
    let _serial = loop_tests().lock().unwrap_or_else(|p| p.into_inner());
    let forge = SharedForge::default();
    // Cycle 1 finds nothing; cycle 2 renews; cycle 3 misses again.
    {
        let mut inner = forge.0.borrow_mut();
        inner.miss_first = 1;
        inner.comments = vec![comment(42, MARKER)];
    }
    let log = run_loop_over(&loop_args(176297, std::process::id(), None, 4), &forge);
    assert!(
        log.contains("exiting: reason=age-cap"),
        "a miss either side of a renewal is not two in a row: {log}"
    );
    let forge = forge.0.borrow();
    assert_eq!(forge.state_reads, 3, "three cycles ran");
    assert_eq!(
        forge.patches.len(),
        2,
        "each cycle that found the lease renewed it; only the first missed"
    );
}

#[test]
fn the_own_yield_guard_ends_the_loop() {
    let _serial = loop_tests().lock().unwrap_or_else(|p| p.into_inner());
    let forge = SharedForge::default();
    forge.0.borrow_mut().comments = vec![
        comment(55, MARKER),
        comment(56, "<!-- loom:lease-yield host=h sweep=s earliest_host=o earliest_sweep=p -->"),
    ];
    let log = run_loop_over(&loop_args(176299, std::process::id(), None, 20), &forge);
    assert!(
        log.contains("exiting: reason=yielded watched_pid=")
            && log.contains("renew-once reported the own-yield guard (exit 4, #6485)"),
        "{log}"
    );
    assert!(forge.0.borrow().patches.is_empty(), "a yielded lease is never renewed");
}

#[test]
fn a_dispatched_loop_reads_no_state_and_asserts_open() {
    let _serial = loop_tests().lock().unwrap_or_else(|p| p.into_inner());
    std::env::set_var("LOOM_SWEEP_LEASE_RENEW_SOURCE", "dispatch");
    let forge = SharedForge::default();
    // Read, this state would stop the loop at its first cycle.
    forge.0.borrow_mut().state = Some("closed".into());
    forge.0.borrow_mut().comments = vec![comment(42, MARKER)];
    let log = run_loop_over(&loop_args(176300, std::process::id(), None, 2), &forge);
    std::env::remove_var("LOOM_SWEEP_LEASE_RENEW_SOURCE");
    assert_eq!(
        forge.0.borrow().state_reads,
        0,
        "the dispatch's child pid already bounds the loop (#10348)"
    );
    assert_eq!(forge.0.borrow().patches.len(), 1, "the cycle ran to its PATCH");
    assert!(log.contains("exiting: reason=age-cap"), "{log}");
}

#[test]
fn a_released_or_superseded_owner_stops_at_its_next_check() {
    let _serial = loop_tests().lock().unwrap_or_else(|p| p.into_inner());
    let cwd = std::env::current_dir().unwrap();
    let repo = lease_renewer::repo_identity(std::env::var("LOOM_REPO").ok().as_deref(), &cwd);
    for superseded in [true, false] {
        let state_dir = tempfile::tempdir().unwrap();
        std::env::set_var(lease_renewer::STATE_DIR_ENV, state_dir.path());
        let store = Store::from_env();
        let key = Key {
            repo: repo.clone(),
            host: String::new(),
            sweep: String::new(),
            issue: 176298,
        };
        let (needle, receipt) = if superseded {
            lease_renewer::claim(
                &store,
                &key,
                4242,
                "a-peer-token",
                &|_| String::new(),
                &|_, _| true,
            )
            .unwrap();
            ("ownership passed to renewer pid 4242 (#10229)", "gate_receipt=superseded")
        } else {
            lease_renewer::claim(
                &store,
                &key,
                std::process::id(),
                LOOP_TOKEN,
                &|_| String::new(),
                &|_, _| true,
            )
            .unwrap();
            lease_renewer::release(&store, &key.repo, key.issue, None, "", &|_, _| true, &|_| {})
                .unwrap();
            ("released (#10229)", "gate_receipt=released")
        };
        let forge = SharedForge::default();
        forge.0.borrow_mut().comments = vec![comment(42, MARKER)];
        let mut log = Vec::new();
        run_loop_with(&loop_args(176298, std::process::id(), None, 20), &mut log, &|| {
            forge.clone()
        });
        std::env::remove_var(lease_renewer::STATE_DIR_ENV);
        let log = String::from_utf8(log).unwrap();
        assert!(
            log.contains(needle)
                && log.contains("exiting: reason=gate-stop watched_pid=")
                && log.contains(receipt),
            "superseded={superseded}: {log}"
        );
        assert!(forge.0.borrow().patches.is_empty(), "no PATCH after the key changed hands");
    }
}
