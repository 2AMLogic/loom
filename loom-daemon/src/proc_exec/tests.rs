//! Tests for the bounded execution boundary (epic #7810, PR 1).
//!
//! These test the boundary *directly* rather than through a consumer. Every
//! case below is a distinction the pre-extraction executor could not make, or
//! made wrongly — so each one is a regression test with a known failing
//! predecessor, not a restatement of the implementation.

use super::*;
use std::process::Command;
use std::time::{Duration, Instant};

const GENEROUS: Duration = Duration::from_secs(10);

#[test]
fn observed_execution_exposes_actual_child_but_not_failed_spawn() {
    let mut observed = None;
    let completion = run_bounded_observed(Command::new("/bin/echo"), GENEROUS, |pid| {
        assert_ne!(pid, std::process::id());
        assert!(pid > 0);
        observed = Some(pid);
    })
    .expect("echo should spawn");
    assert!(observed.is_some());
    assert!(matches!(completion, Completion::Exited(output) if output.status.success()));
    let mut called = false;
    assert!(run_bounded_observed(Command::new("/missing/loom-canary-test"), GENEROUS, |_| {
        called = true
    })
    .is_err());
    assert!(!called, "failed spawn must not invent child ownership");
}

#[test]
fn a_successful_command_reports_its_bytes_and_zero_status() {
    let mut cmd = Command::new("/bin/echo");
    cmd.arg("hi");
    let c = run_bounded(cmd, GENEROUS).expect("echo should spawn");
    match c {
        Completion::Exited(o) => {
            assert!(o.status.success());
            assert_eq!(o.stdout, b"hi\n");
        }
        Completion::TimedOut { .. } => panic!("a fast command must not time out"),
    }
}

#[test]
fn a_nonzero_exit_is_a_completed_execution_not_a_failure_to_execute() {
    // The distinction the whole module exists for: `false` ran perfectly well.
    // Collapsing this into an error (or into GhResult's `success: bool`) is how
    // "the command failed" and "we could not ask" become the same thing.
    let cmd = Command::new("/bin/sh");
    let mut cmd = cmd;
    cmd.args(["-c", "exit 3"]);
    let c = run_bounded(cmd, GENEROUS).expect("sh should spawn");
    match c {
        Completion::Exited(o) => {
            assert!(!o.status.success());
            assert_eq!(o.status.code(), Some(3), "the exact exit code must survive");
        }
        Completion::TimedOut { .. } => panic!("exit 3 is immediate"),
    }
}

#[test]
fn stderr_is_captured_separately_from_stdout() {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "echo out; echo err >&2"]);
    let c = run_bounded(cmd, GENEROUS).expect("sh should spawn");
    let Completion::Exited(o) = c else {
        panic!("must complete")
    };
    assert_eq!(o.stdout, b"out\n");
    assert_eq!(o.stderr, b"err\n");
}

#[test]
fn a_missing_executable_is_a_spawn_error_not_a_timeout_and_not_an_exit() {
    let cmd = Command::new("/nonexistent/loom/definitely-not-here");
    match run_bounded(cmd, GENEROUS) {
        Err(ExecError::Spawn(e)) => {
            assert_eq!(e.kind(), std::io::ErrorKind::NotFound);
        }
        Err(ExecError::Collect(e)) => panic!("a missing binary never started: {e}"),
        Ok(c) => panic!("a missing binary cannot produce a completion: {c:?}"),
    }
}

