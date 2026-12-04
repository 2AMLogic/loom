//! The self-heal of a checkout that only Loom's own stale install blocks
//! (#11425). Real git in temp dirs, as in the parent module.
//!
//! The clock is injected: a stale operation or lock is one a pass run at
//! `late()` finds, a recent one is found by a pass run at `Utc::now()`.

use std::process::Stdio;

use super::*;

const META: &str =
    r#"{"installed_files": [".loom/scripts/spawn.sh", ".claude/commands/loom/a.md", "CLAUDE.md"]}"#;

fn late() -> DateTime<Utc> {
    Utc::now() + chrono::Duration::hours(2)
}

/// A fixture whose origin and host both have install metadata naming three
/// Loom-managed files, and a non-Loom `README.md`.
fn loom_fixture() -> Fixture {
    let fx = Fixture::new();
    fx.push(".claude/commands/loom/a.md", "a\n");
    fx.push("CLAUDE.md", "claude\n");
    fx.push(".loom/install-metadata.json", META);
    git(&fx.host, &["pull", "--quiet", "--ff-only", "origin", "main"]);
    fx
}

fn pass_at(fx: &Fixture, knobs: &Knobs, memory: &mut Memory, now: DateTime<Utc>) -> CheckoutPass {
    let clock = move || now;
    let env = Env {
        write: knobs.write,
        held: &|| knobs.held,
        gate_in_flight: &*knobs.gate,
        hold: &|_| (!knobs.updating).then(MoveHold::free),
        network: knobs.network,
        backing_off: &|root| knobs.backing_off.iter().any(|r| r == root),
        confirmed: &|_, _| None,
        breaker_open: &|| false,
        budget: knobs.budget,
        elapsed: &*knobs.elapsed,
        clock: &clock,
        pr_head: &|_, _| knobs.pr_head,
        expected_origin: &|_| knobs.expected_origin.clone(),
    };
    run(&env, std::slice::from_ref(&fx.host), memory)
}

fn heal(fx: &Fixture, now: DateTime<Utc>) -> CheckoutPass {
    pass_at(fx, &Knobs::default(), &mut Memory::default(), now)
}

fn rescue_refs(fx: &Fixture) -> Vec<String> {
    let out = git(
        &fx.host,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/loom/rescue/",
        ],
    );
    out.lines().map(str::to_string).collect()
}

fn stashes(fx: &Fixture) -> String {
    git(&fx.host, &["stash", "list"])
}

fn kinds(pass: &CheckoutPass) -> Vec<&'static str> {
    pass.transitions.iter().map(|t| t.kind).collect()
}

fn healed(state: CheckoutState) -> bool {
    matches!(state, CheckoutState::FastForwarded | CheckoutState::Current)
}

/// Everything "not touched" means: files, index, HEAD, refs, stashes, and the
/// operation and lock markers.
fn fingerprint(fx: &Fixture) -> (Snapshot, String, String, Vec<bool>) {
    let gd = fx.host.join(".git");
    let markers = [
        "rebase-merge",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "index.lock",
    ]
    .iter()
    .map(|m| gd.join(m).exists())
    .collect();
    (snapshot(&fx.host), git(&fx.host, &["for-each-ref"]), stashes(fx), markers)
}

/// Run a pass at `now` and require that it changed nothing and ended in a
/// state other than a repaired one. Returns the state.
fn assert_untouched(fx: &Fixture, now: DateTime<Utc>) -> CheckoutState {
    assert_untouched_with(fx, &Knobs::default(), now)
}

fn assert_untouched_with(fx: &Fixture, knobs: &Knobs, now: DateTime<Utc>) -> CheckoutState {
    let before = fingerprint(fx);
    let found = pass_at(fx, knobs, &mut Memory::default(), now);
    // A fetch moves origin/main in the clone and nothing else, so compare
    // with the remote-tracking refs left out.
    let after = fingerprint(fx);
    assert_eq!(before.0, after.0, "files, index and HEAD are unchanged");
    assert_eq!((before.2, before.3), (after.2, after.3), "stashes and markers are unchanged");
    assert!(rescue_refs(fx).is_empty(), "no rescue ref was made");
    assert!(
        found
            .transitions
            .iter()
            .all(|t| !["repaired", "rescue-ref", "lock-removed", "rescued"].contains(&t.kind)),
        "{:?}",
        kinds(&found)
    );
    only(&found).state
}

// ----------------------------------------------------------------------------
// Repaired
// ----------------------------------------------------------------------------

#[test]
fn a_stale_resync_commit_diverged_from_a_resynced_origin_is_repaired() {
    let fx = loom_fixture();
    let stranded = {
        fx.commit_locally(".loom/scripts/spawn.sh");
        fx.head()
    };
    let tip = fx.push(".loom/scripts/spawn.sh", "resynced\n");

    let found = heal(&fx, Utc::now());

    assert!(healed(only(&found).state), "{found:?}");
    assert_eq!(fx.head(), tip);
    let refs = rescue_refs(&fx);
    assert_eq!(refs.len(), 1, "{refs:?}");
    assert!(refs[0].ends_with(&stranded), "the rescue ref is at the old HEAD: {refs:?}");
    let k = kinds(&found);
    assert!(k.contains(&"rescue-ref") && k.contains(&"repaired"), "{k:?}");
    let line = found
        .transitions
        .iter()
        .find(|t| t.kind == "repaired")
        .unwrap();
    assert!(line.line.contains(fx.host.to_str().unwrap()), "{}", line.line);
}

#[test]
fn unpushed_loom_only_commits_are_repaired() {
    let fx = loom_fixture();
    fx.commit_locally("CLAUDE.md");
    let stranded = fx.head();

    let found = heal(&fx, Utc::now());

    assert_eq!(only(&found).state, CheckoutState::Current);
    assert_eq!(fx.head(), fx.origin_tip());
    assert!(rescue_refs(&fx)[0].ends_with(&stranded));
}

#[test]
fn dirty_loom_paths_are_stashed_and_repaired_and_untracked_files_survive() {
    let fx = loom_fixture();
    write(&fx.host.join(".loom/scripts/spawn.sh"), "edited\n");
    write(&fx.host.join(".claude/commands/loom/a.md"), "staged\n");
    git(&fx.host, &["add", ".claude/commands/loom/a.md"]);
    fs::remove_file(fx.host.join("CLAUDE.md")).unwrap();
    write(&fx.host.join("notes.txt"), "mine\n");
    write(&fx.host.join("deep/dir/scratch.bin"), "bytes\n");
    let tip = fx.push("README.md", "two\n");
    // The clone already holds the remote's head: the step saw it on an earlier
    // pass, which is how dirt becomes a blocker.
    git(&fx.host, &["fetch", "--quiet", "origin"]);

    let found = heal(&fx, Utc::now());

    assert!(healed(only(&found).state), "{found:?}");
    assert_eq!(fx.head(), tip);
    assert_eq!(git(&fx.host, &["status", "--porcelain"]), "?? deep/\n?? notes.txt");
    let list = stashes(&fx);
    assert!(list.contains("loom-rescue-"), "{list}");
    let saved = git(&fx.host, &["stash", "show", "--name-only", "stash@{0}"]);
    for path in [
        ".loom/scripts/spawn.sh",
        ".claude/commands/loom/a.md",
        "CLAUDE.md",
    ] {
        assert!(saved.contains(path), "{saved}");
    }
    assert_eq!(rescue_refs(&fx).len(), 1);
    assert_eq!(fs::read_to_string(fx.host.join("notes.txt")).unwrap(), "mine\n");
    assert_eq!(fs::read_to_string(fx.host.join("deep/dir/scratch.bin")).unwrap(), "bytes\n");
}

/// A host with a Loom-only merge left in progress (HEAD on the branch).
fn merge_in_progress(fx: &Fixture) {
    fx.commit_locally(".loom/scripts/spawn.sh");
    fx.push(".loom/scripts/spawn.sh", "resynced\n");
    git(&fx.host, &["fetch", "--quiet", "origin"]);
    let merged = git_in(&fx.host, &["merge", "--no-edit", "origin/main"]);
    assert!(!merged.status.success(), "the merge must conflict");
    assert!(fx.host.join(".git/MERGE_HEAD").exists());
}

#[test]
fn a_stale_loom_only_merge_is_aborted_and_repaired() {
    let fx = loom_fixture();
    merge_in_progress(&fx);

    let found = heal(&fx, late());

    assert!(healed(only(&found).state), "{found:?}");
    assert_eq!(fx.head(), fx.origin_tip());
    assert!(!fx.host.join(".git/MERGE_HEAD").exists());
    assert_eq!(rescue_refs(&fx).len(), 1);
    assert!(kinds(&found).contains(&"abort"));
}

