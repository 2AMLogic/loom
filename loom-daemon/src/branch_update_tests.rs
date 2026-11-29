//! Unit tests for [`super`] — the `branch-update strategy` policy (#10771).

use super::*;
use serde_json::json;

fn settings(merge: Option<bool>, squash: Option<bool>, rebase: Option<bool>) -> Probe {
    Probe::Known(MergeSettings {
        allow_merge_commit: merge,
        allow_squash_merge: squash,
        allow_rebase_merge: rebase,
    })
}

fn auto_with(probe: Probe) -> Strategy {
    decide(None, None, || probe).strategy
}

/// The full `auto` matrix over the three forge flags, plus every unknown
/// shape. Rebase only when `allow_rebase_merge` is positively `true`.
#[test]
fn auto_rebases_only_when_the_forge_allows_rebase_merges() {
    let b = [Some(true), Some(false), None];
    for merge in b {
        for squash in b {
            for rebase in b {
                let want = if rebase == Some(true) {
                    Strategy::Rebase
                } else {
                    Strategy::Merge
                };
                assert_eq!(
                    auto_with(settings(merge, squash, rebase)),
                    want,
                    "merge={merge:?} squash={squash:?} rebase={rebase:?}"
                );
            }
        }
    }
}

/// The live #10771 repositories: merge-commit only.
#[test]
fn a_merge_commit_only_repo_merges() {
    let d = decide(None, None, || settings(Some(true), Some(false), Some(false)));
    assert_eq!(d.strategy, Strategy::Merge);
    assert!(d.reason.contains("allow_rebase_merge=false"), "{}", d.reason);
}

#[test]
fn unknown_settings_fail_toward_merge() {
    let d = decide(None, None, || Probe::Unknown("HTTP 403".to_string()));
    assert_eq!(d.strategy, Strategy::Merge);
    assert!(d.reason.contains("HTTP 403") && d.reason.contains("failing toward merge"));
    let hidden = decide(None, None, || settings(None, None, None));
    assert_eq!(hidden.strategy, Strategy::Merge);
    assert!(hidden.reason.contains("not visible"));
}

#[test]
fn env_beats_config_beats_forge() {
    let cfg = json!("rebase");
    let never = || -> Probe { panic!("an explicit override must not probe the forge") };
    assert_eq!(decide(Some("merge"), Some(&cfg), never).strategy, Strategy::Merge);
    assert_eq!(decide(None, Some(&cfg), never).strategy, Strategy::Rebase);
    let cfg_merge = json!("merge");
    let d = decide(None, Some(&cfg_merge), never);
    assert_eq!(d.strategy, Strategy::Merge);
    assert_eq!(d.reason, format!("{CONFIG_KEY}=merge"));
    // Overrides beat the forge in both directions.
    assert_eq!(
        decide(Some("rebase"), None, never).strategy,
        Strategy::Rebase,
        "an operator may opt a rebase-barred repo into rebase explicitly"
    );
}

#[test]
fn auto_override_and_empty_env_defer_to_the_forge() {
    let cfg = json!("auto");
    assert_eq!(
        decide(None, Some(&cfg), || settings(None, None, Some(true))).strategy,
        Strategy::Rebase
    );
    assert_eq!(
        decide(Some("AUTO"), Some(&json!("merge")), || settings(None, None, Some(true))).strategy,
        Strategy::Rebase,
        "an explicit env auto wins over a config value"
    );
    assert_eq!(
        decide(Some("  "), Some(&json!("rebase")), || unreachable!()).strategy,
        Strategy::Rebase,
        "an empty env var is unset, so the config answers"
    );
    assert_eq!(
        decide(None, Some(&Value::Null), || settings(None, None, Some(false))).strategy,
        Strategy::Merge
    );
}

#[test]
fn an_unreadable_override_fails_toward_merge_without_probing() {
    let never = || -> Probe { panic!("must not probe") };
    let d = decide(Some("squash"), None, never);
    assert_eq!(d.strategy, Strategy::Merge);
    assert!(d.reason.contains("'squash'"), "{}", d.reason);
    assert_eq!(decide(None, Some(&json!("Rebase!")), never).strategy, Strategy::Merge);
    assert_eq!(decide(None, Some(&json!(true)), never).strategy, Strategy::Merge);
    // Case and whitespace are tolerated for the three real words.
    assert_eq!(decide(Some(" Rebase "), None, never).strategy, Strategy::Rebase);
}