#[test]
fn a_program_still_open_for_writing_is_waited_for_not_a_spawn_error() {
    // #15013: a sibling test thread's `fork` can hand its child a copy of the
    // write fd for microseconds, and an exec of the fixture in that window is
    // refused with ETXTBSY. Holding the fixture open for writing stands in for
    // that child; nothing ran while it was refused, so waiting is free.
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("busy");
    crate::exec_test_support::write_executable(&program, "#!/bin/sh\necho ready");

    let writer = std::fs::OpenOptions::new()
        .write(true)
        .open(&program)
        .unwrap();
    // Clock first: it must precede the releaser's `sleep` by construction, or
    // a late-scheduled parent could see less than 30 ms elapse (#15074).
    let started = Instant::now();
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        drop(writer);
    });
    crate::exec_test_support::reset_refused_execs();

    let completion = run_bounded(Command::new(&program), GENEROUS)
        .expect("the writer closes long before the deadline");
    let waited = started.elapsed();
    releaser.join().unwrap();

    // The refusal is the witness, not the duration: a spawn landing after the
    // writer closed is never refused, yet can still read >= 30 ms (#15668).
    assert!(
        crate::exec_test_support::take_refused_execs() >= 1,
        "the spawn was never refused, so no wait was exercised"
    );
    assert!(
        waited >= Duration::from_millis(30),
        "the program ran before its writer closed: {waited:?}"
    );
    assert!(
        matches!(completion, Completion::Exited(ref output) if output.stdout == b"ready\n"),
        "the waited-for program must run exactly once: {completion:?}"
    );
}

#[test]
#[cfg(unix)]
fn signal_termination_is_preserved_in_the_exit_status() {
    use std::os::unix::process::ExitStatusExt;
    // The child kills itself, so this is the CHILD's fate, not ours — it must
    // arrive as a completed execution carrying the signal, distinct from the
    // TimedOut case where the signal was our doing.
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "kill -TERM $$; sleep 5"]);
    let c = run_bounded(cmd, GENEROUS).expect("sh should spawn");
    match c {
        Completion::Exited(o) => {
            assert_eq!(o.status.code(), None, "a signalled process has no exit code");
            assert_eq!(o.status.signal(), Some(libc::SIGTERM), "the signal must survive");
        }
        Completion::TimedOut { .. } => panic!("the child died well inside the budget"),
    }
}

#[test]
fn non_utf8_output_survives_as_raw_bytes() {
    // Anything that decodes on the way out (String::from_utf8_lossy at the
    // boundary) silently corrupts binary payloads. Output must stay Vec<u8>.
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", r"printf 'a\377b'"]);
    let c = run_bounded(cmd, GENEROUS).expect("sh should spawn");
    let Completion::Exited(o) = c else {
        panic!("must complete")
    };
    assert_eq!(
        o.stdout,
        vec![b'a', 0xFF, b'b'],
        "0xFF is not valid UTF-8 and must not be replaced"
    );
    assert!(String::from_utf8(o.stdout).is_err(), "the fixture must really be non-UTF-8");
}

/// The headline regression. The pre-extraction executor polled `try_wait()`
/// without draining, so a child that filled the pipe blocked on write, never
/// exited, and the deadline fired — reporting a *timeout* for what was only a
/// large result. Measured on that implementation with a 3s budget: 64 KiB
/// completed, 128 KiB reported a timeout.
///
/// 4 MiB is far past any platform's pipe buffer (64 KiB on Linux, 64 KiB on
/// macOS), so this fails loudly against the old behaviour and passes only when
/// the pipes are genuinely drained concurrently.
#[test]
fn output_far_larger_than_a_pipe_buffer_completes_instead_of_looking_like_a_hang() {
    const SIZE: usize = 4 * 1024 * 1024;
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", &format!("head -c {SIZE} /dev/zero | tr '\\0' 'x'")]);

    let c = run_bounded(cmd, Duration::from_secs(30)).expect("sh should spawn");
    match c {
        Completion::Exited(o) => {
            assert!(o.status.success());
            assert_eq!(
                o.stdout.len(),
                SIZE,
                "every byte must be collected, not just the first pipe-full"
            );
        }
        Completion::TimedOut { stdout, .. } => panic!(
            "4 MiB of output was reported as a TIMEOUT after collecting {} bytes — \
             the pipe-buffer deadlock is back",
            stdout.len()
        ),
    }
}