/// A neighbour runner's `git` that has exited but not been reaped is a
/// zombie: it runs nothing and holds no working directory, but
/// `kill(pid, 0)` still finds it, so `live_git`'s fail-closed rule counted
/// it as working in the fixture and the repair was declined. That was the
/// loaded-runner flake in this module (#14059, #14052).
#[cfg(target_os = "linux")]
#[test]
fn an_unreaped_git_elsewhere_does_not_hold_the_repair() {
    fn zombie(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .map(|s| {
                s.rsplit(')')
                    .next()
                    .is_some_and(|rest| rest.trim_start().starts_with('Z'))
            })
            .unwrap_or(false)
    }
    let fx = loom_fixture();
    merge_in_progress(&fx);
    let mut ghost = Command::new("git")
        .arg("--version")
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("a foreign git that exits at once");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !zombie(ghost.id()) {
        assert!(std::time::Instant::now() < deadline, "the foreign git never exited");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    let found = heal(&fx, late());

    let _ = ghost.wait();
    assert!(healed(only(&found).state), "{found:?}");
    assert!(!fx.host.join(".git/MERGE_HEAD").exists());
}

#[test]
fn a_stale_loom_only_rebase_is_aborted_and_repaired() {
    let fx = loom_fixture();
    fx.commit_locally(".loom/scripts/spawn.sh");
    let original = fx.head();
    let tip = fx.push(".loom/scripts/spawn.sh", "resynced\n");
    git(&fx.host, &["fetch", "--quiet", "origin"]);
    let rebased = git_in(&fx.host, &["rebase", "origin/main"]);
    assert!(!rebased.status.success(), "the rebase must conflict");
    assert!(fx.host.join(".git/rebase-merge").exists());

    let found = heal(&fx, late());

    assert!(healed(only(&found).state), "{found:?}");
    assert_eq!(fx.head(), tip);
    assert!(!fx.host.join(".git/rebase-merge").exists());
    let refs = rescue_refs(&fx).join("\n");
    assert!(refs.contains(&original), "the branch tip is kept: {refs}");
}

#[test]
fn a_stale_empty_index_lock_is_removed() {
    let fx = loom_fixture();
    fx.push("README.md", "two\n");
    write(&fx.host.join(".git/index.lock"), "");

    let found = heal(&fx, late());

    assert_eq!(only(&found).state, CheckoutState::FastForwarded, "{found:?}");
    assert!(!fx.host.join(".git/index.lock").exists());
    let t = found
        .transitions
        .iter()
        .find(|t| t.kind == "lock-removed")
        .expect("emitted");
    assert!(
        t.line.contains("index.lock") && t.line.contains(fx.host.to_str().unwrap()),
        "{}",
        t.line
    );
    assert!(rescue_refs(&fx).is_empty(), "a lock alone needs no reset");
}

// ----------------------------------------------------------------------------
// Not touched
// ----------------------------------------------------------------------------

#[test]
fn a_commit_touching_a_non_loom_path_is_not_touched() {
    let fx = loom_fixture();
    fx.commit_locally("src/feature.rs");
    fx.push("README.md", "two\n");
    assert_eq!(assert_untouched(&fx, late()), CheckoutState::Diverged);
}

#[test]
fn a_mixed_commit_is_not_touched() {
    let fx = loom_fixture();
    write(&fx.host.join("CLAUDE.md"), "x\n");
    write(&fx.host.join("src/feature.rs"), "fn f() {}\n");
    git(&fx.host, &["add", "-A"]);
    git(&fx.host, &["commit", "--quiet", "-m", "mixed"]);
    fx.push("README.md", "two\n");
    assert_eq!(assert_untouched(&fx, late()), CheckoutState::Diverged);
}

#[test]
fn a_non_loom_dirty_file_is_not_touched_even_beside_loom_ones() {
    let fx = loom_fixture();
    write(&fx.host.join("CLAUDE.md"), "edited\n");
    write(&fx.host.join("README.md"), "mine\n");
    fx.push("src/a.rs", "fn a() {}\n");
    git(&fx.host, &["fetch", "--quiet", "origin"]);
    assert_eq!(assert_untouched(&fx, late()), CheckoutState::Dirty);
}

/// The committed `opencode.json` (#13970), as the squad installer leaves it.
const OPENCODE_COMMITTED: &str = "{\n  \"mcp\": {\n    \"squad\": {}\n  }\n}\n";

#[test]
fn an_opencode_schema_only_dirty_config_is_repaired() {
    let fx = loom_fixture();
    fx.push("opencode.json", OPENCODE_COMMITTED);
    git(&fx.host, &["pull", "--quiet", "--ff-only", "origin", "main"]);
    // What OpenCode adds: exactly one `$schema` entry, nothing else.
    write(
        &fx.host.join("opencode.json"),
        "{\n  \"$schema\": \"https://opencode.ai/config.json\",\n  \"mcp\": \
         {\n    \"squad\": {}\n  }\n}\n",
    );
    let tip = fx.push("README.md", "two\n");
    git(&fx.host, &["fetch", "--quiet", "origin"]);

    let found = heal(&fx, Utc::now());

    assert!(healed(only(&found).state), "{found:?}");
    assert_eq!(fx.head(), tip);
    let status = git(&fx.host, &["status", "--porcelain"]);
    assert!(!status.contains("opencode.json"), "{status}");
}

#[test]
fn an_opencode_config_with_any_other_change_is_not_touched() {
    let fx = loom_fixture();
    fx.push("opencode.json", OPENCODE_COMMITTED);
    git(&fx.host, &["pull", "--quiet", "--ff-only", "origin", "main"]);
    // The schema entry plus one edited value: not the tool's one-liner.
    write(
        &fx.host.join("opencode.json"),
        "{\n  \"$schema\": \"https://opencode.ai/config.json\",\n  \"mcp\": \
         {\n    \"squad\": {\"other\": true}\n  }\n}\n",
    );
    fx.push("README.md", "two\n");
    git(&fx.host, &["fetch", "--quiet", "origin"]);
    assert_eq!(assert_untouched(&fx, late()), CheckoutState::Dirty);
}

#[test]
fn an_opencode_json_absent_from_head_is_not_touched() {
    let fx = loom_fixture();
    // Staged, so it is dirty, but `HEAD` has no `opencode.json` to compare
    // against: fail closed to the operator.
    write(
        &fx.host.join("opencode.json"),
        "{\n  \"$schema\": \"https://opencode.ai/config.json\",\n  \"mcp\": \
         {\n    \"squad\": {}\n  }\n}\n",
    );
    git(&fx.host, &["add", "opencode.json"]);
    fx.push("README.md", "two\n");
    git(&fx.host, &["fetch", "--quiet", "origin"]);
    assert_eq!(assert_untouched(&fx, late()), CheckoutState::Dirty);
}

#[test]
fn dirt_on_a_checkout_that_is_not_behind_is_left_to_the_operator() {
    let fx = loom_fixture();
    write(&fx.host.join("CLAUDE.md"), "my local edit\n");
    assert_eq!(assert_untouched(&fx, late()), CheckoutState::Current);
}

#[test]
fn missing_or_unparseable_install_metadata_repairs_nothing() {
    let plain = Fixture::new();
    plain.commit_locally(".loom/scripts/spawn.sh");
    plain.push("README.md", "two\n");
    assert_eq!(assert_untouched(&plain, late()), CheckoutState::Diverged);

    let broken = Fixture::new();
    broken.push(".loom/install-metadata.json", "{ not json");
    git(&broken.host, &["pull", "--quiet", "--ff-only", "origin", "main"]);
    broken.commit_locally(".loom/scripts/spawn.sh");
    broken.push("README.md", "two\n");
    assert_eq!(assert_untouched(&broken, late()), CheckoutState::Diverged);
}

#[test]
fn a_recent_operation_is_not_touched() {
    let fx = loom_fixture();
    merge_in_progress(&fx);
    assert_eq!(assert_untouched(&fx, Utc::now()), CheckoutState::MidOperation);
}

/// A pass that declines a repair says why in its result (#14059): the
/// self-heal tests print the pass, so a repeat flake names the cause of the
/// skip and not only the state the checkout was left in.
#[test]
fn a_declined_repair_says_why_in_the_pass_result() {
    let fx = loom_fixture();
    merge_in_progress(&fx);

    let found = pass_at(&fx, &Knobs::default(), &mut Memory::default(), Utc::now());

    assert_eq!(only(&found).state, CheckoutState::MidOperation);
    let why = found.self_heal_left.join("; ");
    assert!(why.contains("the operation in progress is recent"), "{why}");
}

#[test]
fn an_operation_with_a_non_loom_commit_is_not_touched() {
    let fx = loom_fixture();
    fx.commit_locally("src/feature.rs");
    fx.commit_locally(".loom/scripts/spawn.sh");
    fx.push(".loom/scripts/spawn.sh", "resynced\n");
    git(&fx.host, &["fetch", "--quiet", "origin"]);
    let rebased = git_in(&fx.host, &["rebase", "origin/main"]);
    assert!(!rebased.status.success());
    assert!(assert_untouched(&fx, late()) != CheckoutState::FastForwarded);
    assert!(fx.host.join(".git/rebase-merge").exists());
}

#[test]
fn a_live_git_process_in_the_repo_blocks_the_repair() {
    let fx = loom_fixture();
    merge_in_progress(&fx);
    write(&fx.host.join(".git/index.lock"), "");
    let mut child = Command::new("git")
        .args(["hash-object", "--stdin"])
        .current_dir(&fx.host)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();

    let state = assert_untouched(&fx, late());

    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(state, CheckoutState::MidOperation);
}

#[test]
fn a_young_or_non_empty_index_lock_is_not_touched() {
    let fx = loom_fixture();
    fx.push("README.md", "two\n");
    write(&fx.host.join(".git/index.lock"), "");
    assert_untouched(&fx, Utc::now());
    write(&fx.host.join(".git/index.lock"), "held\n");
    assert_untouched(&fx, late());
    assert_eq!(fs::read_to_string(fx.host.join(".git/index.lock")).unwrap(), "held\n");
}

#[test]
fn an_untracked_file_where_origin_writes_one_is_not_touched() {
    let fx = loom_fixture();
    fx.commit_locally("CLAUDE.md");
    fx.push("notes.txt", "from origin\n");
    git(&fx.host, &["fetch", "--quiet", "origin"]);
    write(&fx.host.join("notes.txt"), "mine\n");
    assert_untouched(&fx, late());
    assert_eq!(fs::read_to_string(fx.host.join("notes.txt")).unwrap(), "mine\n");
}

#[test]
fn a_rescue_ref_that_cannot_be_made_leaves_the_checkout_unmodified() {
    let fx = loom_fixture();
    fx.commit_locally("CLAUDE.md");
    fx.push("README.md", "two\n");
    // A file where the ref's directory would be: `update-ref` cannot create it.
    write(&fx.host.join(".git/refs/loom"), "in the way\n");
    let before = fingerprint(&fx);

    let found = heal(&fx, Utc::now());

    assert!(kinds(&found).contains(&"repair-failed"), "{:?}", kinds(&found));
    assert_eq!(fingerprint(&fx).0.files, before.0.files);
    assert_ne!(fx.head(), fx.origin_tip(), "nothing was reset");
    // The planted file also breaks the pass's own fetch; either way it ends there.
    assert!(matches!(
        only(&found).state,
        CheckoutState::Diverged | CheckoutState::FetchFailed
    ));
}

#[test]
fn no_write_gate_lets_a_repair_write_anything() {
    let gates: Vec<(&str, Knobs)> = vec![
        (
            "autoApply off",
            Knobs {
                write: false,
                ..Knobs::default()
            },
        ),
        (
            "host held",
            Knobs {
                held: Some("draining"),
                ..Knobs::default()
            },
        ),
        (
            "gate in flight",
            Knobs {
                gate: Box::new(|_| true),
                ..Knobs::default()
            },
        ),
        (
            "self-update",
            Knobs {
                updating: true,
                ..Knobs::default()
            },
        ),
    ];
    for (name, knobs) in gates {
        let fx = loom_fixture();
        fx.commit_locally("CLAUDE.md");
        fx.push("README.md", "two\n");
        write(&fx.host.join(".git/index.lock"), "");
        let state = assert_untouched_with(&fx, &knobs, late());
        assert_ne!(state, CheckoutState::FastForwarded, "{name}");
    }
}

// ----------------------------------------------------------------------------
// Rescue refs and escalation
// ----------------------------------------------------------------------------

#[test]
fn old_rescue_refs_are_pruned_and_everything_else_is_kept() {
    let fx = loom_fixture();
    let head = fx.head();
    let recent = (Utc::now() - chrono::Duration::days(1))
        .format("%Y%m%dT%H%M%SZ")
        .to_string();
    for name in [
        "refs/loom/rescue/20200101T000000Z".to_string(),
        "refs/loom/rescue/20200101T000000Z-branch".to_string(),
        format!("refs/loom/rescue/{recent}"),
        "refs/loom/rescue/not-a-time".to_string(),
        "refs/loom/other/20200101T000000Z".to_string(),
        "refs/heads/20200101T000000Z".to_string(),
    ] {
        git(&fx.host, &["update-ref", &name, &head]);
    }

    let found = heal(&fx, Utc::now());

    assert_eq!(
        kinds(&found)
            .iter()
            .filter(|k| **k == "rescue-pruned")
            .count(),
        2
    );
    let left = git(
        &fx.host,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/loom/",
            "refs/heads/",
        ],
    );
    assert!(!left.contains("rescue/20200101T000000Z"), "{left}");
    for kept in [
        recent.as_str(),
        "not-a-time",
        "refs/loom/other/",
        "refs/heads/2020",
    ] {
        assert!(left.contains(kept), "{kept} in {left}");
    }
}

#[test]
fn a_hold_that_cannot_be_repaired_is_escalated_once() {
    // A commit of the repo's own is never the self-heal's to move. (A tracked
    // change alone is, once held: #16000 moved that case into the rescue, so
    // it is no longer an unrepairable hold.)
    let fx = loom_fixture();
    fx.commit_locally("src/feature.rs");
    fx.push("README.md", "two\n");
    git(&fx.host, &["fetch", "--quiet", "origin"]);
    let t = Utc::now();
    let mut memory = Memory::default();
    let knobs = Knobs::default();
    let asks = |pass: &CheckoutPass| {
        pass.transitions
            .iter()
            .filter(|t| t.kind == "escalated")
            .count()
    };

    let first = pass_at(&fx, &knobs, &mut memory, t);
    let soon = pass_at(&fx, &knobs, &mut memory, t + chrono::Duration::minutes(30));
    let due = pass_at(&fx, &knobs, &mut memory, t + chrono::Duration::minutes(150));
    let again = pass_at(&fx, &knobs, &mut memory, t + chrono::Duration::minutes(180));

    assert_eq!((asks(&first), asks(&soon), asks(&due), asks(&again)), (0, 0, 1, 0));
    let ask = due
        .transitions
        .iter()
        .find(|t| t.kind == "escalated")
        .unwrap();
    assert_eq!(ask.level, Level::Error);
    for needle in [
        fx.host.to_str().unwrap(),
        "diverged",
        "git -C",
        "reset --hard origin/main",
    ] {
        assert!(ask.line.contains(needle), "{needle} in {}", ask.line);
    }
}

// ----------------------------------------------------------------------------
// #11989: surfaces `installed_files` does not list, and a detached HEAD
// ----------------------------------------------------------------------------

/// Far enough ahead that a detached HEAD has sat past
/// `managed::detached_after()`'s six-hour default.
fn much_later() -> DateTime<Utc> {
    Utc::now() + chrono::Duration::hours(7)
}

