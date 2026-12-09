use super::*;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const S: Duration = Duration::from_secs(1);

fn liveness(task: &'static str) -> Liveness {
    Liveness {
        task,
        interval: 60 * S,
        stale_after: 3600 * S,
    }
}

fn alive(task: &str) -> bool {
    task_liveness::snapshot()
        .into_iter()
        .find(|e| e.task == task)
        .unwrap()
        .alive
}

/// A current-thread runtime, so every log line the supervisor emits lands on
/// the calling thread, where `capture_logs` collects it.
fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
}

#[test]
fn the_backoff_doubles_to_its_cap_and_resets_after_a_healthy_run() {
    let mut backoff = Backoff::default();
    let quick = S;
    let delays: Vec<u64> = (0..7)
        .map(|_| backoff.delay_after(quick).as_secs())
        .collect();
    assert_eq!(delays, [30, 60, 120, 240, 480, 600, 600]);
    assert_eq!(backoff.delay_after(HEALTHY_RUN), RESPAWN_INITIAL);
    assert_eq!(backoff.delay_after(quick), 2 * RESPAWN_INITIAL);
}

#[test]
fn work_finder_liveness_window_outlasts_a_tick_the_watchdog_allows() {
    let l = Liveness::work_finder(60 * S);
    assert_eq!(l.task, "work_finder");
    // 2 x 60 s + 60 s grace + 3 x 90 s budget + 900 s pre-span allowance.
    assert_eq!(l.stale_after, 1350 * S);
}

/// The loop's first task panics mid-tick; the supervisor logs one ERROR with
/// the panic message and tick number, then respawns a loop that ticks again.
#[test]
fn a_panicking_loop_is_respawned_and_ticks_again() {
    let starts = Arc::new(Mutex::new(Vec::new()));
    let ticks = Arc::new(AtomicUsize::new(0));
    let logs = crate::test_log_capture::capture_logs(|| {
        runtime().block_on(async {
            let (respawned_tx, mut respawned_rx) = tokio::sync::mpsc::unbounded_channel();
            let spawn = {
                let starts = Arc::clone(&starts);
                let ticks = Arc::clone(&ticks);
                move |start: Start| {
                    starts.lock().unwrap().push(start);
                    let ticks = Arc::clone(&ticks);
                    let respawned_tx = respawned_tx.clone();
                    tokio::spawn(async move {
                        if start == Start::First {
                            ticks.fetch_add(1, Ordering::SeqCst);
                            panic!("failed to spawn thread: Os {{ code: 11 }}");
                        }
                        // The respawned loop ticks on.
                        loop {
                            ticks.fetch_add(1, Ordering::SeqCst);
                            let _ = respawned_tx.send(());
                            tokio::task::yield_now().await;
                        }
                    })
                }
            };
            let supervisor = tokio::spawn(supervise(
                liveness("work_finder.test_respawn"),
                spawn,
                |_| async {},
                Backoff::default(),
                || Some(198),
            ));
            for _ in 0..3 {
                respawned_rx.recv().await.unwrap();
            }
            assert!(!supervisor.is_finished(), "the supervisor keeps running");
            supervisor.abort();
        });
    });
    assert_eq!(*starts.lock().unwrap(), [Start::First, Start::Respawn]);
    assert!(ticks.load(Ordering::SeqCst) >= 4, "the respawned loop ticked again");
    let errors: Vec<&String> = logs
        .iter()
        .filter(|(level, _)| *level == log::Level::Error)
        .map(|(_, line)| line)
        .collect();
    assert_eq!(errors.len(), 1, "{logs:?}");
    let line = errors[0];
    assert!(
        line.starts_with("work_finder: loop task panicked: failed to spawn thread"),
        "{line}"
    );
    assert!(line.contains("last tick begun: 198"), "{line}");
    assert!(line.contains("respawns in 30s"), "{line}");
}

/// Every consecutive panic waits longer before the next respawn.
#[test]
fn repeated_panics_back_off_longer_each_time() {
    let delays = Arc::new(Mutex::new(Vec::new()));
    let logs = crate::test_log_capture::capture_logs(|| {
        runtime().block_on(async {
            let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel();
            let spawns = Arc::new(AtomicUsize::new(0));
            let spawn = move |_start: Start| {
                let n = spawns.fetch_add(1, Ordering::SeqCst);
                let done_tx = done_tx.clone();
                tokio::spawn(async move {
                    if n < 4 {
                        panic!("panic {n}");
                    }
                    let _ = done_tx.send(());
                    std::future::pending::<()>().await;
                })
            };
            let sleep = {
                let delays = Arc::clone(&delays);
                move |d: Duration| {
                    delays.lock().unwrap().push(d.as_secs());
                    async {}
                }
            };
            let supervisor = tokio::spawn(supervise(
                liveness("work_finder.test_backoff"),
                spawn,
                sleep,
                Backoff::default(),
                || None,
            ));
            done_rx.recv().await.unwrap();
            supervisor.abort();
        });
    });
    assert_eq!(*delays.lock().unwrap(), [30, 60, 120, 240]);
    let errors = logs
        .iter()
        .filter(|(level, _)| *level == log::Level::Error)
        .count();
    assert_eq!(errors, 4);
    assert!(logs
        .iter()
        .any(|(_, l)| l.contains("last tick begun: none")));
}

/// `task_alive` reads 0 while the loop is dead (during the back-off) and 1
/// again once it respawned.
#[test]
fn task_alive_follows_loop_death_and_recovery() {
    const TASK: &str = "work_finder.test_liveness";
    let seen = Arc::new(Mutex::new(Vec::new()));
    runtime().block_on(async {
        let (respawned_tx, mut respawned_rx) = tokio::sync::mpsc::unbounded_channel();
        let spawn = {
            let seen = Arc::clone(&seen);
            move |start: Start| {
                let seen = Arc::clone(&seen);
                let respawned_tx = respawned_tx.clone();
                tokio::spawn(async move {
                    seen.lock().unwrap().push(("running", alive(TASK)));
                    if start == Start::First {
                        panic!("boom");
                    }
                    let _ = respawned_tx.send(());
                    std::future::pending::<()>().await;
                })
            }
        };
        let sleep = {
            let seen = Arc::clone(&seen);
            move |_: Duration| {
                seen.lock().unwrap().push(("backing off", alive(TASK)));
                async {}
            }
        };
        let supervisor =
            tokio::spawn(supervise(liveness(TASK), spawn, sleep, Backoff::default(), || None));
        respawned_rx.recv().await.unwrap();
        supervisor.abort();
        let _ = supervisor.await;
    });
    assert_eq!(
        *seen.lock().unwrap(),
        [("running", true), ("backing off", false), ("running", true)]
    );
}

/// Aborting the supervisor (the handle the daemon holds) aborts the loop too.
#[test]
fn aborting_the_supervisor_aborts_the_loop() {
    runtime().block_on(async {
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        let (dropped_tx, mut dropped_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        struct Dropped(tokio::sync::mpsc::UnboundedSender<()>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }
        let spawn = move |_start: Start| {
            let started_tx = started_tx.clone();
            let dropped = Dropped(dropped_tx.clone());
            tokio::spawn(async move {
                let _dropped = dropped;
                let _ = started_tx.send(());
                std::future::pending::<()>().await;
            })
        };
        let supervisor = tokio::spawn(supervise(
            liveness("work_finder.test_abort"),
            spawn,
            |_| async {},
            Backoff::default(),
            || None,
        ));
        started_rx.recv().await.unwrap();
        supervisor.abort();
        let _ = supervisor.await;
        dropped_rx.recv().await.unwrap();
    });
}