#[test]
fn a_large_payload_on_stderr_also_completes() {
    // Both pipes need their own reader; draining only stdout leaves the same
    // deadlock one redirect away.
    const SIZE: usize = 1024 * 1024;
    let mut cmd = Command::new("/bin/sh");
    cmd.args([
        "-c",
        &format!("head -c {SIZE} /dev/zero | tr '\\0' 'y' >&2"),
    ]);
    let c = run_bounded(cmd, Duration::from_secs(30)).expect("sh should spawn");
    let Completion::Exited(o) = c else {
        panic!("1 MiB on stderr must not read as a timeout")
    };
    assert_eq!(o.stderr.len(), SIZE);
}

#[test]
fn both_pipes_filling_at_once_completes() {
    const SIZE: usize = 512 * 1024;
    let mut cmd = Command::new("/bin/sh");
    cmd.args([
        "-c",
        &format!("head -c {SIZE} /dev/zero | tr '\\0' 'o' & head -c {SIZE} /dev/zero | tr '\\0' 'e' >&2; wait"),
    ]);
    let c = run_bounded(cmd, Duration::from_secs(30)).expect("sh should spawn");
    let Completion::Exited(o) = c else {
        panic!("concurrent pipe pressure must not read as a timeout")
    };
    assert_eq!(o.stdout.len(), SIZE);
    assert_eq!(o.stderr.len(), SIZE);
}

#[test]
fn a_hung_command_times_out_promptly() {
    let mut cmd = Command::new("/bin/sleep");
    cmd.arg("30");
    let start = Instant::now();
    let c = run_bounded(cmd, Duration::from_millis(300)).expect("sleep should spawn");
    let elapsed = start.elapsed();
    assert!(matches!(c, Completion::TimedOut { .. }), "must report a timeout, got {c:?}");
    assert!(
        elapsed < Duration::from_secs(5),
        "kill-on-timeout should be prompt, took {elapsed:?}"
    );
}

#[test]
fn a_timeout_preserves_output_emitted_before_the_deadline() {
    // Discarding it (the old `Ok(None)`) throws away the diagnostic that
    // explains why the thing hung.
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "echo progress-so-far; sleep 30"]);
    let c = run_bounded(cmd, Duration::from_millis(400)).expect("sh should spawn");
    match c {
        Completion::TimedOut { stdout, .. } => {
            assert_eq!(stdout, b"progress-so-far\n", "pre-deadline output must survive the kill");
        }
        Completion::Exited(_) => panic!("sleep 30 cannot finish in 400ms"),
    }
}

/// The second regression. `Child::kill()` reaches only the immediate child, so
/// a process that had forked left descendants running past the deadline —
/// verified by pid rather than by process name, because a name-based count
/// silently matches the measuring command itself.
#[test]
#[cfg(unix)]
fn a_timeout_terminates_descendants_not_just_the_immediate_child() {
    let dir = std::env::temp_dir().join(format!("loom-proc-exec-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let pidfile = dir.join("grandchild.pid");
    let _ = std::fs::remove_file(&pidfile);

    let mut cmd = Command::new("/bin/sh");
    cmd.args([
        "-c",
        &format!("/bin/sleep 120 & echo $! > {}; exec /bin/sleep 120", pidfile.display()),
    ]);
    let c = run_bounded(cmd, Duration::from_millis(600)).expect("sh should spawn");
    assert!(matches!(c, Completion::TimedOut { .. }), "expected a timeout, got {c:?}");

    // Give the group kill a moment to be reaped before asking.
    std::thread::sleep(Duration::from_millis(300));

    let pid: i32 = std::fs::read_to_string(&pidfile)
        .expect("grandchild must have recorded its pid")
        .trim()
        .parse()
        .expect("pid must parse");
    assert!(pid > 0, "fixture must capture a real pid");

    // SAFETY: signal 0 performs error checking only; it never delivers a signal.
    let alive = unsafe { libc::kill(pid as libc::pid_t, 0) } == 0;
    if alive {
        // Do not leak the process if the assertion is about to fail.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    }
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        !alive,
        "grandchild pid {pid} outlived the deadline — the timeout killed only the immediate child"
    );
}

#[test]
fn succeeded_reports_false_for_a_timeout() {
    // A timeout must never read as success anywhere, including the convenience
    // accessors — that is the "never clean, never up to date" rule in miniature.
    let mut cmd = Command::new("/bin/sleep");
    cmd.arg("30");
    let c = run_bounded(cmd, Duration::from_millis(200)).expect("sleep should spawn");
    assert!(!c.succeeded());
    assert!(c.output().is_none(), "a timeout has no Output to hand back");
}

#[test]
fn succeeded_reports_false_for_a_nonzero_exit() {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "exit 1"]);
    let c = run_bounded(cmd, GENEROUS).expect("sh should spawn");
    assert!(!c.succeeded());
    assert!(c.output().is_some(), "a completed execution still yields its Output");
}