/// A local resync-shaped commit writing surfaces a release added after the
/// last full install: none of them is in `installed_files`.
fn commit_unlisted_surfaces(fx: &Fixture) {
    for path in [
        ".agents/skills/loom-builder/SKILL.md",
        ".loom/scripts/tests/check-ci-suite-manifest.sh",
        ".loom/docs/blame-issue.md",
    ] {
        write(
            &fx.host.join(path),
            &format!("{}\nresynced locally\n", crate::agent_skills::MARKER),
        );
    }
    git(&fx.host, &["add", "-A"]);
    git(
        &fx.host,
        &[
            "commit",
            "--quiet",
            "-m",
            "chore: resync installed Loom surfaces",
        ],
    );
}

#[test]
fn a_stranded_resync_commit_on_surfaces_installed_files_misses_is_repaired() {
    let fx = loom_fixture();
    commit_unlisted_surfaces(&fx);
    let stranded = fx.head();
    let tip = fx.push(".loom/scripts/spawn.sh", "resynced\n");

    let found = heal(&fx, Utc::now());

    assert!(healed(only(&found).state), "{found:?}");
    assert_eq!(fx.head(), tip);
    assert!(rescue_refs(&fx)[0].ends_with(&stranded));
}

#[test]
fn a_surface_path_pinned_in_resync_ignore_is_not_touched() {
    let fx = loom_fixture();
    fx.push(
        ".loom/resync-ignore",
        "# deliberate\nscripts/tests/check-ci-suite-manifest.sh\n",
    );
    git(&fx.host, &["pull", "--quiet", "--ff-only", "origin", "main"]);
    commit_unlisted_surfaces(&fx);
    fx.push("README.md", "two\n");
    assert_eq!(assert_untouched(&fx, late()), CheckoutState::Diverged);
}

#[test]
fn a_non_loom_skill_or_command_is_not_counted_as_a_surface() {
    let fx = loom_fixture();
    write(&fx.host.join(".agents/skills/custom/SKILL.md"), "mine\n");
    write(&fx.host.join(".claude/commands/repo/x.md"), "mine\n");
    git(&fx.host, &["add", "-A"]);
    git(
        &fx.host,
        &[
            "commit",
            "--quiet",
            "-m",
            "chore: resync installed Loom surfaces",
        ],
    );
    fx.push("README.md", "two\n");
    assert_eq!(assert_untouched(&fx, late()), CheckoutState::Diverged);
}

/// The host's checkout detached at its current HEAD, with origin one commit
/// ahead and the clone already holding it.
fn detached_behind(fx: &Fixture) -> String {
    git(&fx.host, &["checkout", "--quiet", "--detach", "HEAD"]);
    let tip = fx.push("README.md", "two\n");
    git(&fx.host, &["fetch", "--quiet", "origin"]);
    tip
}

#[test]
fn a_detached_head_left_behind_for_hours_is_put_back_on_the_branch() {
    let fx = loom_fixture();
    let tip = detached_behind(&fx);

    let found = heal(&fx, much_later());

    assert!(healed(only(&found).state), "{found:?}");
    assert_eq!(fx.head(), tip);
    assert_eq!(git(&fx.host, &["symbolic-ref", "--short", "HEAD"]), "main");
    assert_eq!(
        git(&fx.host, &["rev-parse", "--abbrev-ref", "main@{upstream}"]),
        "origin/main",
        "the branch tracks origin again"
    );
    // Everything on that HEAD is on origin, so #13588's rule puts it back
    // before the Loom-owned repair is asked.
    assert!(kinds(&found).contains(&"rehomed"), "{:?}", kinds(&found));
}

#[test]
fn a_detached_head_with_loom_only_commits_is_put_back_and_rescued() {
    let fx = loom_fixture();
    git(&fx.host, &["checkout", "--quiet", "--detach", "HEAD"]);
    commit_unlisted_surfaces(&fx);
    let stranded = fx.head();
    let tip = fx.push("README.md", "two\n");
    git(&fx.host, &["fetch", "--quiet", "origin"]);

    let found = heal(&fx, much_later());

    assert!(healed(only(&found).state), "{found:?}");
    assert_eq!(fx.head(), tip);
    assert_eq!(git(&fx.host, &["symbolic-ref", "--short", "HEAD"]), "main");
    let refs = rescue_refs(&fx);
    assert!(refs.iter().any(|r| r.ends_with(&stranded)), "{refs:?}");
}

#[test]
fn a_recently_detached_head_is_not_touched() {
    let fx = loom_fixture();
    detached_behind(&fx);
    assert_eq!(assert_untouched(&fx, late()), CheckoutState::WrongBranch);
}

#[test]
fn a_detached_head_with_a_non_loom_commit_is_not_touched() {
    let fx = loom_fixture();
    git(&fx.host, &["checkout", "--quiet", "--detach", "HEAD"]);
    fx.commit_locally("src/feature.rs");
    fx.push("README.md", "two\n");
    git(&fx.host, &["fetch", "--quiet", "origin"]);
    assert_eq!(assert_untouched(&fx, much_later()), CheckoutState::WrongBranch);
}

#[test]
fn a_checkout_on_another_branch_with_its_own_commit_is_not_this_repair() {
    // While recent (`late()`), neither repair nor rehome touches it. Once old
    // enough (`much_later()`), the 2026-12-02 operator ruling on #16000 parks
    // the clean branch (keeping `refs/heads/pr6597` intact, never resetting it)
    // and returns the checkout to `main`.
    let fx = loom_fixture();
    git(&fx.host, &["checkout", "--quiet", "-b", "pr6597"]);
    fx.commit_locally("src/feature.rs");
    let branch_tip = fx.head();
    fx.push("README.md", "two\n");
    git(&fx.host, &["fetch", "--quiet", "origin"]);
    assert_eq!(assert_untouched(&fx, late()), CheckoutState::WrongBranch);

    let parked = heal(&fx, much_later());
    assert!(healed(only(&parked).state), "{parked:?}");
    assert_eq!(git(&fx.host, &["symbolic-ref", "--short", "HEAD"]), "main");
    assert_eq!(git(&fx.host, &["rev-parse", "refs/heads/pr6597"]), branch_tip);
    assert!(!kinds(&parked).contains(&"repaired"), "not reset: {:?}", kinds(&parked));
}

/// Commit `files` on the host's branch, ahead of an origin that has moved on.
fn commit_files_behind_origin(fx: &Fixture, files: &[(&str, &str)]) -> String {
    for (path, body) in files {
        write(&fx.host.join(path), body);
    }
    git(&fx.host, &["add", "-A"]);
    git(&fx.host, &["commit", "--quiet", "-m", "local"]);
    let local = fx.head();
    fx.push("README.md", "two\n");
    local
}

#[test]
fn a_repo_local_file_in_a_managed_directory_is_not_loom_owned() {
    for path in [
        ".loom/roles/custom-role.md",
        ".loom/scripts/my-local-helper.sh",
        ".claude/commands/loom/mine.md",
    ] {
        let fx = loom_fixture();
        commit_files_behind_origin(&fx, &[(path, "mine\n")]);
        assert_eq!(assert_untouched(&fx, late()), CheckoutState::Diverged, "{path}");
    }
}

#[test]
fn a_skill_without_the_generation_marker_is_not_loom_owned() {
    let fx = loom_fixture();
    // A shipped name, but detached from generation: the resync skips it.
    commit_files_behind_origin(
        &fx,
        &[(".agents/skills/loom-builder/SKILL.md", "consumer's own\n")],
    );
    assert_eq!(assert_untouched(&fx, late()), CheckoutState::Diverged);
}

#[test]
fn a_skill_pinned_in_the_agents_skills_form_is_not_touched() {
    let fx = loom_fixture();
    fx.push(".loom/resync-ignore", "agents-skills/loom-builder/SKILL.md\n");
    git(&fx.host, &["pull", "--quiet", "--ff-only", "origin", "main"]);
    let marked = format!("{}\nlocal\n", crate::agent_skills::MARKER);
    commit_files_behind_origin(&fx, &[(".agents/skills/loom-builder/SKILL.md", &marked)]);
    assert_eq!(assert_untouched(&fx, late()), CheckoutState::Diverged);
}

#[test]
fn another_named_branch_with_loom_only_commits_is_not_reset() {
    let fx = loom_fixture();
    git(&fx.host, &["checkout", "--quiet", "-b", "loom/my-work"]);
    let local = commit_files_behind_origin(
        &fx,
        &[(".loom/scripts/tests/check-ci-suite-manifest.sh", "x\n")],
    );
    git(&fx.host, &["fetch", "--quiet", "origin"]);
    // Inside the detached wait, completely untouched.
    assert_eq!(assert_untouched(&fx, late()), CheckoutState::WrongBranch);
    // Past the wait, rehome parks the clean branch (#16000 ruling) WITHOUT
    // resetting `loom/my-work`: its ref stays at `local`.
    let found = heal(&fx, much_later());
    assert!(healed(only(&found).state), "{found:?}");
    assert_eq!(git(&fx.host, &["rev-parse", "refs/heads/loom/my-work"]), local);
    assert!(
        !kinds(&found).contains(&"repaired"),
        "branch was not reset: {:?}",
        kinds(&found)
    );
}

#[test]
fn a_detached_head_pinned_to_keep_is_not_put_back() {
    let fx = loom_fixture();
    detached_behind(&fx);
    git(&fx.host, &["config", "--local", "loom.checkoutFf.detached", "keep"]);
    assert_eq!(assert_untouched(&fx, much_later()), CheckoutState::WrongBranch);
}

// ----------------------------------------------------------------------------
// A checkout stranded off the default branch (#13588)
// ----------------------------------------------------------------------------

fn knobs_pr_head(pr_head: Option<bool>) -> Knobs {
    Knobs {
        pr_head,
        ..Knobs::default()
    }
}

#[test]
fn a_branch_whose_commits_are_all_on_origin_is_put_back_and_fast_forwarded() {
    let fx = loom_fixture();
    let old = fx.head();
    git(&fx.host, &["checkout", "--quiet", "-b", "feature/issue-756"]);
    let tip = fx.push("README.md", "two\n");
    git(&fx.host, &["fetch", "--quiet", "origin"]);

    let found = heal(&fx, much_later());

    assert!(healed(only(&found).state), "{found:?}");
    assert_eq!(fx.head(), tip);
    assert_eq!(git(&fx.host, &["symbolic-ref", "--short", "HEAD"]), "main");
    let refs = rescue_refs(&fx);
    assert_eq!(refs.len(), 1, "{refs:?}");
    assert!(refs[0].ends_with(&old), "the rescue ref is at the old HEAD: {refs:?}");
    assert!(kinds(&found).contains(&"rehomed"), "{:?}", kinds(&found));
}

#[test]
fn a_branch_whose_commits_are_a_merged_prs_is_put_back() {
    let fx = loom_fixture();
    git(&fx.host, &["checkout", "--quiet", "-b", "feature/issue-756"]);
    fx.commit_locally("src/feature.rs");
    let tip = fx.push("README.md", "two\n");
    git(&fx.host, &["fetch", "--quiet", "origin"]);

    let found = pass_at(&fx, &knobs_pr_head(Some(true)), &mut Memory::default(), much_later());

    assert!(healed(only(&found).state), "{found:?}");
    assert_eq!(fx.head(), tip);
    assert_eq!(rescue_refs(&fx).len(), 1);
    // The branch and its commit are still there.
    assert!(git(&fx.host, &["branch", "--list", "feature/issue-756"]).contains("feature"));
}

#[test]
fn a_failed_or_negative_pr_lookup_keeps_the_hold() {
    // Detached HEAD has no local branch ref to keep, so a failed or negative
    // PR lookup still holds it (#16000 ruling parks named branches only).
    for answer in [None, Some(false)] {
        let fx = loom_fixture();
        git(&fx.host, &["checkout", "--quiet", "--detach", "HEAD"]);
        fx.commit_locally("src/feature.rs");
        fx.push("README.md", "two\n");
        git(&fx.host, &["fetch", "--quiet", "origin"]);
        let knobs = knobs_pr_head(answer);
        assert_eq!(
            assert_untouched_with(&fx, &knobs, much_later()),
            CheckoutState::WrongBranch,
            "lookup answer {answer:?}"
        );
    }
}