#[test]
fn the_cache_is_per_repo_and_expires() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let path = tmp.path().join(CACHE_FILE);
    let s = MergeSettings {
        allow_merge_commit: Some(true),
        allow_squash_merge: Some(false),
        allow_rebase_merge: Some(false),
    };
    assert_eq!(read_cache(&path, "o/r", 1000, CACHE_TTL), None, "no file yet");
    write_cache(&path, "o/r", 1000, s);
    assert_eq!(read_cache(&path, "o/r", 1000 + 10, CACHE_TTL), Some(s));
    assert_eq!(read_cache(&path, "o/other", 1010, CACHE_TTL), None, "keyed by repo");
    let ttl = CACHE_TTL.as_secs();
    assert_eq!(read_cache(&path, "o/r", 1000 + ttl, CACHE_TTL), None, "expired");
    assert_eq!(read_cache(&path, "o/r", 999, CACHE_TTL), None, "from the future");
    std::fs::write(&path, "not json").expect("write");
    assert_eq!(read_cache(&path, "o/r", 1000, CACHE_TTL), None, "corrupt = miss");
}

#[test]
fn settings_decode_from_a_repos_response() {
    let body = r#"{"id":1,"allow_merge_commit":true,"allow_rebase_merge":false}"#;
    let s: MergeSettings = serde_json::from_str(body).expect("decode");
    assert_eq!(s.allow_merge_commit, Some(true));
    assert_eq!(s.allow_rebase_merge, Some(false));
    assert_eq!(s.allow_squash_merge, None, "an absent flag is unknown, not false");
}

// ---------------------------------------------------------------------------
// apply
// ---------------------------------------------------------------------------

/// Run git in `dir`; the trimmed stdout, or the stderr in the panic.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = crate::git_utils::git_run(dir, args).expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A bare `origin` holding `main`, and `work`, a clone of it on `feature/x`
/// one commit ahead of the `main` it was cut from. Returns (tmp, origin, work,
/// the `main` commit the branch was cut from — the PR's recorded base).
fn apply_fixture() -> (tempfile::TempDir, PathBuf, PathBuf, String) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let origin = tmp.path().join("origin.git");
    git(
        tmp.path(),
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            origin.to_str().unwrap(),
        ],
    );
    let agent = tmp.path().join("agent");
    git(
        tmp.path(),
        &[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            agent.to_str().unwrap(),
        ],
    );
    git(&agent, &["config", "user.name", "t"]);
    git(&agent, &["config", "user.email", "t@t"]);
    std::fs::write(agent.join("a.txt"), "base\n").expect("write");
    git(&agent, &["add", "a.txt"]);
    git(&agent, &["commit", "-q", "-m", "base"]);
    git(&agent, &["push", "-q", "origin", "main"]);
    let recorded = git(&agent, &["rev-parse", "HEAD"]);

    let work = tmp.path().join("work");
    git(
        tmp.path(),
        &[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            work.to_str().unwrap(),
        ],
    );
    git(&work, &["config", "user.name", "t"]);
    git(&work, &["config", "user.email", "t@t"]);
    git(&work, &["checkout", "-q", "-b", "feature/x"]);
    std::fs::write(work.join("f.txt"), "the PR's version\n").expect("write");
    git(&work, &["add", "f.txt"]);
    git(&work, &["commit", "-q", "-m", "feature"]);
    (tmp, origin, work, recorded)
}

/// `main` moves on the origin by one commit that does not touch the PR's
/// file; the new tip.
fn advance_main(tmp: &Path) -> String {
    let agent = tmp.join("agent");
    git(&agent, &["checkout", "-q", "main"]);
    std::fs::write(agent.join("b.txt"), "b\n").expect("write");
    git(&agent, &["add", "b.txt"]);
    git(&agent, &["commit", "-q", "-m", "main moves"]);
    git(&agent, &["push", "-q", "origin", "main"]);
    git(&agent, &["rev-parse", "HEAD"])
}

fn fetched(outcome: &ApplyOutcome) -> &Fetched {
    match outcome {
        ApplyOutcome::Applied { fetched, .. }
        | ApplyOutcome::Conflict { fetched, .. }
        | ApplyOutcome::BaseMoved { fetched } => fetched,
        ApplyOutcome::Failed(why) => panic!("not an outcome with a fetch: {why}"),
    }
}