#[test]
fn capped_run_retains_at_most_cap_bytes_per_stream_and_still_drains() {
    let mut cmd = Command::new("sh");
    cmd.args([
        "-c",
        "head -c 300000 /dev/zero | tr '\\0' x; head -c 300000 /dev/zero | tr '\\0' y >&2; exit 3",
    ]);
    let Completion::Exited(output) =
        run_bounded_capped(cmd, Duration::from_secs(30), 1024).unwrap()
    else {
        panic!("timed out")
    };
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(output.stdout.len(), 1024);
    assert_eq!(output.stderr.len(), 1024);
}

#[test]
fn capped_run_keeps_normal_output_intact() {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "echo opencode 1.18.31"]);
    let Completion::Exited(output) =
        run_bounded_capped(cmd, Duration::from_secs(30), 1024).unwrap()
    else {
        panic!("timed out")
    };
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "opencode 1.18.31");
}

// ---- #10661: forwarding an interactive caller's signal --------------------

#[test]
fn forwarding_without_a_pending_signal_is_run_bounded() {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "echo out; exit 4"]);
    let completion = run_bounded_forwarding(
        cmd,
        Duration::from_secs(30),
        Duration::from_secs(1),
        &|| None,
        |_| {},
    )
    .unwrap();
    let Completion::Exited(output) = completion else {
        panic!("timed out")
    };
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "out");
}

#[test]
fn a_forwarded_signal_reaches_the_group_and_the_childs_own_exit_is_kept() {
    let start = Instant::now();
    let pending = move || (start.elapsed() >= Duration::from_millis(200)).then_some(libc::SIGTERM);
    let mut cmd = Command::new("sh");
    cmd.args([
        "-c",
        "trap 'kill $! 2>/dev/null; exit 9' TERM; sleep 30 & wait",
    ]);
    let completion = run_bounded_forwarding(
        cmd,
        Duration::from_secs(30),
        Duration::from_secs(10),
        &pending,
        |_| {},
    )
    .unwrap();
    let Completion::Exited(output) = completion else {
        panic!("timed out")
    };
    assert_eq!(output.status.code(), Some(9), "the child handled the forwarded SIGTERM");
    assert!(start.elapsed() < Duration::from_secs(10));
}

#[test]
fn a_child_ignoring_a_forwarded_signal_is_killed_after_the_grace() {
    let start = Instant::now();
    let pending = move || (start.elapsed() >= Duration::from_millis(100)).then_some(libc::SIGINT);
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "trap '' INT; sleep 30"]);
    let error = run_bounded_forwarding(
        cmd,
        Duration::from_secs(30),
        Duration::from_millis(300),
        &pending,
        |_| {},
    )
    .unwrap_err();
    assert!(
        matches!(&error, ExecError::Collect(e) if e.kind() == io::ErrorKind::Interrupted),
        "{error}"
    );
    assert!(start.elapsed() < Duration::from_secs(10), "{:?}", start.elapsed());
}