#[test]
fn a_head_detached_at_a_commit_on_origin_is_put_back() {
    let fx = loom_fixture();
    git(&fx.host, &["checkout", "--quiet", "--detach", "origin/main"]);

    let found = heal(&fx, much_later());

    assert!(healed(only(&found).state), "{found:?}");
    assert_eq!(git(&fx.host, &["symbolic-ref", "--short", "HEAD"]), "main");
}

#[test]
fn a_stranded_checkout_with_a_tracked_change_stays_held() {
    let fx = loom_fixture();
    git(&fx.host, &["checkout", "--quiet", "-b", "feature/issue-756"]);
    write(&fx.host.join("README.md"), "edited\n");
    assert_eq!(assert_untouched(&fx, much_later()), CheckoutState::WrongBranch);
}

#[test]
fn a_stranded_checkout_is_not_moved_when_nothing_may_be_written() {
    let fx = loom_fixture();
    git(&fx.host, &["checkout", "--quiet", "-b", "feature/issue-756"]);
    let knobs = Knobs {
        write: false,
        ..Knobs::default()
    };
    assert_eq!(assert_untouched_with(&fx, &knobs, much_later()), CheckoutState::WrongBranch);
    let held = Knobs {
        held: Some("paused"),
        ..Knobs::default()
    };
    assert_eq!(assert_untouched_with(&fx, &held, much_later()), CheckoutState::WrongBranch);
}

#[test]
fn a_standing_wrong_branch_hold_is_said_again_each_interval() {
    let fx = loom_fixture();
    git(&fx.host, &["checkout", "--quiet", "-b", "feature/issue-756"]);
    fx.commit_locally("src/feature.rs");
    let mut memory = Memory::default();
    let knobs = Knobs::default();
    let t0 = Utc::now();
    let at = |mins: i64| t0 + chrono::Duration::minutes(mins);
    let still = |pass: &CheckoutPass| kinds(pass).iter().filter(|k| **k == "still-held").count();

    assert_eq!(
        still(&pass_at(&fx, &knobs, &mut memory, at(0))),
        0,
        "the first sight is the transition"
    );
    assert_eq!(still(&pass_at(&fx, &knobs, &mut memory, at(30))), 0);
    let hourly = pass_at(&fx, &knobs, &mut memory, at(61));
    assert_eq!(still(&hourly), 1, "{:?}", kinds(&hourly));
    assert_eq!(still(&pass_at(&fx, &knobs, &mut memory, at(90))), 0);
    assert_eq!(still(&pass_at(&fx, &knobs, &mut memory, at(125))), 1);
}

#[test]
fn a_still_held_line_names_why_the_rehome_was_refused() {
    // A tracked change refuses the rehome; the standing hold's line must
    // carry that reason, not only which branch the checkout is on (#14973).
    let dirty = loom_fixture();
    git(&dirty.host, &["checkout", "--quiet", "-b", "feature/issue-756"]);
    write(&dirty.host.join("README.md"), "edited\n");
    let mut memory = Memory::default();
    let knobs = Knobs::default();
    let t0 = Utc::now();
    pass_at(&dirty, &knobs, &mut memory, t0);
    let said = pass_at(&dirty, &knobs, &mut memory, t0 + chrono::Duration::minutes(61));
    let line = &said
        .transitions
        .iter()
        .find(|t| t.kind == "still-held")
        .expect("a still-held line")
        .line;
    assert!(
        line.contains("the working tree has a tracked change"),
        "the still-held line names the refusal reason: {line}"
    );

    // A recent move refuses it too, and is named the same way.
    let moved = loom_fixture();
    git(&moved.host, &["checkout", "--quiet", "-b", "feature/issue-756"]);
    let mut memory = Memory::default();
    let knobs = Knobs::default();
    let t0 = Utc::now();
    pass_at(&moved, &knobs, &mut memory, t0);
    let said = pass_at(&moved, &knobs, &mut memory, t0 + chrono::Duration::minutes(61));
    let line = &said
        .transitions
        .iter()
        .find(|t| t.kind == "still-held")
        .expect("a still-held line")
        .line;
    assert!(
        line.contains("HEAD moved recently"),
        "the still-held line names the refusal reason: {line}"
    );
}

// ----------------------------------------------------------------------------
// #15301: every standing declined hold is said again, not only wrong-branch
// ----------------------------------------------------------------------------

/// The `still-held` transitions of a pass.
fn still_held(pass: &CheckoutPass) -> Vec<&Transition> {
    pass.transitions
        .iter()
        .filter(|t| t.kind == "still-held")
        .collect()
}

#[test]
fn a_standing_dirty_hold_is_said_again_with_its_lag_and_paths_until_it_is_rescued() {
    let fx = Fixture::new();
    fx.push("src/a.rs", "fn a() {}\n");
    write(&fx.host.join("README.md"), "edited here\n");
    let mut memory = Memory::default();
    let knobs = Knobs::default();
    let t0 = Utc::now();
    let at = |mins: i64| t0 + chrono::Duration::minutes(mins);

    let first = pass_at(&fx, &knobs, &mut memory, at(0));
    assert!(still_held(&first).is_empty(), "the first sight is the transition");
    assert!(still_held(&pass_at(&fx, &knobs, &mut memory, at(30))).is_empty());
    let hourly = pass_at(&fx, &knobs, &mut memory, at(61));
    let said = still_held(&hourly);
    assert_eq!(said.len(), 1, "{:?}", kinds(&hourly));
    assert_eq!(said[0].level, Level::Warn);
    let line = &said[0].line;
    assert!(line.contains("still `dirty` after 61 min"), "{line}");
    assert!(line.contains(", 1 behind"), "{line}");
    assert!(line.contains("README.md"), "{line}");
    assert!(still_held(&pass_at(&fx, &knobs, &mut memory, at(90))).is_empty());
    // The next interval is past `escalate_after` (120 min): the change is
    // saved and the checkout repaired (#16000), so there is no hold to say.
    let rescued = pass_at(&fx, &knobs, &mut memory, at(125));
    assert!(still_held(&rescued).is_empty(), "{:?}", kinds(&rescued));
    assert!(healed(only(&rescued).state), "{rescued:?}");
    assert!(kinds(&rescued).contains(&"rescued"), "{:?}", kinds(&rescued));
}

#[test]
fn a_standing_hold_on_installed_files_is_said_again_as_an_error() {
    let fx = Fixture::new();
    fx.push(".loom/scripts/spawn.sh", "#!/bin/sh\necho new\n");
    write(&fx.host.join("README.md"), "edited here\n");
    let mut memory = Memory::default();
    let knobs = Knobs::default();
    let t0 = Utc::now();
    pass_at(&fx, &knobs, &mut memory, t0);
    let hourly = pass_at(&fx, &knobs, &mut memory, t0 + chrono::Duration::minutes(61));
    let said = still_held(&hourly);
    assert_eq!(said.len(), 1, "{:?}", kinds(&hourly));
    assert_eq!(said[0].level, Level::Error);
    assert!(said[0].line.contains("installed Loom files are behind"), "{}", said[0].line);
}

#[test]
fn a_standing_diverged_hold_is_said_again_with_both_counts() {
    let fx = Fixture::new();
    fx.commit_locally("local.rs");
    fx.push("src/a.rs", "fn a() {}\n");
    let mut memory = Memory::default();
    let knobs = Knobs::default();
    let t0 = Utc::now();
    let at = |mins: i64| t0 + chrono::Duration::minutes(mins);

    pass_at(&fx, &knobs, &mut memory, at(0));
    let hourly = pass_at(&fx, &knobs, &mut memory, at(61));
    let said = still_held(&hourly);
    assert_eq!(said.len(), 1, "{:?}", kinds(&hourly));
    assert!(said[0].line.contains("still `diverged`"), "{}", said[0].line);
    assert!(said[0].line.contains(", 1 behind, 1 ahead"), "{}", said[0].line);
}

#[test]
fn a_standing_fetch_failure_is_said_again() {
    let fx = Fixture::new();
    let gone = fx.base().join("nowhere.git");
    git(&fx.host, &["remote", "set-url", "origin", gone.to_str().unwrap()]);
    let mut memory = Memory::default();
    let knobs = Knobs::default();
    let t0 = Utc::now();
    for n in 0..3 {
        pass_at(&fx, &knobs, &mut memory, t0 + chrono::Duration::minutes(n));
    }
    let hourly = pass_at(&fx, &knobs, &mut memory, t0 + chrono::Duration::minutes(61));
    let said = still_held(&hourly);
    assert_eq!(said.len(), 1, "{:?}", kinds(&hourly));
    assert!(said[0].line.contains("still `fetch-failed`"), "{}", said[0].line);
}

// ----------------------------------------------------------------------------
// #13835: the forge lookup runs last, and a rescue ref is reused
// ----------------------------------------------------------------------------

/// A pass whose `pr_head` stub counts its calls. Returns the count and the
/// pass, so a test can assert both the lookup's cost and the outcome.
fn lookups_in_a_pass(fx: &Fixture, knobs: &Knobs, now: DateTime<Utc>) -> (usize, CheckoutPass) {
    let calls = Rc::new(Cell::new(0_usize));
    let seen = Rc::clone(&calls);
    let answer = knobs.pr_head;
    let count = move |_: &Path, _: &str| {
        seen.set(seen.get() + 1);
        answer
    };
    let clock = move || now;
    let env = Env {
        write: knobs.write,
        held: &|| knobs.held,
        gate_in_flight: &*knobs.gate,
        hold: &|_| (!knobs.updating).then(MoveHold::free),
        network: knobs.network,
        backing_off: &|_| false,
        confirmed: &|_, _| None,
        breaker_open: &|| false,
        budget: None,
        elapsed: &|| Duration::ZERO,
        clock: &clock,
        pr_head: &count,
        expected_origin: &|_| knobs.expected_origin.clone(),
    };
    let pass = run(&env, std::slice::from_ref(&fx.host), &mut Memory::default());
    (calls.get(), pass)
}

/// A checkout off `main` carrying one commit of its own, with origin moved on:
/// the only shape in which the `pr_head` lookup is reached at all.
fn stranded_with_its_own_commit(fx: &Fixture) {
    git(&fx.host, &["checkout", "--quiet", "-b", "feature/issue-756"]);
    fx.commit_locally("src/feature.rs");
    fx.push("README.md", "two\n");
    git(&fx.host, &["fetch", "--quiet", "origin"]);
}

#[test]
fn the_merged_pr_lookup_is_the_last_question_asked() {
    // The one case that must still pay for it: everything local agrees.
    let fx = loom_fixture();
    stranded_with_its_own_commit(&fx);
    let (asked, found) = lookups_in_a_pass(&fx, &knobs_pr_head(Some(true)), much_later());
    assert_eq!(
        asked,
        1,
        "the lookup settles it: {:?} {:?}",
        kinds(&found),
        found.self_heal_left
    );
    assert!(kinds(&found).contains(&"rehomed"), "{:?}", kinds(&found));
}

#[test]
fn an_open_prs_head_is_put_back() {
    // #14973: the checkout a reviewer leaves behind is parked on an OPEN PR's
    // head. The lookup that vouches for its commits is `pr_head` — open or
    // merged (see host.rs, which drops the `merged_at` filter) — so a clean
    // checkout old enough to move goes back on the default branch with the PR
    // commits recoverable from the rescue ref.
    let fx = loom_fixture();
    stranded_with_its_own_commit(&fx);
    let stranded = fx.head();

    let (asked, found) = lookups_in_a_pass(&fx, &knobs_pr_head(Some(true)), much_later());

    assert_eq!(asked, 1, "the lookup settles it: {:?}", kinds(&found));
    assert!(kinds(&found).contains(&"rehomed"), "{:?}", kinds(&found));
    assert_eq!(git(&fx.host, &["symbolic-ref", "--short", "HEAD"]), "main");
    let refs = rescue_refs(&fx);
    assert_eq!(refs.len(), 1, "{refs:?}");
    let rescue = refs[0].split(' ').next().unwrap().to_string();
    assert!(rescue.ends_with(&stranded) || refs[0].ends_with(&stranded), "{refs:?}");
    // The PR's commits are still reachable from the rescue ref.
    let only_rescue = git(&fx.host, &["rev-list", "--count", &rescue, "--not", "origin/main"]);
    assert!(only_rescue.trim().parse::<usize>().unwrap() >= 1, "{refs:?}");
}

