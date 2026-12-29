use super::*;
use crate::role_tool_policy::command_match::{
    check_gh_pr_merge, command_hits, disk_wide_find, merge_aims, GhPrMergeCheck,
};

const HOME: &str = "/home/u";
const CWD: &str = "/home/u/proj";

/// The aims, without the directory a `--repo` aim carries: it has its own
/// test, and a payload's two views differ in it.
fn aims(command: &str) -> Vec<MergeAim> {
    merge_aims(command, Some(HOME), Path::new(CWD))
        .into_iter()
        .map(|aim| match aim {
            MergeAim::Repo(nwo, _) => MergeAim::Repo(nwo, None),
            other => other,
        })
        .collect()
}

fn dir(path: &str) -> MergeAim {
    MergeAim::Dir(PathBuf::from(path))
}

fn repo(nwo: &str) -> MergeAim {
    MergeAim::Repo(nwo.into(), None)
}

#[test]
fn a_repo_flag_aim_keeps_the_directory_the_merge_runs_in() {
    for command in [
        "cd '/else where' && gh pr merge 1 -R o/r",
        "cd '/else where' && gh pr merge 1 --repo=o/r",
    ] {
        assert_eq!(
            merge_aims(command, Some(HOME), Path::new(CWD)),
            [MergeAim::Repo(
                "o/r".into(),
                Some(PathBuf::from("/else where"))
            )],
            "{command:?}"
        );
    }
}

/// Every merge in `command` is aimed at `expected`, and there is at least
/// one. A merge inside a wrapper's payload is often seen twice — once through
/// the wrapper's own arguments and once by the generated-text scan — so the
/// count is not what these pin; the aims must all agree.
fn all_aimed_at(command: &str, expected: MergeAim) {
    let found = aims(command);
    assert!(!found.is_empty(), "{command:?}: a live merge must have an aim");
    assert!(
        found.iter().all(|a| *a == expected),
        "{command:?}: {found:?}, all expected {expected:?}"
    );
}

#[test]
fn a_repo_flag_aims_the_merge_at_its_literal_value() {
    for command in [
        "gh pr merge 1 --repo o/r",
        "gh pr merge 1 -R o/r",
        "gh pr merge 1 --repo=o/r",
        "gh pr merge 1 -Ro/r",
        "gh pr merge 1 -R=o/r",
        "gh -R o/r pr merge 1",
        "gh --repo o/r pr merge 1",
        "gh pr merge 1 --squash --delete-branch -R o/r",
        "sudo gh pr merge 1 --repo o/r",
        "bash -c 'gh pr merge 1 --repo o/r'",
        "echo $(gh pr merge 1 --repo o/r)",
        "echo 'gh pr merge 1 --repo o/r' | bash",
        "cd /elsewhere && gh pr merge 1 -R o/r",
    ] {
        all_aimed_at(command, repo("o/r"));
    }
    // A host prefix is kept as written; resolving it is not the lexer's.
    assert_eq!(aims("gh pr merge 1 -R github.example/o/r"), [repo("github.example/o/r")]);
    // The last one wins, as in gh.
    assert_eq!(aims("gh pr merge 1 --repo a/b --repo c/d"), [repo("c/d")]);
}

#[test]
fn a_repo_flag_that_is_not_a_literal_word_leaves_the_aim_unknown() {
    // A `--repo` overrides the directory, so a value the shell builds is
    // unknown even where the directory is known.
    for command in [
        "gh pr merge 1 --repo \"$R\"",
        "gh pr merge 1 -R $OWNER/$REPO",
        "gh pr merge 1 --repo ${R}",
        "gh pr merge 1 --repo $(repo_name)",
        "gh pr merge 1 --repo `repo_name`",
        "gh pr merge 1 --repo \"o/r$(echo x)\"",
        "gh pr merge 1 --repo pre-$(echo x)/post",
        "gh pr merge 1 --repo $(echo)o/r",
        "gh pr merge 1 --repo=o/`echo r`",
        "gh pr merge 1 -R $(echo)o/r",
        "gh pr merge 1 --repo o/*",
        "gh pr merge 1 --repo",
        "cd /elsewhere && gh pr merge 1 --repo \"$R\"",
        "bash -c 'gh pr merge 1 --repo \"$R\"'",
    ] {
        all_aimed_at(command, MergeAim::Unknown);
    }
}