/// #11303 review: the leader handles the forwarded TERM by exiting while a
/// descendant ignores it. The group must still be killed within the grace and
/// reported as interrupted, not left running behind an `Exited` result.
#[test]
#[cfg(unix)]
fn a_leader_exiting_on_a_forwarded_stop_does_not_strand_a_term_ignoring_descendant() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("child.pid");
    let start = Instant::now();
    let pending = move || (start.elapsed() >= Duration::from_millis(500)).then_some(libc::SIGTERM);
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(format!(
        "(trap '' TERM; sleep 120) & echo $! >{}; trap 'exit 0' TERM; while :; do sleep 0.1; done",
        pidfile.display()
    ));
    let error = run_bounded_forwarding(
        cmd,
        Duration::from_secs(60),
        Duration::from_millis(600),
        &pending,
        |_| {},
    )
    .unwrap_err();
    assert!(
        matches!(&error, ExecError::Collect(e) if e.kind() == io::ErrorKind::Interrupted),
        "{error}"
    );
    let pid: i32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    // SAFETY: signal 0 only probes existence.
    assert!(unsafe { libc::kill(pid, 0) } != 0, "descendant {pid} survived the stop");
    assert!(start.elapsed() < Duration::from_secs(10), "{:?}", start.elapsed());
}

/// Issue #10799. A child that prints its answer and exits 0 while a descendant
/// still holds the pipe open longer than [`DRAIN_GRACE`] — the deterministic
/// stand-in for "the reader thread was not scheduled within 500ms on a loaded
/// host". The old fixed-grace drain returned `Exited` with exit 0 and EMPTY
/// stdout here; the answer must survive because the drain now uses the call's
/// remaining budget.
#[test]
#[cfg(unix)]
fn a_normal_exit_waits_out_a_descendant_holding_the_pipe_within_the_budget() {
    let mut cmd = Command::new("/bin/sh");
    cmd.args([
        "-c",
        "echo the-answer; echo diag >&2; (/bin/sleep 1.5) & exit 0",
    ]);
    let start = Instant::now();
    let c = run_bounded(cmd, GENEROUS).expect("sh should spawn");
    let elapsed = start.elapsed();
    let Completion::Exited(o) = c else {
        panic!("the child exited on its own; got {c:?}")
    };
    assert!(o.status.success());
    assert_eq!(o.stdout, b"the-answer\n", "stdout must not be lost to the drain grace");
    assert_eq!(o.stderr, b"diag\n", "stderr must not be lost to the drain grace");
    // Proves the fixture exercised the bug: the pipe really stayed open past
    // the old 500ms grace (twice over, once per stream).
    assert!(
        elapsed > DRAIN_GRACE * 2,
        "fixture did not hold the pipe past the old grace (took {elapsed:?})"
    );
}

/// Issue #10799. Same shape, but the descendant outlives the whole call
/// budget: the output cannot be known, so the result must be an explicit
/// `Collect(TimedOut)` — never `Exited` with empty stdout, which a caller
/// would read as "succeeded, printed nothing".
#[test]
#[cfg(unix)]
fn a_normal_exit_whose_pipe_outlives_the_budget_is_a_collect_error_not_empty_success() {
    for (label, script) in [
        ("stdout", "echo the-answer; (/bin/sleep 5) & exit 0"),
        // Only stderr held: a lost stderr must fail too, not read as "no diagnostic".
        ("stderr", "echo the-answer; (/bin/sleep 5 >/dev/null) & exit 0"),
    ] {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script]);
        let mut pgid = None;
        let start = Instant::now();
        let r = run_bounded_observed(cmd, Duration::from_millis(1000), |pid| pgid = Some(pid));
        let elapsed = start.elapsed();
        // Do not leak the descendant: it is still in the group this call created.
        if let Some(pgid) = pgid {
            // SAFETY: the group is still populated by the sleeping descendant,
            // so its pgid cannot have been reused.
            unsafe { libc::killpg(pgid as libc::pid_t, libc::SIGKILL) };
        }
        match r {
            Err(ExecError::Collect(e)) => {
                assert_eq!(e.kind(), io::ErrorKind::TimedOut, "{label}: {e}");
                assert!(e.to_string().contains(label), "{label}: error must name the stream: {e}");
            }
            other => panic!("{label}: expected Collect(TimedOut), got {other:?}"),
        }
        assert!(
            elapsed < Duration::from_secs(4),
            "{label}: the drain must stay bounded by the call budget (took {elapsed:?})"
        );
    }
}