#[test]
fn a_local_refusal_costs_no_forge_lookup() {
    // "HEAD moved recently": `late()` is two hours on, inside the six-hour wait.
    let recent = loom_fixture();
    stranded_with_its_own_commit(&recent);
    let (asked, found) = lookups_in_a_pass(&recent, &knobs_pr_head(Some(true)), late());
    assert_eq!(asked, 0, "HEAD moved recently: {:?}", kinds(&found));
    assert_eq!(only(&found).state, CheckoutState::WrongBranch);

    // `loom.checkoutFf.detached=keep` on a detached HEAD.
    let pinned = loom_fixture();
    git(&pinned.host, &["checkout", "--quiet", "--detach", "HEAD"]);
    pinned.commit_locally("src/feature.rs");
    pinned.push("README.md", "two\n");
    git(&pinned.host, &["fetch", "--quiet", "origin"]);
    git(&pinned.host, &["config", "--local", "loom.checkoutFf.detached", "keep"]);
    let (asked, found) = lookups_in_a_pass(&pinned, &knobs_pr_head(Some(true)), much_later());
    assert_eq!(asked, 0, "detached on purpose: {:?}", kinds(&found));
    assert_eq!(only(&found).state, CheckoutState::WrongBranch);

    // A live `git` in the repository.
    let busy = loom_fixture();
    stranded_with_its_own_commit(&busy);
    let mut child = Command::new("git")
        .args(["hash-object", "--stdin"])
        .current_dir(&busy.host)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let (asked, found) = lookups_in_a_pass(&busy, &knobs_pr_head(Some(true)), much_later());
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(asked, 0, "a git process is running: {:?}", kinds(&found));
}

/// Check `main` out in a second worktree, so the `git checkout main` inside
/// `rehome` fails the same way on every pass.
fn hold_the_branch_elsewhere(fx: &Fixture) {
    let side = fx.host.parent().unwrap().join("side");
    git(&fx.host, &["worktree", "add", "--quiet", side.to_str().unwrap(), "main"]);
}

#[test]
fn a_rehome_whose_checkout_keeps_failing_reuses_its_rescue_ref() {
    let fx = loom_fixture();
    git(&fx.host, &["checkout", "--quiet", "-b", "feature/issue-756"]);
    let stranded = fx.head();
    hold_the_branch_elsewhere(&fx);
    fx.push("README.md", "two\n");
    git(&fx.host, &["fetch", "--quiet", "origin"]);

    // Two passes an hour apart: a timestamp-named ref would differ between them.
    let first = heal(&fx, much_later());
    let second = heal(&fx, much_later() + chrono::Duration::hours(1));

    // `rehome` declines with a reason when `stranded` doubts the checkout
    // (#14231); the reason travels in the pass result's `self_heal_left`.
    for pass in [&first, &second] {
        assert!(
            kinds(pass).contains(&"repair-failed"),
            "{:?}: {:?}",
            kinds(pass),
            pass.self_heal_left
        );
        assert!(!kinds(pass).contains(&"rehomed"), "{:?}", kinds(pass));
    }
    assert_eq!(git(&fx.host, &["symbolic-ref", "--short", "HEAD"]), "feature/issue-756");
    let refs = rescue_refs(&fx);
    assert_eq!(refs.len(), 1, "one rescue ref for one stranded HEAD: {refs:?}");
    assert!(refs[0].ends_with(&stranded), "{refs:?}");
    // Only the pass that made it reports making one.
    assert!(kinds(&first).contains(&"rescue-ref"), "{:?}", kinds(&first));
    assert!(!kinds(&second).contains(&"rescue-ref"), "{:?}", kinds(&second));
}

#[test]
fn a_checkout_left_off_its_branch_says_why_it_was_not_put_back() {
    let fx = loom_fixture();
    git(&fx.host, &["checkout", "--quiet", "-b", "feature/issue-756"]);
    fx.push("README.md", "two\n");
    git(&fx.host, &["fetch", "--quiet", "origin"]);

    // `late()` is inside the six-hour wait: `stranded` answers "HEAD moved recently".
    let found = heal(&fx, late());

    assert_eq!(only(&found).state, CheckoutState::WrongBranch, "{:?}", kinds(&found));
    assert!(
        found
            .self_heal_left
            .iter()
            .any(|why| why.contains("HEAD moved recently")),
        "{:?}",
        found.self_heal_left
    );
}

#[test]
fn a_rescue_ref_at_another_sha_is_not_reused() {
    let fx = loom_fixture();
    let elsewhere = fx.head();
    git(&fx.host, &["checkout", "--quiet", "-b", "feature/issue-756"]);
    fx.commit_locally(".loom/scripts/tests/check-ci-suite-manifest.sh");
    let stranded = fx.head();
    git(
        &fx.host,
        &[
            "update-ref",
            "refs/loom/rescue/20991231T235959Z",
            &elsewhere,
        ],
    );
    hold_the_branch_elsewhere(&fx);
    fx.push("README.md", "two\n");
    git(&fx.host, &["fetch", "--quiet", "origin"]);

    let found = pass_at(&fx, &knobs_pr_head(Some(true)), &mut Memory::default(), much_later());

    assert!(kinds(&found).contains(&"repair-failed"), "{:?}", kinds(&found));
    let refs = rescue_refs(&fx);
    assert_eq!(refs.len(), 2, "the other ref is at another commit: {refs:?}");
    assert!(refs.iter().any(|r| r.ends_with(&stranded)), "{refs:?}");
    assert!(refs.iter().any(|r| r.ends_with(&elsewhere)), "{refs:?}");
}

#[test]
fn a_rehome_that_carried_nothing_does_not_say_it_carried_zero_commits() {
    let carried_none = loom_fixture();
    git(&carried_none.host, &["checkout", "--quiet", "-b", "feature/issue-756"]);
    carried_none.push("README.md", "two\n");
    git(&carried_none.host, &["fetch", "--quiet", "origin"]);
    let found = heal(&carried_none, much_later());
    let line = &only_repair(&found, "rehomed").line;
    assert!(!line.contains("commit(s)"), "{line}");
    assert!(line.contains("put back on `main` from `feature/issue-756`"), "{line}");

    // One carried commit still names itself.
    let carried_one = loom_fixture();
    stranded_with_its_own_commit(&carried_one);
    let found =
        pass_at(&carried_one, &knobs_pr_head(Some(true)), &mut Memory::default(), much_later());
    let line = &only_repair(&found, "rehomed").line;
    assert!(line.contains("(1 commit(s) only on a PR)"), "{line}");
}

/// The pass's single transition of `kind`.
fn only_repair<'a>(pass: &'a CheckoutPass, kind: &str) -> &'a Transition {
    let found: Vec<_> = pass.transitions.iter().filter(|t| t.kind == kind).collect();
    assert_eq!(found.len(), 1, "one {kind}: {:?}", kinds(pass));
    found[0]
}

// ----------------------------------------------------------------------------
// #16000: a stale lock, and a tracked change on a stranded or a dirty checkout
// ----------------------------------------------------------------------------

/// The host off `main` — on a PR-shaped branch, or detached at its old HEAD —
/// behind an origin the clone already holds, with an empty `index.lock` that
/// `much_later()` finds seven hours old. Returns the old HEAD.
fn stranded_with_a_lock(fx: &Fixture, detach: bool) -> String {
    if detach {
        git(&fx.host, &["checkout", "--quiet", "--detach", "HEAD"]);
    } else {
        git(&fx.host, &["checkout", "--quiet", "-b", "pr270"]);
    }
    let old = fx.head();
    fx.push("README.md", "two\n");
    git(&fx.host, &["fetch", "--quiet", "origin"]);
    write(&fx.host.join(".git/index.lock"), "");
    old
}

/// `fingerprint` without `for-each-ref`: a fetch moves `origin/main`, and
/// nothing else in it is the pass's to change.
fn assert_still(fx: &Fixture, before: &(Snapshot, String, String, Vec<bool>)) {
    let after = fingerprint(fx);
    assert_eq!(after.0, before.0, "files, index and HEAD are unchanged");
    assert_eq!(
        (&after.2, &after.3),
        (&before.2, &before.3),
        "stashes and markers are unchanged"
    );
}