#[test]
fn without_a_repo_flag_the_merge_is_aimed_at_its_directory() {
    assert_eq!(aims("gh pr merge 1"), [dir(CWD)]);
    assert_eq!(aims("gh pr merge 1 --squash"), [dir(CWD)]);
    // Wrappers start where the command does.
    for command in [
        "sudo -u bob gh pr merge 1",
        "env GH_TOKEN=x gh pr merge 1",
        "timeout 100 gh pr merge 1",
        "echo y | gh pr merge 1",
    ] {
        assert_eq!(aims(command), [dir(CWD)], "{command:?}");
    }
    assert_eq!(aims("cd /other && sudo gh pr merge 1"), [dir("/other")]);
}

#[test]
fn a_literal_shell_payload_is_seen_twice_and_the_views_must_agree() {
    // A literal `-c`/`eval` payload is analyzed through the wrapper's own
    // arguments, which know its directory, and again by the generated-text
    // scan, which exists for `bash -c "$q"` and knows no position. It is one
    // merge: with an absolute `cd` the two agree, and the guard can speak; a
    // relative `cd` or none leaves one view unknown, and the guard keeps its
    // usual denial rather than name a directory one view cannot confirm.
    all_aimed_at("bash -c 'cd /other && gh pr merge 1'", dir("/other"));
    all_aimed_at("eval 'cd /other && gh pr merge 1'", dir("/other"));
    for (command, known) in [
        ("bash -c 'gh pr merge 1'", dir(CWD)),
        ("eval 'gh pr merge 1'", dir(CWD)),
        ("cd /other && bash -c 'gh pr merge 1'", dir("/other")),
        ("bash -c 'cd ./other && gh pr merge 1'", dir("/home/u/proj/other")),
    ] {
        let found = aims(command);
        assert_eq!(found, [known.clone(), MergeAim::Unknown], "{command:?}");
    }
}

#[test]
fn a_literal_cd_is_followed() {
    for (command, expected) in [
        ("cd /other && gh pr merge 1", "/other"),
        ("cd /other; gh pr merge 1", "/other"),
        ("cd /other\ngh pr merge 1", "/other"),
        ("cd /other 2>/dev/null && gh pr merge 1", "/other"),
        ("[[ -d /other ]] && cd /other && gh pr merge 1", "/other"),
        // `gh` runs only where the `cd` failed, so where it started.
        ("cd /other || gh pr merge 1", CWD),
        ("true && cd /other || gh pr merge 1", CWD),
        ("cd ../other && gh pr merge 1", "/home/u/other"),
        ("cd . && gh pr merge 1", CWD),
        ("cd ./sub/.. && gh pr merge 1", CWD),
        ("cd ~ && gh pr merge 1", HOME),
        ("cd ~/other && gh pr merge 1", "/home/u/other"),
        ("cd \"$HOME/other\" && gh pr merge 1", "/home/u/other"),
        ("cd -- /other && gh pr merge 1", "/other"),
        ("cd -P /other && gh pr merge 1", "/other"),
        ("CDPATH= cd /other && gh pr merge 1", "/other"),
        ("{ cd /other; }; gh pr merge 1", "/other"),
        ("cd /other 2>&1; gh pr merge 1", "/other"),
        ("cd /other &>/dev/null; gh pr merge 1", "/other"),
        ("cd /other &>>/dev/null; gh pr merge 1", "/other"),
        ("cd /other >/dev/null 2>&1; gh pr merge 1", "/other"),
        ("command cd /other && gh pr merge 1", "/other"),
        ("builtin cd /other && gh pr merge 1", "/other"),
        ("cd /a && cd /b && gh pr merge 1", "/b"),
        ("git status && gh pr merge 1", CWD),
        ("cd /other && git status && gh pr merge 1", "/other"),
    ] {
        assert_eq!(aims(command), [dir(expected)], "{command:?}");
    }
    all_aimed_at("bash -c 'cd /other && gh pr merge 1'", dir("/other"));
    // The chain may have stopped at either `cd`.
    assert_eq!(aims("cd /a && cd /b || gh pr merge 1"), [MergeAim::Unknown]);
}