// ---- #15581: file-backed combined-stream bounded runner -------------------

#[test]
fn run_bounded_to_file_captures_combined_stdout_and_stderr_and_unlinks_on_drop() {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "echo out-line; echo err-line >&2; exit 7"]);

    let out = run_bounded_to_file(cmd, GENEROUS, "loom-proc-exec-test-").expect("sh should spawn");
    match out.completion() {
        FileCompletion::Exited(status) => {
            assert_eq!(status.code(), Some(7), "exact exit code must survive");
        }
        FileCompletion::TimedOut => panic!("fast command must not time out"),
    }

    let path = out.path().to_path_buf();
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .expect("temp file must have a UTF-8 file name");
    assert!(
        file_name.starts_with("loom-proc-exec-test-") && file_name.ends_with(".log"),
        "temp file name must honor prefix and .log suffix, got {file_name}"
    );
    assert!(path.exists(), "temp file must exist while BoundedFileOutput is alive");

    let text = std::fs::read_to_string(&path).expect("log file must be readable");
    assert!(text.contains("out-line"), "stdout must be captured, got: {text:?}");
    assert!(text.contains("err-line"), "stderr must be captured, got: {text:?}");

    drop(out);
    assert!(!path.exists(), "temp file must be unlinked on drop");
}

#[test]
fn run_bounded_to_file_missing_executable_is_spawn_error() {
    let cmd = Command::new("/nonexistent/loom/definitely-not-here");
    match run_bounded_to_file(cmd, GENEROUS, "loom-proc-exec-spawn-err-") {
        Err(ExecError::Spawn(e)) => {
            assert_eq!(e.kind(), io::ErrorKind::NotFound);
        }
        Err(ExecError::Collect(e)) => panic!("a missing binary never started: {e}"),
        Ok(out) => panic!("a missing binary cannot produce a completion: {out:?}"),
    }
}