/// The rescue's patch files in the git dir, by name.
fn patches(fx: &Fixture) -> Vec<String> {
    fs::read_dir(fx.host.join(".git"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("loom-rescue-") && n.ends_with(".patch"))
        .collect()
}

#[test]
fn a_stranded_checkout_with_a_stale_empty_index_lock_is_put_back() {
    // The fleet's shape: `pr810`, clean, a three-day-old lock and no `git`.
    for detach in [false, true] {
        let fx = loom_fixture();
        let old = stranded_with_a_lock(&fx, detach);
        let tip = fx.origin_tip();

        let found = heal(&fx, much_later());

        assert!(healed(only(&found).state), "detach={detach}: {found:?}");
        assert_eq!(fx.head(), tip, "detach={detach}");
        assert_eq!(git(&fx.host, &["symbolic-ref", "--short", "HEAD"]), "main", "detach={detach}");
        assert!(!fx.host.join(".git/index.lock").exists(), "detach={detach}");
        let k = kinds(&found);
        assert!(k.contains(&"lock-removed") && k.contains(&"rehomed"), "detach={detach}: {k:?}");
        let removed = only_repair(&found, "lock-removed");
        assert!(
            removed.line.contains("index.lock") && removed.line.contains(fx.host.to_str().unwrap()),
            "{}",
            removed.line
        );
        assert!(rescue_refs(&fx)[0].ends_with(&old), "detach={detach}");
    }
}

#[test]
fn a_young_or_non_empty_index_lock_leaves_a_stranded_checkout_alone() {
    let fx = loom_fixture();
    stranded_with_a_lock(&fx, false);
    let lock = fx.host.join(".git/index.lock");
    // Young at `much_later()`: its time is 20 minutes before that pass's clock.
    let touched = fs::File::options().write(true).open(&lock).unwrap();
    touched
        .set_modified(std::time::SystemTime::now() + Duration::from_secs(6 * 3600 + 40 * 60))
        .unwrap();
    drop(touched);

    let before = fingerprint(&fx);
    let found = pass_at(&fx, &Knobs::default(), &mut Memory::default(), much_later());
    assert_eq!(only(&found).state, CheckoutState::WrongBranch);
    assert_still(&fx, &before);
    assert!(
        found
            .self_heal_left
            .iter()
            .any(|w| w.contains("index.lock is young or not empty")),
        "{:?}",
        found.self_heal_left
    );

    // Not empty, however old: the same.
    write(&lock, "held\n");
    let before = fingerprint(&fx);
    let found = pass_at(&fx, &Knobs::default(), &mut Memory::default(), much_later());
    assert_eq!(only(&found).state, CheckoutState::WrongBranch);
    assert_still(&fx, &before);
    assert_eq!(fs::read_to_string(&lock).unwrap(), "held\n");
}

#[test]
fn a_live_git_process_leaves_a_stranded_lock_alone() {
    let fx = loom_fixture();
    stranded_with_a_lock(&fx, false);
    let mut child = Command::new("git")
        .args(["hash-object", "--stdin"])
        .current_dir(&fx.host)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();

    let before = fingerprint(&fx);
    let found = pass_at(&fx, &Knobs::default(), &mut Memory::default(), much_later());

    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(only(&found).state, CheckoutState::WrongBranch);
    assert_still(&fx, &before);
    assert!(
        found
            .self_heal_left
            .iter()
            .any(|w| w.contains("a git process is running")),
        "{:?}",
        found.self_heal_left
    );
}

#[test]
fn a_dirty_default_branch_is_rescued_once_the_hold_has_stood() {
    let fx = loom_fixture();
    write(&fx.host.join("README.md"), "mine\n");
    write(&fx.host.join("notes/new.txt"), "staged\n");
    git(&fx.host, &["add", "notes/new.txt"]);
    let tip = fx.push("src/a.rs", "fn a() {}\n");
    git(&fx.host, &["fetch", "--quiet", "origin"]);
    let t = Utc::now();
    let mut memory = Memory::default();
    let knobs = Knobs::default();
    let at = |mins: i64| t + chrono::Duration::minutes(mins);

    let first = pass_at(&fx, &knobs, &mut memory, at(0));
    assert_eq!(only(&first).state, CheckoutState::Dirty);

    // One minute short of `escalate_after` (120): held, the edits where they were.
    let soon = pass_at(&fx, &knobs, &mut memory, at(119));
    assert_eq!(only(&soon).state, CheckoutState::Dirty);
    assert!(!kinds(&soon).contains(&"rescued"), "{:?}", kinds(&soon));
    assert_eq!(fs::read_to_string(fx.host.join("README.md")).unwrap(), "mine\n");
    assert!(stashes(&fx).is_empty(), "nothing was stashed yet");
    assert!(rescue_refs(&fx).is_empty(), "no repair was begun");
    assert!(patches(&fx).is_empty(), "no patch was written yet");

    // At the threshold: rescued on the pass that would otherwise have asked.
    let due = pass_at(&fx, &knobs, &mut memory, at(120));
    assert!(healed(only(&due).state), "{due:?}");
    assert_eq!(fx.head(), tip);
    assert_eq!(git(&fx.host, &["status", "--porcelain"]), "");
    let k = kinds(&due);
    assert!(k.contains(&"repaired") && k.contains(&"cleared"), "{k:?}");
    assert!(!k.contains(&"escalated"), "{k:?}");
    let rescued = only_repair(&due, "rescued");
    assert_eq!(rescued.level, Level::Warn);
    // The line names the stash and a patch under the git dir, outside the tree.
    let list = stashes(&fx);
    let (_, name) = list.rsplit_once(": ").expect("one stash");
    assert!(name.starts_with("loom-rescue-"), "{list}");
    assert!(rescued.line.contains(&format!("stash {name}")), "{}", rescued.line);
    let patch = fx.host.join(".git").join(format!("{name}.patch"));
    assert!(rescued.line.contains(patch.to_str().unwrap()), "{}", rescued.line);
    // Both copies hold every change: the modified file and the staged new one.
    let diff = fs::read_to_string(&patch).unwrap();
    assert!(diff.contains("+mine") && diff.contains("+staged"), "{diff}");
    let saved = git(&fx.host, &["stash", "show", "--name-only", "stash@{0}"]);
    assert!(saved.contains("README.md") && saved.contains("notes/new.txt"), "{saved}");
}

#[test]
fn a_dirty_checkout_without_install_metadata_is_rescued_too() {
    // The rescue saves what it cannot judge: no `.loom/install-metadata.json`
    // anywhere, and no local commit to vouch for.
    let fx = Fixture::new();
    write(&fx.host.join("README.md"), "mine\n");
    let tip = fx.push("src/a.rs", "fn a() {}\n");
    git(&fx.host, &["fetch", "--quiet", "origin"]);
    let t = Utc::now();
    let mut memory = Memory::default();

    let first = pass_at(&fx, &Knobs::default(), &mut memory, t);
    assert_eq!(only(&first).state, CheckoutState::Dirty);
    let due = pass_at(&fx, &Knobs::default(), &mut memory, t + chrono::Duration::minutes(120));

    assert!(healed(only(&due).state), "{due:?}");
    assert!(kinds(&due).contains(&"rescued"), "{:?}", kinds(&due));
    assert_eq!(fx.head(), tip);
    assert_eq!(fs::read_to_string(fx.host.join("README.md")).unwrap(), "one\n");
}

#[test]
fn a_stranded_checkout_with_a_tracked_change_is_rescued_once_held() {
    let fx = loom_fixture();
    git(&fx.host, &["checkout", "--quiet", "-b", "pr270"]);
    let old = fx.head();
    write(&fx.host.join("README.md"), "edited\n");
    let tip = fx.push("src/a.rs", "fn a() {}\n");
    git(&fx.host, &["fetch", "--quiet", "origin"]);
    let mut memory = Memory::default();
    let knobs = Knobs::default();

    let first = pass_at(&fx, &knobs, &mut memory, much_later());
    assert_eq!(only(&first).state, CheckoutState::WrongBranch);
    let soon = pass_at(&fx, &knobs, &mut memory, much_later() + chrono::Duration::minutes(119));
    assert_eq!(only(&soon).state, CheckoutState::WrongBranch);
    assert_eq!(fs::read_to_string(fx.host.join("README.md")).unwrap(), "edited\n");
    assert!(stashes(&fx).is_empty());

    let due = pass_at(&fx, &knobs, &mut memory, much_later() + chrono::Duration::minutes(120));

    assert!(healed(only(&due).state), "{due:?}");
    assert_eq!(fx.head(), tip);
    assert_eq!(git(&fx.host, &["symbolic-ref", "--short", "HEAD"]), "main");
    let k = kinds(&due);
    assert!(k.contains(&"rescued") && k.contains(&"rehomed"), "{k:?}");
    assert!(stashes(&fx).contains("loom-rescue-"));
    let refs = rescue_refs(&fx);
    assert!(refs.iter().any(|r| r.ends_with(&old)), "{refs:?}");
}

#[test]
fn a_stash_that_fails_stops_the_rescue_before_the_reset_and_asks_the_operator() {
    // Unmerged index entries and no operation marker: `stash push` cannot
    // save that index. The patch is written first, so the change is saved
    // anyway; the tree is as it was, and the hold is escalated as any other.
    let fx = loom_fixture();
    let base = git(&fx.host, &["rev-parse", "HEAD:README.md"]);
    write(&fx.host.join("other.txt"), "theirs\n");
    let theirs = git(&fx.host, &["hash-object", "-w", "other.txt"]);
    fs::remove_file(fx.host.join("other.txt")).unwrap();
    let mut info = Command::new("git");
    info.arg("-C")
        .arg(&fx.host)
        .args(["update-index", "--index-info"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null());
    let mut child = info.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for stage in [1, 2, 3] {
        let blob = if stage == 1 { &base } else { &theirs };
        std::io::Write::write_fmt(&mut stdin, format_args!("100644 {blob} {stage}\tREADME.md\n"))
            .unwrap();
    }
    drop(stdin);
    assert!(child.wait().unwrap().success());
    assert!(git(&fx.host, &["status", "--porcelain"]).starts_with("UU README.md"));

    let behind = fx.push("src/a.rs", "fn a() {}\n");
    git(&fx.host, &["fetch", "--quiet", "origin"]);
    let t = Utc::now();
    let mut memory = Memory::default();
    let first = pass_at(&fx, &Knobs::default(), &mut memory, t);
    assert_eq!(only(&first).state, CheckoutState::Dirty, "{first:?}");
    let head = fx.head();

    let due = pass_at(&fx, &Knobs::default(), &mut memory, t + chrono::Duration::minutes(120));

    let k = kinds(&due);
    assert!(k.contains(&"repair-failed") && k.contains(&"escalated"), "{k:?}");
    assert!(!k.contains(&"rescued") && !k.contains(&"repaired"), "{k:?}");
    assert_eq!(fx.head(), head, "nothing was reset");
    assert_ne!(head, behind);
    assert_eq!(git(&fx.host, &["status", "--porcelain"]), "UU README.md");
    let failed = only_repair(&due, "repair-failed");
    assert!(failed.line.contains("git stash failed"), "{}", failed.line);
    // The patch was written before the stash was tried. On an unmerged entry
    // `git diff HEAD` has no stage-0 blob to compare with, so it names the
    // working file (not the index stages); the tree is what holds those, and
    // it is untouched.
    let saved = patches(&fx);
    assert_eq!(saved.len(), 1, "{saved:?}");
    let diff = fs::read_to_string(fx.host.join(".git").join(&saved[0])).unwrap();
    assert!(diff.contains("b/README.md") && diff.contains("+one"), "{diff}");

    // The stash keeps failing on the same dirt, so a later due pass reuses the
    // saved patch instead of writing a new full-tree copy every pass.
    let again = pass_at(&fx, &Knobs::default(), &mut memory, t + chrono::Duration::minutes(250));
    assert!(kinds(&again).contains(&"repair-failed"), "{:?}", kinds(&again));
    assert_eq!(patches(&fx), saved, "a retried rescue wrote another patch");
}

#[test]
fn a_standing_dirty_hold_names_why_the_repair_was_declined() {
    let fx = loom_fixture();
    write(&fx.host.join("README.md"), "mine\n");
    fx.push("src/a.rs", "fn a() {}\n");
    git(&fx.host, &["fetch", "--quiet", "origin"]);
    let mut memory = Memory::default();
    let knobs = Knobs::default();
    let t0 = Utc::now();
    pass_at(&fx, &knobs, &mut memory, t0);
    let said = pass_at(&fx, &knobs, &mut memory, t0 + chrono::Duration::minutes(61));
    let line = &still_held(&said)[0].line;
    assert!(
        line.contains(
            "(self-heal: left alone: `README.md` has an uncommitted change and Loom does not \
             manage it)"
        ),
        "{line}"
    );
}

// ----------------------------------------------------------------------------
// #16000 operator ruling (2026-12-02): park clean non-default branches with
// unpushed commits, and escalate long-failing / backed-off fetches
// ----------------------------------------------------------------------------

#[test]
fn a_clean_non_default_branch_with_unpushed_commits_is_parked_and_kept() {
    for answer in [None, Some(false)] {
        let fx = loom_fixture();
        git(&fx.host, &["checkout", "--quiet", "-b", "pr188-review"]);
        fx.commit_locally("src/review1.rs");
        fx.commit_locally("src/review2.rs");
        let parked_head = fx.head();
        let tip = fx.push("src/a.rs", "fn a() {}\n");
        git(&fx.host, &["fetch", "--quiet", "origin"]);

        let found = pass_at(&fx, &knobs_pr_head(answer), &mut Memory::default(), much_later());

        assert!(healed(only(&found).state), "answer={answer:?}: {found:?}");
        assert_eq!(fx.head(), tip, "checkout returned to main and fast-forwarded");
        assert_eq!(git(&fx.host, &["symbolic-ref", "--short", "HEAD"]), "main");
        // The local branch stays untouched at its unpushed tip.
        assert_eq!(
            git(&fx.host, &["rev-parse", "refs/heads/pr188-review"]),
            parked_head,
            "the parked branch keeps every unpushed commit"
        );
        let refs = rescue_refs(&fx);
        assert_eq!(refs.len(), 1, "{refs:?}");
        assert!(refs[0].ends_with(&parked_head), "{refs:?}");
        let rehomed = only_repair(&found, "rehomed");
        assert!(
            rehomed.line.contains("parked 2 unpushed commit(s)")
                && rehomed.line.contains("`pr188-review`"),
            "{}",
            rehomed.line
        );
    }
}

#[test]
fn a_dirty_non_default_branch_with_unpushed_non_pr_commits_is_not_parked() {
    // Ruling is clean-tree only: a dirty tree on a non-default branch with
    // unpushed non-PR commits stays held even once the hold passes escalate_after.
    let fx = loom_fixture();
    git(&fx.host, &["checkout", "--quiet", "-b", "pr188-review"]);
    fx.commit_locally("src/review1.rs");
    write(&fx.host.join("README.md"), "dirty\n");
    fx.push("src/a.rs", "fn a() {}\n");
    git(&fx.host, &["fetch", "--quiet", "origin"]);
    let mut memory = Memory::default();
    let knobs = knobs_pr_head(Some(false));

    let first = pass_at(&fx, &knobs, &mut memory, much_later());
    assert_eq!(only(&first).state, CheckoutState::WrongBranch);
    let due = pass_at(&fx, &knobs, &mut memory, much_later() + chrono::Duration::minutes(120));
    assert_eq!(only(&due).state, CheckoutState::WrongBranch);
    assert_eq!(git(&fx.host, &["symbolic-ref", "--short", "HEAD"]), "pr188-review");
    assert_eq!(fs::read_to_string(fx.host.join("README.md")).unwrap(), "dirty\n");
}

#[test]
fn a_detached_head_with_unpushed_non_pr_commits_is_still_held() {
    for answer in [None, Some(false)] {
        let fx = loom_fixture();
        git(&fx.host, &["checkout", "--quiet", "--detach", "HEAD"]);
        fx.commit_locally("src/feature.rs");
        fx.push("README.md", "two\n");
        git(&fx.host, &["fetch", "--quiet", "origin"]);
        let knobs = knobs_pr_head(answer);
        assert_eq!(
            assert_untouched_with(&fx, &knobs, much_later()),
            CheckoutState::WrongBranch,
            "detached HEAD has no branch to keep: answer={answer:?}"
        );
    }
}

#[test]
fn a_long_failing_fetch_is_escalated_to_the_operator() {
    let fx = Fixture::new();
    let gone = fx.base().join("nowhere.git");
    git(&fx.host, &["remote", "set-url", "origin", gone.to_str().unwrap()]);
    let mut memory = Memory::default();
    let knobs = Knobs::default();
    let t0 = Utc::now();
    let at = |mins: i64| t0 + chrono::Duration::minutes(mins);

    for n in 0..3 {
        let p = pass_at(&fx, &knobs, &mut memory, at(n));
        assert_eq!(only(&p).state, CheckoutState::FetchFailed);
    }
    let soon = pass_at(&fx, &knobs, &mut memory, at(119));
    assert!(!kinds(&soon).contains(&"escalated"), "{:?}", kinds(&soon));

    let due = pass_at(&fx, &knobs, &mut memory, at(120));
    let esc: Vec<_> = due
        .transitions
        .iter()
        .filter(|t| t.kind == "escalated")
        .collect();
    assert_eq!(esc.len(), 1, "{:?}", kinds(&due));
    assert_eq!(esc[0].level, Level::Error);
    assert!(
        esc[0].line.contains("fetch-failed") && esc[0].line.contains("fetch origin"),
        "{}",
        esc[0].line
    );
    // Escalated once per hold.
    let later = pass_at(&fx, &knobs, &mut memory, at(180));
    assert!(!kinds(&later).contains(&"escalated"), "{:?}", kinds(&later));
}

#[test]
fn a_backed_off_remote_past_threshold_reports_fetch_failed() {
    let fx = Fixture::new();
    let mut memory = Memory::default();
    let knobs = Knobs {
        backing_off: vec![fx.host.clone()],
        ..Knobs::default()
    };
    let t0 = Utc::now();
    let at = |mins: i64| t0 + chrono::Duration::minutes(mins);

    let first = pass_at(&fx, &knobs, &mut memory, at(0));
    assert_eq!(first.probes, 0);
    assert_eq!(only(&first).state, CheckoutState::Current);

    let soon = pass_at(&fx, &knobs, &mut memory, at(119));
    assert_eq!(soon.probes, 0);
    assert_eq!(only(&soon).state, CheckoutState::Current);

    let stale = pass_at(&fx, &knobs, &mut memory, at(120));
    assert_eq!(stale.probes, 0, "still honours backoff: no extra probe");
    assert_eq!(only(&stale).state, CheckoutState::FetchFailed, "{stale:?}");
}

#[test]
fn a_deferred_checkout_observes_remote_backoff_recovery_and_restart() {
    let fx = Fixture::new();
    let mut memory = Memory::default();
    let mut knobs = Knobs {
        backing_off: vec![fx.host.clone()],
        ..Knobs::default()
    };
    let at = |mins| t0() + chrono::Duration::minutes(mins);
    let first = pass_at(&fx, &knobs, &mut memory, at(0));
    assert_eq!(only(&first).state, CheckoutState::Current);

    // The workspace recovers and then backs off again while checkout has no budget.
    git(&fx.host, &["fetch", "--quiet", "origin"]);
    knobs.budget = Some(Duration::ZERO);
    knobs.backing_off.clear();
    assert_eq!(pass_at(&fx, &knobs, &mut memory, at(119)).deferred, 1);
    knobs.backing_off.push(fx.host.clone());
    assert_eq!(pass_at(&fx, &knobs, &mut memory, at(120)).deferred, 1);

    knobs.budget = None;
    for (mins, state) in [
        (121, CheckoutState::Current),
        (240, CheckoutState::FetchFailed),
    ] {
        let pass = pass_at(&fx, &knobs, &mut memory, at(mins));
        assert_eq!(only(&pass).state, state, "minute {mins}: {pass:?}");
        assert_eq!((pass.probes, pass.fetches), (0, 0));
    }
}

#[test]
fn a_health_gate_preserves_continuous_remote_backoff() {
    let fx = Fixture::new();
    let mut memory = Memory::default();
    let mut knobs = Knobs {
        backing_off: vec![fx.host.clone()],
        ..Knobs::default()
    };
    let at = |mins| t0() + chrono::Duration::minutes(mins);
    for (mins, gated, state) in [
        (0, false, CheckoutState::Current),
        (119, true, CheckoutState::GateInFlight),
        (121, false, CheckoutState::FetchFailed),
    ] {
        knobs.gate = Box::new(move |_| gated);
        let pass = pass_at(&fx, &knobs, &mut memory, at(mins));
        assert_eq!(only(&pass).state, state, "minute {mins}: {pass:?}");
        assert_eq!((pass.probes, pass.fetches), (0, 0));
    }
}

#[test]
fn an_offline_pass_restarts_the_online_backoff_clock() {
    let fx = Fixture::new();
    let mut memory = Memory::default();
    let online = Knobs {
        backing_off: vec![fx.host.clone()],
        ..Knobs::default()
    };
    let offline = Knobs {
        network: false,
        ..Knobs::default()
    };
    let at = |mins| t0() + chrono::Duration::minutes(mins);
    for (mins, knobs, state) in [
        (0, &online, CheckoutState::Current),
        (1, &offline, CheckoutState::Current),
        (121, &online, CheckoutState::Current),
        (240, &online, CheckoutState::Current),
        (241, &online, CheckoutState::FetchFailed),
    ] {
        let pass = pass_at(&fx, knobs, &mut memory, at(mins));
        assert_eq!(only(&pass).state, state, "minute {mins}: {pass:?}");
        assert_eq!((pass.probes, pass.fetches), (0, 0));
    }
}

#[test]
fn a_parked_non_default_branch_is_recorded_in_the_telemetry_store() {
    use crate::observability::ops::capture::{capture, without_global_sink};
    use crate::telemetry::TelemetryRecord;

    let fx = loom_fixture();
    let main_before = fx.head();
    git(&fx.host, &["checkout", "--quiet", "-b", "pr188-review"]);
    fx.commit_locally("src/review1.rs");
    fx.commit_locally("src/review2.rs");
    let parked_head = fx.head();
    let tip = fx.push("src/a.rs", "fn a() {}\n");
    git(&fx.host, &["fetch", "--quiet", "origin"]);

    // Live exporting pass emits `checkout.branch_parked` immediately.
    let mut memory = Memory::default();
    let (pass, captured) =
        capture(|| pass_at(&fx, &knobs_pr_head(Some(false)), &mut memory, much_later()));
    assert!(healed(only(&pass).state), "{pass:?}");
    assert_eq!(fx.head(), tip);
    assert_eq!(pass.parked_branches.len(), 1);
    let emitted: Vec<_> = captured
        .records
        .iter()
        .filter_map(|r| match r {
            TelemetryRecord::CheckoutBranchParked(p) => Some(p.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(emitted.len(), 1, "{:?}", captured.records);
    let r = &emitted[0];
    assert_eq!(r.branch, "pr188-review");
    assert_eq!(r.ref_name, "refs/heads/pr188-review");
    assert_eq!(r.default_branch, "main");
    assert_eq!(r.unpushed_commits, 2);
    assert_eq!(r.from_sha, parked_head);
    assert_eq!(r.to_sha, main_before);
    assert!(r.rescue_ref.starts_with("refs/loom/rescue/"), "{}", r.rescue_ref);
    assert!(r.has_provenance());

    // Startup pass (no exporter yet) holds the record in memory and flushes it
    // on the next exporting pass.
    let fx2 = loom_fixture();
    git(&fx2.host, &["checkout", "--quiet", "-b", "pr199-review"]);
    fx2.commit_locally("src/other.rs");
    let parked2 = fx2.head();
    let mut mem2 = Memory::default();
    let boot = without_global_sink(|| pass_at(&fx2, &knobs_pr_head(None), &mut mem2, much_later()));
    assert_eq!(boot.parked_branches.len(), 1);
    assert_eq!(boot.parked_branches[0].from_sha, parked2);

    let (_, flushed) = capture(|| pass_at(&fx2, &Knobs::default(), &mut mem2, much_later()));
    let flushed_parked: Vec<_> = flushed
        .records
        .iter()
        .filter_map(|r| match r {
            TelemetryRecord::CheckoutBranchParked(p) => Some(p.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(flushed_parked.len(), 1, "{:?}", flushed.records);
    assert_eq!(flushed_parked[0].branch, "pr199-review");
    assert_eq!(flushed_parked[0].from_sha, parked2);
}

#[test]
fn a_drifted_origin_url_is_repaired_and_fast_forwarded_in_one_pass() {
    // Mirrors the loom-crew-2 incident (#16000): `remote.origin.url` was
    // overwritten with `/ingress-origin`, causing `workspace_resync` to put
    // the checkout into `backing_off` while `origin/main` froze.
    let fx = loom_fixture();
    let real_origin = git(&fx.host, &["config", "--local", "--get", "remote.origin.url"]);
    let tip = fx.push("src/new.rs", "fn new() {}\n");
    git(&fx.host, &["remote", "set-url", "origin", "/ingress-origin"]);

    let knobs = Knobs {
        backing_off: vec![fx.host.clone()],
        expected_origin: Some(real_origin.clone()),
        ..Knobs::default()
    };
    let mut memory = Memory::default();
    let found = pass_at(&fx, &knobs, &mut memory, t0());

    assert_eq!(only(&found).state, CheckoutState::FastForwarded, "{found:?}");
    assert_eq!(fx.head(), tip, "fetched and fast-forwarded on the same pass");
    assert_eq!(git(&fx.host, &["config", "--local", "--get", "remote.origin.url"]), real_origin);
    let repaired = only_repair(&found, "origin-repaired");
    assert_eq!(repaired.level, Level::Warn);
    assert!(
        !repaired.line.contains("/ingress-origin") && !repaired.line.contains(&real_origin),
        "{}",
        repaired.line
    );

    // A verified fetch breaks continuity even when the workspace still reports backoff.
    let next = pass_at(&fx, &knobs, &mut memory, t0() + chrono::Duration::minutes(120));
    assert_eq!(only(&next).state, CheckoutState::Current);
    assert_eq!((next.probes, next.fetches), (0, 0));
}

#[test]
fn a_repaired_origin_url_never_logs_the_embedded_credential() {
    // An authenticated HTTPS origin pointing at the wrong repo must be repaired
    // without its userinfo reaching the log line or the published transition.
    let fx = loom_fixture();
    let real_origin = git(&fx.host, &["config", "--local", "--get", "remote.origin.url"]);
    let secret = "FAKE-NOT-A-REAL-TOKEN-0000";
    git(
        &fx.host,
        &[
            "remote",
            "set-url",
            "origin",
            &format!("https://x-access-token:quote'{secret}@example.invalid/other/repo.git"),
        ],
    );

    let knobs = Knobs {
        expected_origin: Some(real_origin.clone()),
        ..Knobs::default()
    };
    let found = pass_at(&fx, &knobs, &mut Memory::default(), Utc::now());

    assert_eq!(git(&fx.host, &["config", "--local", "--get", "remote.origin.url"]), real_origin);
    let repaired = only_repair(&found, "origin-repaired");
    assert!(!repaired.line.contains("example.invalid/other/repo.git"), "{}", repaired.line);
    for r in &found.transitions {
        assert!(!r.line.contains(secret), "credential leaked: {}", r.line);
    }
    assert!(!format!("{found:?}").contains(secret), "credential leaked in report");
}

#[test]
fn failed_origin_repair_omits_git_stderr_and_urls() {
    let fx = loom_fixture();
    let secret = "FAKE-ONLY-REPAIR-ERROR";
    let old = format!("https://user:quote'{secret}@example.invalid/other/repo.git");
    git(&fx.host, &["remote", "set-url", "origin", &old]);
    // Git rejects set-url while its configuration is locked.
    write(&fx.host.join(".git/config.lock"), "");
    let found = pass(
        &fx,
        &Knobs {
            expected_origin: Some(fx.origin.to_string_lossy().into_owned()),
            ..Knobs::default()
        },
    );
    assert_eq!(only(&found).state, CheckoutState::FetchFailed);
    let repair = only_repair(&found, "repair-failed");
    assert!(!repair.line.contains("config.lock"));
    assert!(!format!("{found:?}").contains(secret));
    assert_eq!(git(&fx.host, &["remote", "get-url", "origin"]), old);
}

#[test]
fn credential_bearing_expected_origin_never_reaches_git_or_the_transition() {
    use crate::fleet_sync::git_spawn_log;
    let fx = loom_fixture();
    let secret = "FAKE-EXPECTED-PASSWORD";
    let url = format!("https://user:quote'{secret}@forge.invalid/acme/app.git");
    assert!(super::super::canonical_origin_url(&url).is_none());
    let before = git(&fx.host, &["remote", "get-url", "origin"]);
    let found = pass(
        &fx,
        &Knobs {
            expected_origin: Some(url),
            ..Knobs::default()
        },
    );
    assert_eq!(only(&found).state, CheckoutState::FetchFailed);
    assert!(!format!("{found:?}").contains(secret));
    assert_eq!(git(&fx.host, &["remote", "get-url", "origin"]), before);
    assert!(!git_spawn_log::snapshot()
        .iter()
        .any(|r| r.root == fx.host.to_string_lossy()
            && r.argv.iter().any(|arg| arg.contains(secret))));
}

#[test]
fn repaired_origin_fetches_its_own_tip_before_using_a_cached_confirmation() {
    let fx = loom_fixture();
    let other = fx.base().join("other.git");
    git(&fx.base(), &["clone", "--bare", fx.origin.to_str().unwrap(), "other.git"]);
    let other_seed = fx.clone_as("other-seed");
    git(&other_seed, &["remote", "set-url", "origin", other.to_str().unwrap()]);
    write(&other_seed.join("other"), "from the previous repository");
    git(&other_seed, &["add", "other"]);
    git(&other_seed, &["commit", "-qm", "other tip"]);
    git(&other_seed, &["push", "origin", "main"]);
    let wrong = git(&other_seed, &["rev-parse", "HEAD"]);
    git(&fx.host, &["remote", "set-url", "origin", other.to_str().unwrap()]);
    git(&fx.host, &["fetch", "origin"]);
    let base = fx.head();
    let registered = fx.push("registered", "from the registered repository");
    let mut knobs = Knobs {
        expected_origin: Some(fx.origin.to_str().unwrap().to_owned()),
        confirmed: Some(wrong.clone()),
        network: false,
        ..Knobs::default()
    };
    let offline = pass(&fx, &knobs);
    assert_eq!(only(&offline).state, CheckoutState::FetchFailed);
    assert_eq!(fx.head(), base);
    assert_eq!(offline.fetches, 0);
    knobs.network = true;
    // Fresh pass memory simulates a restart with the repaired URL already on disk.
    let online = pass(&fx, &knobs);
    assert_eq!(only(&online).state, CheckoutState::FastForwarded, "{online:?}");
    assert_eq!(online.fetches, 1);
    assert_eq!(fx.head(), registered);
    assert_ne!(fx.head(), wrong);
}

#[test]
fn repair_replaces_only_the_effective_fetch_url_and_preserves_mirrors() {
    let fx = loom_fixture();
    let expected = fx.origin.to_str().unwrap();
    git(&fx.host, &["remote", "set-url", "origin", "/ingress-origin"]);
    git(&fx.host, &["remote", "set-url", "--add", "origin", expected]);
    git(
        &fx.host,
        &[
            "remote",
            "set-url",
            "--add",
            "--push",
            "origin",
            "/push-mirror",
        ],
    );
    let found = pass(
        &fx,
        &Knobs {
            expected_origin: Some(expected.to_owned()),
            ..Knobs::default()
        },
    );
    only_repair(&found, "origin-repaired");
    assert_eq!(
        git(&fx.host, &["remote", "get-url", "--all", "origin"]),
        format!("{expected}\n{expected}")
    );
    assert_eq!(git(&fx.host, &["remote", "get-url", "--push", "origin"]), "/push-mirror");
}

#[test]
fn origin_repair_uses_the_registered_default_even_when_the_old_branch_exists() {
    let fx = loom_fixture();
    git(
        &fx.base(),
        &[
            "clone",
            "--bare",
            fx.origin.to_str().unwrap(),
            "registered.git",
        ],
    );
    let registered = fx.base().join("registered.git");
    let tip = fx.push("trunk.txt", "registered default\n");
    git(
        &fx.seed,
        &[
            "push",
            registered.to_str().unwrap(),
            "HEAD:refs/heads/trunk",
        ],
    );
    git(&registered, &["symbolic-ref", "HEAD", "refs/heads/trunk"]);
    let knobs = Knobs {
        expected_origin: Some(registered.to_str().unwrap().to_owned()),
        ..Knobs::default()
    };

    let found = pass_at(&fx, &knobs, &mut Memory::default(), much_later());
    assert_eq!(only(&found).branch.as_deref(), Some("trunk"), "{found:?}");
    assert_eq!(
        git(&fx.host, &["symbolic-ref", "refs/remotes/origin/HEAD"]),
        "refs/remotes/origin/trunk"
    );
    assert_eq!(git(&fx.host, &["symbolic-ref", "--short", "HEAD"]), "trunk");
    assert_eq!(fx.head(), tip);
    assert!(!fx.host.join(".git/loom-origin-fetch-pending").exists());
}

#[test]
fn origin_repair_recreates_a_missing_remote_and_its_default_branch() {
    let fx = loom_fixture();
    git(&fx.host, &["remote", "remove", "origin"]);
    let tip = fx.push("registered.txt", "tip\n");
    let knobs = Knobs {
        expected_origin: Some(fx.origin.to_str().unwrap().to_owned()),
        ..Knobs::default()
    };
    let found = pass(&fx, &knobs);
    assert_eq!(only(&found).state, CheckoutState::FastForwarded, "{found:?}");
    assert_eq!(
        git(&fx.host, &["symbolic-ref", "refs/remotes/origin/HEAD"]),
        "refs/remotes/origin/main"
    );
    assert_eq!(fx.head(), tip);
    assert!(!fx.host.join(".git/loom-origin-fetch-pending").exists());
}

#[test]
fn origin_repair_waits_for_a_usable_advertised_default_before_clearing_the_marker() {
    let fx = loom_fixture();
    let before = fx.head();
    let tip = fx.push("registered.txt", "tip\n");
    git(&fx.origin, &["branch", "release+temp", &tip]);
    git(&fx.origin, &["symbolic-ref", "HEAD", "refs/heads/release+temp"]);
    git(&fx.host, &["remote", "set-url", "origin", "/ingress-origin"]);
    let knobs = Knobs {
        expected_origin: Some(fx.origin.to_str().unwrap().to_owned()),
        ..Knobs::default()
    };
    let marker = fx.host.join(".git/loom-origin-fetch-pending");
    let held = pass(&fx, &knobs);
    assert_eq!(only(&held).state, CheckoutState::FetchFailed, "{held:?}");
    assert_eq!(held.fetches, 0);
    assert_eq!(fx.head(), before);
    assert!(marker.exists());

    git(&fx.origin, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    let retried = pass(&fx, &knobs);
    assert_eq!(only(&retried).state, CheckoutState::FastForwarded, "{retried:?}");
    assert_eq!(fx.head(), tip);
    assert!(!marker.exists());
}

#[test]
fn origin_repair_restores_a_missing_url_without_reconfiguring_the_remote() {
    let fx = loom_fixture();
    let expected = fx.origin.to_str().unwrap();
    let fetch = "+refs/heads/main:refs/remotes/origin/main";
    git(&fx.host, &["config", "remote.origin.fetch", fetch]);
    git(&fx.host, &["config", "remote.origin.pushurl", "/push-mirror"]);
    git(&fx.host, &["config", "--unset-all", "remote.origin.url"]);
    let tip = fx.push("registered.txt", "tip\n");
    let found = pass(
        &fx,
        &Knobs {
            expected_origin: Some(expected.to_owned()),
            ..Knobs::default()
        },
    );
    assert_eq!(only(&found).state, CheckoutState::FastForwarded, "{found:?}");
    assert_eq!(git(&fx.host, &["remote", "get-url", "origin"]), expected);
    assert_eq!(git(&fx.host, &["config", "--get-all", "remote.origin.fetch"]), fetch);
    assert_eq!(git(&fx.host, &["remote", "get-url", "--push", "origin"]), "/push-mirror");
    assert_eq!(fx.head(), tip);
}

#[test]
fn an_instead_of_rewrite_that_still_fetches_elsewhere_holds_the_checkout() {
    let fx = loom_fixture();
    let expected = fx.origin.to_str().unwrap();
    git(&fx.host, &["config", "url./other-origin.insteadOf", expected]);
    let before = fx.head();
    let found = pass(
        &fx,
        &Knobs {
            expected_origin: Some(expected.to_owned()),
            ..Knobs::default()
        },
    );
    assert_eq!(only(&found).state, CheckoutState::FetchFailed);
    only_repair(&found, "repair-failed");
    assert!(!kinds(&found).contains(&"origin-repaired"));
    assert_eq!(found.fetches, 0);
    assert_eq!(fx.head(), before);
}

#[test]
fn a_drifted_origin_url_is_left_alone_when_writes_are_disabled_or_held() {
    let fx = loom_fixture();
    let real_origin = git(&fx.host, &["config", "--local", "--get", "remote.origin.url"]);
    git(&fx.host, &["remote", "set-url", "origin", "/ingress-origin"]);

    for knobs in [
        Knobs {
            write: false,
            network: false,
            expected_origin: Some(real_origin.clone()),
            ..Knobs::default()
        },
        Knobs {
            held: Some("paused"),
            network: false,
            expected_origin: Some(real_origin.clone()),
            ..Knobs::default()
        },
    ] {
        let found = pass_at(&fx, &knobs, &mut Memory::default(), Utc::now());
        assert!(!kinds(&found).contains(&"origin-repaired"), "{:?}", kinds(&found));
        assert_eq!(
            git(&fx.host, &["config", "--local", "--get", "remote.origin.url"]),
            "/ingress-origin"
        );
        assert!(
            found
                .self_heal_left
                .iter()
                .any(|w| w.contains("origin URL mismatch left alone")),
            "{:?}",
            found.self_heal_left
        );
    }
}

#[test]
fn origin_matching_accepts_ssh_and_https_for_the_same_repo_and_rejects_container_paths() {
    use super::super::canonical_origin_url;
    use super::super::self_heal::origin::origin_matches;

    assert_eq!(
        canonical_origin_url("git@github.com:2AMLogic/2am.git").as_deref(),
        Some("https://github.com/2AMLogic/2am.git")
    );
    assert_eq!(
        canonical_origin_url("https://github.com/2AMLogic/2am").as_deref(),
        Some("https://github.com/2AMLogic/2am.git")
    );
    assert_eq!(canonical_origin_url("/ingress-origin"), None);
    assert_eq!(canonical_origin_url("file:///tmp/repo.git"), None);

    let expected = "https://github.com/2AMLogic/2am.git";
    assert!(origin_matches("git@github.com:2AMLogic/2am.git", expected));
    assert!(origin_matches("https://github.com/2amlogic/2am", expected));
    assert!(origin_matches("ssh://git@github.com/2AMLogic/2am.git", expected));
    assert!(!origin_matches(
        "https://forge.invalid:8443/acme/app",
        "https://forge.invalid:9443/acme/app"
    ));
    assert!(origin_matches(
        "https://forge.invalid:443/acme/app",
        "https://forge.invalid/acme/app"
    ));
    assert!(!origin_matches("/ingress-origin", expected));
    assert!(!origin_matches("https://github.com/2AMLogic/other.git", expected));
    assert!(!origin_matches("https://gitlab.example.com/2AMLogic/2am.git", expected));
}