#[test]
fn a_cd_the_walk_cannot_read_leaves_the_aim_unknown() {
    for command in [
        "cd \"$DIR\" && gh pr merge 1",
        "cd $DIR && gh pr merge 1",
        "cd \"$(repo_dir)\" && gh pr merge 1",
        "cd $(repo_dir) && gh pr merge 1",
        "cd /other/$(name) && gh pr merge 1",
        "cd `repo_dir` && gh pr merge 1",
        "cd ~/../$X && gh pr merge 1",
        "cd - && gh pr merge 1",
        "cd ~user && gh pr merge 1",
        "cd /o* && gh pr merge 1",
        "pushd /other && gh pr merge 1",
        "popd && gh pr merge 1",
        "eval \"$SCRIPT\" && gh pr merge 1",
        "source ./env.sh && gh pr merge 1",
        ". ./env.sh && gh pr merge 1",
        "$RUN && gh pr merge 1",
        "cd /other && $RUN && gh pr merge 1",
    ] {
        assert_eq!(aims(command), [MergeAim::Unknown], "{command:?}");
    }
    // Without a home directory, `cd` alone and `~` cannot be placed.
    for command in ["cd && gh pr merge 1", "cd ~ && gh pr merge 1"] {
        assert_eq!(merge_aims(command, None, Path::new(CWD)), [MergeAim::Unknown], "{command:?}");
    }
    assert_eq!(merge_aims("cd && gh pr merge 1", Some(HOME), Path::new(CWD)), [dir(HOME)]);
}

#[test]
fn a_cd_the_shell_may_skip_is_not_followed() {
    // Joined by `&&`/`||` to an earlier segment, or under control flow, a
    // `cd` may not run; a later merge then runs where it was before.
    for command in [
        "make && cd /other; gh pr merge 1",
        "cd /other || cd /fallback; gh pr merge 1",
        "a || cd /other && gh pr merge 1",
        "echo hi | grep x || cd /other; gh pr merge 1",
        "if true; then cd /other; fi; gh pr merge 1",
        "while false; do cd /other; done; gh pr merge 1",
        "for d in /other; do cd \"$d\"; done; gh pr merge 1",
        "case x in x) cd /other;; esac; gh pr merge 1",
        "cd /a; if true; then cd /b; fi; gh pr merge 1",
    ] {
        assert_eq!(aims(command), [MergeAim::Unknown], "{command:?}");
    }
    // A function body is defined, not run: its `cd` changes nothing. The
    // `function` form is exact; `name() { …; }` is only known to be one.
    assert_eq!(aims("function f { cd /other; }; gh pr merge 1"), [dir(CWD)]);
    assert_eq!(aims("f() { cd /other; }; gh pr merge 1"), [MergeAim::Unknown]);
    // The chain ended well (`cd` into a readable directory does not fail), so
    // its last `cd` is where the next command runs; the merge before the
    // uncertain part was where the chain had surely got to.
    assert_eq!(aims("cd /a; cd /b || true; gh pr merge 1"), [dir("/b")]);
    assert_eq!(
        aims("cd /other && make; gh pr merge 1 || cd /fallback; gh pr merge 2"),
        [dir("/other"), MergeAim::Unknown]
    );
    // The first `cd` of a chain surely runs, and a merge on its `&&` side
    // runs only after it did.
    assert_eq!(aims("cd /other && gh pr merge 1"), [dir("/other")]);
    assert_eq!(aims("cd /other && make; gh pr merge 1"), [dir("/other")]);
    assert_eq!(aims("cd /other && ( gh pr merge 1 )"), [dir("/other")]);
    assert_eq!(aims("cd /other && cd ./sub && gh pr merge 1"), [dir("/other/sub")]);
    // `CDPATH` may send a bare name elsewhere.
    assert_eq!(aims("cd /other && cd sub && gh pr merge 1"), [MergeAim::Unknown]);
    assert_eq!(aims("cd /other && make; gh pr merge 1"), [dir("/other")]);
    assert_eq!(aims("cd /other || true; gh pr merge 1"), [dir("/other")]);
    assert_eq!(aims("cd /other && gh pr merge 1 || echo failed"), [dir("/other")]);
    // A backgrounded `cd` changes nothing outside its subshell.
    assert_eq!(aims("cd /other & gh pr merge 1"), [dir(CWD)]);
    assert_eq!(aims("cd /other >/dev/null & gh pr merge 1"), [dir(CWD)]);
    assert_eq!(aims("cd /other &"), []);
    // An untrusted `cd` in a subshell is not the outer directory's problem.
    assert_eq!(aims("( make && cd /other ); gh pr merge 1"), [dir(CWD)]);
    // A later unconditional absolute `cd` is exact again.
    assert_eq!(aims("make && cd /a; cd /b && gh pr merge 1"), [dir("/b")]);
}