#[test]
#[cfg(unix)]
fn run_bounded_to_file_timeout_terminates_descendants_and_preserves_partial_output() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("grandchild.pid");

    let mut cmd = Command::new("/bin/sh");
    cmd.args([
        "-c",
        &format!(
            "echo before-hang; echo err-before-hang >&2; /bin/sleep 120 & echo $! > '{}'; exec /bin/sleep 120",
            pidfile.display()
        ),
    ]);
    let out = run_bounded_to_file(cmd, Duration::from_millis(600), "loom-proc-exec-timeout-")
        .expect("sh should spawn");
    assert_eq!(out.completion(), FileCompletion::TimedOut);

    let text = std::fs::read_to_string(out.path()).expect("partial log file must be readable");
    assert!(
        text.contains("before-hang"),
        "stdout before timeout must survive, got: {text:?}"
    );
    assert!(
        text.contains("err-before-hang"),
        "stderr before timeout must survive, got: {text:?}"
    );

    let pid: i32 = std::fs::read_to_string(&pidfile)
        .expect("grandchild must have recorded its pid")
        .trim()
        .parse()
        .expect("pid must parse");
    assert!(pid > 0, "fixture must capture a real pid");

    let mut alive = true;
    let reap_deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < reap_deadline {
        // SAFETY: signal 0 performs error checking only; it never delivers a signal.
        if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0 {
            alive = false;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if alive {
        // Do not leak the process if the assertion is about to fail.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    }
    assert!(
        !alive,
        "grandchild pid {pid} outlived the deadline — timeout killed only the immediate child"
    );

    let path = out.path().to_path_buf();
    drop(out);
    assert!(!path.exists(), "temp file must be unlinked on drop after timeout");
}

/// A host at its task limit refuses a new thread with `EAGAIN`. As a
/// `thread::spawn` panic that refusal unwound the work finder's tick for good
/// and left its child a zombie (#17310): it must fail the call instead, and
/// reap the child first.
#[test]
#[cfg(unix)]
fn a_refused_reader_thread_fails_the_call_and_reaps_the_child_instead_of_panicking() {
    crate::exec_test_support::refuse_reader_starts([true, true]);
    let mut observed = None;
    let mut cmd = Command::new("/bin/sleep");
    cmd.arg("30");
    let result = run_bounded_observed(cmd, GENEROUS, |pid| {
        observed = Some((pid, proc_start_time(pid)));
    });
    let Err(ExecError::Collect(error)) = result else {
        panic!("a refused reader thread is a collection failure, got {result:?}");
    };
    assert_eq!(error.raw_os_error(), Some(libc::EAGAIN));
    assert_reaped(observed);
}

/// The stdout reader started and only the stderr one was refused: the same
/// failure, so the started reader is not left behind on a child nobody waits
/// for.
#[test]
#[cfg(unix)]
fn a_refused_stderr_reader_fails_the_call_the_same_way() {
    crate::exec_test_support::refuse_reader_starts([false, true]);
    let mut observed = None;
    let mut cmd = Command::new("/bin/sleep");
    cmd.arg("30");
    let result = run_bounded_observed(cmd, GENEROUS, |pid| {
        observed = Some((pid, proc_start_time(pid)));
    });
    let Err(ExecError::Collect(error)) = result else {
        panic!("a refused reader thread is a collection failure, got {result:?}");
    };
    assert_eq!(error.raw_os_error(), Some(libc::EAGAIN));
    assert_reaped(observed);
}

/// A reader that was refused must not poison the ones after it.
#[test]
#[cfg(unix)]
fn a_reader_start_after_a_refusal_proceeds_normally() {
    crate::exec_test_support::refuse_reader_starts([true]);
    assert!(run_bounded(Command::new("/bin/true"), GENEROUS).is_err());
    let mut cmd = Command::new("/bin/echo");
    cmd.arg("back");
    let Completion::Exited(output) = run_bounded(cmd, GENEROUS).expect("echo should spawn") else {
        panic!("a fast command must not time out");
    };
    assert_eq!(output.stdout, b"back\n");
}

/// `/proc/<pid>/stat`'s start time (field 22): the identity of whatever runs
/// as `pid`, so a reaped pid reused by a newer process is not mistaken for the
/// child. `None` when nothing runs as `pid`, or off Linux.
#[cfg(target_os = "linux")]
fn proc_start_time(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = stat.rsplit_once(')')?.1;
    // Fields from `state` (3rd) on: the start time is the 20th of them.
    after_comm.split_whitespace().nth(19)?.parse().ok()
}

#[cfg(all(unix, not(target_os = "linux")))]
fn proc_start_time(_pid: u32) -> Option<u64> {
    None
}

/// The child observed at spawn is gone: `wait` returned, so it is not a
/// zombie either. Off Linux only the call's return is proof.
#[cfg(unix)]
fn assert_reaped(observed: Option<(u32, Option<u64>)>) {
    let (pid, started) = observed.expect("the child started before its readers were refused");
    #[cfg(target_os = "linux")]
    {
        assert!(started.is_some(), "the running child's start time must be readable");
        assert_ne!(
            proc_start_time(pid),
            started,
            "pid {pid} is still the child: it was left unreaped"
        );
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (pid, started);
}

#[cfg(unix)]
#[test]
fn a_tight_run_gives_up_on_a_held_pipe_at_its_deadline() {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "sleep 2 & exit 0"]);
    let started = Instant::now();
    let result = run_bounded_tight(cmd, Duration::from_millis(100), || false);
    assert!(matches!(result, Err(ExecError::Collect(_))), "{result:?}");
    // The ordinary run waits at least DRAIN_GRACE here.
    assert!(started.elapsed() < DRAIN_GRACE, "{:?}", started.elapsed());
}