#[test]
fn apply_merges_the_fetched_tip_then_leaves_an_up_to_date_branch_alone() {
    let (tmp, _origin, work, recorded) = apply_fixture();
    let tip = advance_main(tmp.path());
    let claim = git(&work, &["rev-parse", "HEAD"]);

    let out = apply(
        &work,
        "main",
        &recorded,
        Strategy::Merge,
        Some("Merge origin/main into feature/x (Doctor: update before push)"),
    );
    let ApplyOutcome::Applied {
        update,
        branch,
        head,
        ..
    } = &out
    else {
        panic!("expected Applied, got {out:?}");
    };
    assert_eq!(*update, Update::Merged);
    assert_eq!(*branch, "feature/x");
    assert_eq!(fetched(&out).base_ref, "refs/heads/main");
    assert_eq!(fetched(&out).tip, tip, "the live tip, not the lagging recorded base");
    assert_eq!(*head, git(&work, &["rev-parse", "HEAD"]));
    assert_eq!(git(&work, &["rev-parse", "HEAD^2"]), tip, "the merge took the fetched tip");
    assert_eq!(git(&work, &["rev-parse", "HEAD^1"]), claim, "the PR's commits are kept");
    assert_eq!(
        git(&work, &["log", "-1", "--format=%s"]),
        "Merge origin/main into feature/x (Doctor: update before push)"
    );
    assert_eq!(git(&work, &["status", "--porcelain"]), "", "nothing left to conclude");

    // A resumed run finds the branch current and changes nothing.
    let again = apply(&work, "main", &recorded, Strategy::Merge, Some("again"));
    assert_eq!(
        again,
        ApplyOutcome::Applied {
            fetched: Fetched {
                base_ref: "refs/heads/main".to_string(),
                tip: tip.clone(),
                base_sha: recorded.clone(),
            },
            branch: "feature/x".to_string(),
            head: head.clone(),
            update: Update::AlreadyUpToDate,
        }
    );
    assert_eq!(
        git(&work, &["log", "-1", "--format=%s"]),
        "Merge origin/main into feature/x (Doctor: update before push)",
        "no second merge"
    );
}

#[test]
fn apply_rebases_the_branch_onto_the_fetched_tip_in_rebase_mode() {
    let (tmp, _origin, work, recorded) = apply_fixture();
    let tip = advance_main(tmp.path());

    let out = apply(&work, "main", &recorded, Strategy::Rebase, None);
    assert_eq!(
        out,
        ApplyOutcome::Applied {
            fetched: Fetched {
                base_ref: "refs/heads/main".to_string(),
                tip: tip.clone(),
                base_sha: recorded.clone(),
            },
            branch: "feature/x".to_string(),
            head: git(&work, &["rev-parse", "HEAD"]),
            update: Update::Rebased,
        }
    );
    assert_eq!(git(&work, &["rev-parse", "HEAD~1"]), tip, "the PR's commit sits on the tip");
    assert_eq!(
        git(&work, &["rev-list", "--parents", "-n", "1", "HEAD"])
            .split_whitespace()
            .count(),
        2,
        "no merge commit in rebase mode"
    );
    assert_eq!(std::fs::read_to_string(work.join("f.txt")).expect("read"), "the PR's version\n");
}

/// The guard (#15878, #15885), fail closed: a recorded base the fetched tip
/// does not descend from — here a commit on a side line of the base — ends the
/// run before git is asked to touch the branch.
#[test]
fn apply_refuses_before_touching_the_branch_when_the_recorded_base_is_not_an_ancestor() {
    let (tmp, _origin, work, recorded) = apply_fixture();
    let tip = advance_main(tmp.path());
    let claim = git(&work, &["rev-parse", "HEAD"]);
    git(&work, &["checkout", "-q", "-b", "side", &recorded]);
    std::fs::write(work.join("side.txt"), "side\n").expect("write");
    git(&work, &["add", "side.txt"]);
    git(&work, &["commit", "-q", "-m", "side"]);
    let side = git(&work, &["rev-parse", "HEAD"]);
    git(&work, &["checkout", "-q", "feature/x"]);

    for not_an_ancestor in [&side, "0123456789012345678901234567890123456789"] {
        let out = apply(&work, "main", not_an_ancestor, Strategy::Merge, Some("must not land"));
        assert_eq!(
            out,
            ApplyOutcome::BaseMoved {
                fetched: Fetched {
                    base_ref: "refs/heads/main".to_string(),
                    tip: tip.clone(),
                    base_sha: not_an_ancestor.to_string(),
                },
            }
        );
        assert_eq!(out.exit_code(), EXIT_BASE_MOVED);
        assert_eq!(out.stdout_tip(), None, "a refusal hands back no tip to update onto");
        assert!(out
            .report()
            .join("\n")
            .contains("PR base moved during fetch. Stop and recheck."));
        assert_eq!(git(&work, &["rev-parse", "HEAD"]), claim, "HEAD unchanged");
        assert_eq!(git(&work, &["status", "--porcelain"]), "", "the tree untouched");
        assert!(!work.join(".git").join("MERGE_HEAD").exists(), "no merge was started");
    }
}