#[test]
fn a_cd_in_a_pipeline_or_a_closed_subshell_does_not_carry_over() {
    // Each stage of a pipeline runs in a subshell.
    for command in [
        "cd /other | cat; gh pr merge 1",
        "echo hi | cd /other; gh pr merge 1",
    ] {
        assert_eq!(aims(command), [dir(CWD)], "{command:?}");
    }
    // A subshell's cd ends with the subshell.
    assert_eq!(aims("( cd /other ); gh pr merge 1"), [dir(CWD)]);
    assert_eq!(aims("( cd /other && make ); gh pr merge 1"), [dir(CWD)]);
    assert_eq!(aims("( cd /other && make ) && gh pr merge 1"), [dir(CWD)]);
    assert_eq!(aims("( cd /other && gh pr merge 1 )"), [dir("/other")]);
    assert_eq!(aims("( cd /other && gh pr merge 1 ); gh pr merge 2"), [dir("/other"), dir(CWD)]);
    // A `cd` in a `$( )` runs in a subshell too, and the body has no position.
    assert_eq!(aims("$(cd /other && make); gh pr merge 1"), [dir(CWD)]);
}

#[test]
fn text_without_a_position_or_run_elsewhere_has_an_unknown_aim() {
    for command in [
        // Assembled or substituted text: where it runs is not recorded.
        "echo $(gh pr merge 1)",
        "echo `gh pr merge 1`",
        "echo 'gh pr merge 1' | bash",
        "eval \"$(echo 'gh pr merge 1')\"",
        "bash <<'EOF'\ngh pr merge 1\nEOF",
        "X='gh pr merge 1'; $X",
        "cd /other && echo 'gh pr merge 1' | bash",
        // Run in another directory by its wrapper.
        "env -C /other gh pr merge 1",
        "env --chdir=/other gh pr merge 1",
        "find . -execdir gh pr merge 1 \\;",
        "find . -okdir gh pr merge 1 \\;",
        "su bob -c 'gh pr merge 1'",
        "tmux new-session 'gh pr merge 1'",
    ] {
        all_aimed_at(command, MergeAim::Unknown);
    }
    // `-exec` keeps the directory, and so does `runuser`.
    assert_eq!(aims("find . -exec gh pr merge 1 \\;"), [dir(CWD)]);
    assert_eq!(aims("runuser -u bob -- gh pr merge 1"), [dir(CWD)]);
}

#[test]
fn every_merge_is_listed_in_source_order() {
    assert_eq!(
        aims("gh pr merge 1 --repo o/r; cd /other && gh pr merge 2; gh pr merge 3"),
        [repo("o/r"), dir("/other"), dir("/other")]
    );
    assert_eq!(
        aims("cd \"$D\" && gh pr merge 1; gh pr merge 2 --repo o/r"),
        [MergeAim::Unknown, repo("o/r")]
    );
    assert_eq!(aims("cd /a && gh pr merge 1; cd /b; gh pr merge 2"), [dir("/a"), dir("/b")]);
}

#[test]
fn a_command_with_no_merge_has_no_aims() {
    for command in [
        "ls -la",
        "cd /other && ls",
        "echo 'gh pr merge 1'",
        "gh pr view 1",
        "gh pr list --search 'merge'",
        "git commit -m \"$(cat <<'EOF'\nfix: document gh pr merge redirect\nEOF\n)\"",
    ] {
        assert!(aims(command).is_empty(), "{command:?}");
        assert_eq!(check_gh_pr_merge(command), GhPrMergeCheck::Clean, "{command:?}");
    }
}

