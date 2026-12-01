#![allow(clippy::unwrap_used)]
use super::*;
use std::path::PathBuf;

const DENIED: &str = "exec\n/bin/bash -lc 'cat SKILL.md' in /w\n exited 1 in 0ms:\n\
    BLOCKED [role-tool-policy]: role 'judge' is restricted, and loom-daemon role-tool-policy \
    check could not answer (exit 2), so this command is denied (#8256).\n";
const RAN: &str = "exec\n/bin/bash -lc 'gh pr list' in /w\n succeeded in 9ms:\n[]\n";

#[test]
fn every_call_denied_is_a_failure_naming_the_exit() {
    let detail = verdict_in(&format!("{DENIED}{DENIED}codex\nblocked.\n")).unwrap();
    assert!(detail.starts_with(REASON_PREFIX), "{detail}");
    assert!(detail.contains("(exit 2)"), "{detail}");
}

#[test]
fn one_denied_command_among_successes_does_not_count() {
    assert_eq!(verdict_in(&format!("{DENIED}{RAN}")), None);
    assert_eq!(verdict_in(&format!("{RAN}{DENIED}")), None);
}

#[test]
fn a_denial_beside_an_ordinary_failure_does_not_count() {
    let ordinary = "exec\n/bin/bash -lc 'cat nope' in /w\n exited 1 in 3ms:\ncat: nope\n";
    assert_eq!(verdict_in(&format!("{DENIED}{ordinary}")), None);
}

#[test]
fn agent_prose_never_matches() {
    let prose = "codex\nThe run is blocked; no issues or PRs were changed.\n\
                 I saw: BLOCKED [role-tool-policy] could not answer (exit 2)\n";
    assert_eq!(verdict_in(prose), None);
    assert_eq!(verdict_in(""), None);
}

#[test]
fn only_this_ticks_region_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("role-judge.log");
    let header =
        |anchor: &str| format!("\n==== loom-daemon role_runner: {anchor} role=judge ====\n");
    let (old, new) = ("2026-10-13T01:00:00.000Z", "2026-10-13T02:00:00.000Z");
    std::fs::write(&log, format!("{}{DENIED}{}{RAN}", header(old), header(new))).unwrap();
    assert_eq!(detect(&log, new), None, "an earlier tick's denial is not this tick's");
    assert_eq!(detect(&log, ""), None);
    assert_eq!(detect(&dir.path().join("missing.log"), new), None);
}

const THIS_TICK: &str = "2026-10-13T03:00:00.000Z";
const NEXT_TICK: &str = "2026-10-13T04:00:00.000Z";

/// [`DENIED`] as a later policy outage would write it: the hook could not
/// answer with a different exit.
const DENIED_EXIT_3: &str = "exec\n/bin/bash -lc 'cat SKILL.md' in /w\n exited 1 in 0ms:\n\
     BLOCKED [role-tool-policy]: role 'judge' is restricted, and loom-daemon role-tool-policy \
     check could not answer (exit 3), so this command is denied (#8256).\n";

/// Two consecutive ticks of one role log, the shape `launch.rs` writes:
/// [`THIS_TICK`]'s header and `this_body`, then [`NEXT_TICK`]'s header and
/// `next_body`. Returns the directory keeping the log alive and its path.
fn two_tick_log(this_body: &str, next_body: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("role-judge.log");
    let header =
        |anchor: &str| format!("\n==== loom-daemon role_runner: {anchor} role=judge ====\n");
    std::fs::write(
        &log,
        format!("{}{this_body}{}{next_body}", header(THIS_TICK), header(NEXT_TICK)),
    )
    .unwrap();
    (dir, log)
}

/// #16129: the read stops at the next tick's header. A tick that ran no
/// denied command is never marked by the next tick's.
#[test]
fn a_clean_tick_is_not_marked_by_the_next_ticks_denials() {
    let (_dir, log) = two_tick_log("nothing to do this tick\n", DENIED);
    assert_eq!(detect(&log, THIS_TICK), None, "the next tick's denial is not this tick's");
    // …and the next tick, anchored on its own header, is still denied, so
    // the fixture carries a real verdict.
    assert!(detect(&log, NEXT_TICK).is_some());
}

/// #16129: a denied tick counts only its own calls beside a denied next
/// tick, and keeps its own exit — the two are not merged into "2 of 2".
#[test]
fn a_denied_tick_counts_only_its_own_calls_beside_a_denied_next_tick() {
    let (_dir, log) = two_tick_log(DENIED, DENIED_EXIT_3);
    let detail = detect(&log, THIS_TICK).unwrap();
    assert!(detail.contains("1 of 1 tool calls"), "{detail}");
    assert!(detail.contains("(exit 2)"), "{detail}");
}