/// The inputs are validated before any git runs, so a malformed name or id
/// never reaches `git fetch` — here in a directory that is not a checkout at
/// all, where a fetch would fail with a different message.
#[test]
fn apply_validates_its_inputs_before_running_git() {
    let not_a_checkout = tempfile::tempdir().expect("tempdir");
    let dir = not_a_checkout.path();
    let out = apply(dir, "main", "abc123", Strategy::Merge, None);
    let ApplyOutcome::Failed(why) = &out else {
        panic!("expected Failed, got {out:?}")
    };
    assert!(why.contains("not a full object id"), "{why}");
    assert_eq!(out.exit_code(), EXIT_FAILED);

    let sha = "0123456789012345678901234567890123456789";
    for bad in ["a:b", "a..b", "", "main*"] {
        let out = apply(dir, bad, sha, Strategy::Rebase, None);
        let ApplyOutcome::Failed(why) = &out else {
            panic!("{bad:?}: expected Failed, got {out:?}")
        };
        assert!(why.contains("not a valid branch name"), "{bad:?}: {why}");
        assert_eq!(out.exit_code(), EXIT_FAILED, "{bad:?}");
        assert_eq!(out.stdout_tip(), None, "{bad:?}");
    }
}

#[test]
fn a_full_object_id_is_the_only_accepted_base_sha() {
    for good in [
        "0123456789abcdef0123456789abcdef01234567",
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    ] {
        assert!(is_full_oid(good), "{good}");
    }
    for bad in [
        "",
        "0123456789abcdef01234567",
        "0123456789abcdef0123456789abcdef012345678",
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef01234567",
        "0123456789ABCDEF0123456789ABCDEF01234567",
        "0123456789abcdef0123456789abcdef0123456g",
        "0123456789abcdef0123456789abcdef0123456 ",
        "main",
    ] {
        assert!(!is_full_oid(bad), "{bad:?}");
    }
}

#[test]
fn each_outcome_has_its_own_exit_code_and_only_a_stop_hands_back_the_tip() {
    let f = Fetched {
        base_ref: "refs/heads/main".to_string(),
        tip: "b".to_string(),
        base_sha: "a".to_string(),
    };
    let applied = ApplyOutcome::Applied {
        fetched: f.clone(),
        branch: "feature/x".to_string(),
        head: "h".to_string(),
        update: Update::Merged,
    };
    let conflict = ApplyOutcome::Conflict {
        fetched: f.clone(),
        mode: Strategy::Merge,
    };
    let moved = ApplyOutcome::BaseMoved { fetched: f };
    let failed = ApplyOutcome::Failed("x".to_string());
    let codes = [
        applied.exit_code(),
        conflict.exit_code(),
        moved.exit_code(),
        failed.exit_code(),
    ];
    assert_eq!(codes, [0, EXIT_CONFLICT, EXIT_BASE_MOVED, EXIT_FAILED]);
    let mut distinct = codes.to_vec();
    distinct.sort_unstable();
    distinct.dedup();
    assert_eq!(distinct.len(), 4, "no two outcomes share an exit code: {codes:?}");
    assert_eq!(applied.stdout_tip(), Some("b"), "applied: the tip for the caller");
    assert_eq!(conflict.stdout_tip(), Some("b"), "conflict: the tip to resume onto");
    assert_eq!(moved.stdout_tip(), None, "a refusal prints no tip");
    assert_eq!(failed.stdout_tip(), None, "a failure prints no tip");
}

#[test]
fn a_conflict_report_says_how_to_finish_and_a_refusal_says_stop() {
    let f = Fetched {
        base_ref: "refs/heads/main".to_string(),
        tip: "tip".to_string(),
        base_sha: "base".to_string(),
    };
    let merge = ApplyOutcome::Conflict {
        fetched: f.clone(),
        mode: Strategy::Merge,
    }
    .report()
    .join("\n");
    assert!(
        merge.contains("mid-merge") && merge.contains("`git commit --no-edit`"),
        "{merge}"
    );
    assert!(!merge.contains("rebase --continue"), "{merge}");
    let rebase = ApplyOutcome::Conflict {
        fetched: f.clone(),
        mode: Strategy::Rebase,
    }
    .report()
    .join("\n");
    assert!(
        rebase.contains("mid-rebase") && rebase.contains("`git rebase --continue`"),
        "{rebase}"
    );
    let moved = ApplyOutcome::BaseMoved { fetched: f }.report().join("\n");
    assert!(moved.contains("PR base moved during fetch. Stop and recheck."), "{moved}");
    assert!(
        moved.contains("base") && moved.contains("tip") && moved.contains("nothing was touched"),
        "{moved}"
    );
    for line in [merge, rebase, moved] {
        for l in line.lines() {
            assert!(l.starts_with("branch-update: "), "every report line is namespaced: {l}");
        }
    }
}