#[test]
fn every_detected_merge_has_an_aim_and_no_other_hit_has() {
    // The two verbs share one walk: the redirect fires exactly when there is
    // at least one aim, whatever it is.
    for command in [
        "gh pr merge 1",
        "cd /other && gh pr merge 1",
        "gh pr merge 1 --repo o/r",
        "gh pr merge 1 --repo \"$R\"",
        "echo 'gh pr merge 1' | bash",
        "bash -c 'gh pr merge 1'",
        "ls -la",
        "echo 'gh pr merge 1'",
    ] {
        let detected = check_gh_pr_merge(command) == GhPrMergeCheck::MergeDetected;
        assert_eq!(detected, !aims(command).is_empty(), "{command:?}");
    }
}

#[test]
fn an_aimed_merge_is_still_a_merge_and_outranks_budget_exhaustion() {
    // A merge found before the budget runs out keeps the redirect whichever
    // way it was aimed: the aim rides on the evidence, not beside it.
    let items: Vec<String> = (0..20_500).map(|n| format!("w{n}")).collect();
    let loop_ = format!("for q in {}; do eval \"$q\"; done", items.join(" "));
    for command in [
        format!("gh -R o/r pr merge 12; {loop_}"),
        format!("cd /other && gh pr merge 12; {loop_}"),
    ] {
        assert_eq!(check_gh_pr_merge(&command), GhPrMergeCheck::MergeDetected, "{command:?}");
    }
    assert_eq!(check_gh_pr_merge(&loop_), GhPrMergeCheck::BudgetExhausted);
    // What was not read may hold a merge aimed anywhere: the exhaustion is
    // an unknown aim, even beside a known merge.
    all_aimed_at(&loop_, MergeAim::Unknown);
    let mixed = format!("gh pr merge 1 -R o/r; {loop_}");
    let found = aims(&mixed);
    assert!(found.contains(&repo("o/r")) && found.contains(&MergeAim::Unknown));
}

#[test]
fn a_cd_to_a_missing_home_prefix_is_not_taken_for_a_literal() {
    // `~user` is user's home, not a relative path named `~user`.
    assert_eq!(aims("cd ~bob && gh pr merge 1"), [MergeAim::Unknown]);
    // `$HOMEWORK` is a variable, not `$HOME` + `work`.
    assert_eq!(aims("cd \"$HOMEWORK/x\" && gh pr merge 1"), [MergeAim::Unknown]);
}

#[test]
fn an_inline_gh_repo_assignment_leaves_a_directory_aim_unknown() {
    // `gh` prefers `GH_REPO` over the checkout, so a merge with no `--repo`
    // after such an assignment is not aimed where the walk says; the walk
    // does not follow variables, so it says nothing.
    for command in [
        "GH_REPO=x/y gh pr merge 1",
        "export GH_REPO=x/y; gh pr merge 1",
        "env GH_REPO=x/y gh pr merge 1",
        "cd /other && GH_REPO=x/y gh pr merge 1",
        "GH_REPO=\"$R\" bash -c 'gh pr merge 1'",
    ] {
        all_aimed_at(command, MergeAim::Unknown);
    }
    // A `--repo` still names the target over `GH_REPO`.
    all_aimed_at("GH_REPO=x/y gh pr merge 1 --repo o/r", repo("o/r"));
}

#[test]
fn a_substituted_word_still_parses_for_the_other_rules() {
    // The lexer drops a `$( )` body from a word and the rules read what is
    // left: `$(true)` prints nothing, so these run exactly as they read. The
    // merge aim is told the word was built; nothing else is (#17950).
    for command in [
        "env $(true)-C /other gh pr merge 1",
        "gh $(true)-R o/r pr merge 1",
        "bash $(true)-c 'gh pr merge 1'",
    ] {
        assert_eq!(check_gh_pr_merge(command), GhPrMergeCheck::MergeDetected, "{command:?}");
    }
    for command in [
        "sudo $(true)-u bob ssh host",
        "env $(true)-S 'ssh host'",
        "watch $(true)-n 1 ssh host",
        "ss$(true)h host",
    ] {
        assert!(
            command_hits(command, Some(HOME))
                .iter()
                .any(|h| h.capability == "remote-shell"),
            "{command:?}"
        );
    }
    assert_eq!(disk_wide_find("find / $(true)-maxdepth 2", Some(HOME)), None);
    assert_eq!(
        disk_wide_find("find $(true)~", Some(HOME)),
        None,
        "a substituted home is still not read as the home directory"
    );
    // The aim itself: the option word was built, so where it runs is unknown.
    all_aimed_at("env $(true)-C /other gh pr merge 1", MergeAim::Unknown);
}
