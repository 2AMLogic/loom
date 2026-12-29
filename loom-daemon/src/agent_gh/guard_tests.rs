#![allow(clippy::unwrap_used)]

use std::collections::HashMap;

use super::*;

fn argv(s: &str) -> Vec<String> {
    if s.is_empty() {
        Vec::new()
    } else {
        s.split_whitespace().map(str::to_string).collect()
    }
}

fn active(pairs: &[(&str, &str)]) -> bool {
    let map: HashMap<&str, &str> = pairs.iter().copied().collect();
    is_active_with(|k| map.get(k).map(|v| (*v).to_string()))
}

#[test]
fn guard_activation_respects_agent_context_and_exemptions() {
    // Non-agent operator shell: inactive by default.
    assert!(!active(&[]));
    assert!(!active(&[("LOOM_ROLE", ""), ("LOOM_SWEEP_ID", "   ")]));

    // Active when LOOM_ROLE, LOOM_SWEEP_ID, or LOOM_GH_GUARD=1 is set.
    assert!(active(&[("LOOM_ROLE", "builder")]));
    assert!(active(&[("LOOM_SWEEP_ID", "sweep-42")]));
    assert!(active(&[("LOOM_GH_GUARD", "1")]));

    // LOOM_GH_GUARD=0 in a subshell must NOT disable the guard inside an agent session.
    assert!(active(&[("LOOM_ROLE", "builder"), ("LOOM_GH_GUARD", "0")]));
    assert!(active(&[("LOOM_SWEEP_ID", "sweep-42"), ("LOOM_GH_GUARD", "0")]));

    // Exemptions: operator break-glass, daemon facade booked child, sanctioned script.
    assert!(!active(&[("LOOM_ROLE", "builder"), ("LOOM_GH_UNSAFE", "1")]));
    assert!(!active(&[("LOOM_ROLE", "builder"), ("LOOM_GH_BOOKED", "1")]));
    assert!(!active(&[("LOOM_ROLE", "builder"), ("LOOM_GH_SANCTIONED_SCRIPT", "1"),]));
    assert!(!active(&[
        ("LOOM_SWEEP_ID", "sweep-1"),
        ("LOOM_GH_GUARD", "1"),
        ("LOOM_GH_UNSAFE", "1"),
    ]));
}

#[test]
fn blocks_auth_token_and_auth_status_show_token() {
    for a in [
        "auth token",
        "auth token -h github.com",
        "auth token --hostname github.com -u bot",
        "auth -h github.com token",
        "--hostname github.com auth token",
        "-R acme/repo auth token",
    ] {
        assert_eq!(check(&argv(a)), Some(Blocked::AuthToken), "{a}");
    }

    for a in [
        "auth status --show-token",
        "auth status --show-token=true",
        "auth status --show-token=1",
        "auth status -t",
        "auth status -at",
        "auth status -ta",
        "auth status -h github.com -t",
        "auth status --json hosts --show-token",
        "-R acme/repo auth status -t",
        "auth --show-token status",
        "auth -t status",
    ] {
        assert_eq!(check(&argv(a)), Some(Blocked::AuthStatusShowToken), "{a}");
    }

    // Plain `gh auth status` (without -t / --show-token) is allowed for every role.
    for a in [
        "auth status",
        "auth status -a",
        "auth status --active",
        "auth status -h town.github.com",
        "auth status -htown.github.com",
        "auth status --hostname github.com",
        "auth status --json hosts --template {{.hosts}}",
        "auth status --show-token=false",
        "auth status -t=false",
        "auth git-credential get",
        "auth token --help",
        "auth status --show-token --help",
    ] {
        assert_eq!(check(&argv(a)), None, "{a}");
    }
}

#[test]
fn blocks_issue_create_pr_create_and_pr_merge() {
    for a in [
        "issue create --title bug --body text",
        "issue new --title bug",
        "-R acme/repo issue create --title bug",
        "issue -R acme/repo create --title bug",
    ] {
        assert_eq!(check(&argv(a)), Some(Blocked::IssueCreate), "{a}");
    }

    for a in [
        "pr create --title feat --body text",
        "pr new --draft --title feat",
        "-R acme/repo pr create --title feat",
        "pr -R acme/repo create -B main --title feat",
    ] {
        assert_eq!(check(&argv(a)), Some(Blocked::PrCreate), "{a}");
    }

    assert_eq!(
        check(&argv("pr merge 42 --merge --delete-branch")),
        Some(Blocked::PrMerge {
            selector: Some("42".to_string()),
        })
    );
    assert_eq!(
        check(&argv("pr merge -m 7")),
        Some(Blocked::PrMerge {
            selector: Some("7".to_string()),
        })
    );
    assert_eq!(
        check(&argv("-R acme/repo pr merge https://github.com/acme/repo/pull/99")),
        Some(Blocked::PrMerge {
            selector: Some("99".to_string()),
        })
    );
    assert_eq!(check(&argv("pr merge")), Some(Blocked::PrMerge { selector: None }));
}

#[test]
fn blocks_pr_view_status_check_rollup_and_preserves_other_json_fields() {
    assert_eq!(
        check(&argv("pr view 42 --json statusCheckRollup -R acme/repo")),
        Some(Blocked::PrViewStatusCheckRollup {
            selector: Some("42".to_string()),
            other_fields: Vec::new(),
        })
    );
    assert_eq!(
        check(&argv("pr view #108 --json=state,statusCheckRollup,labels --jq .state")),
        Some(Blocked::PrViewStatusCheckRollup {
            selector: Some("108".to_string()),
            other_fields: vec!["state".to_string(), "labels".to_string()],
        })
    );

    // Other `pr view` and `issue/pr comment` calls pass through unblocked.
    for a in [
        "pr view 42 --json state,labels,mergeable",
        "pr checks 42",
        "pr checks 42 --json name,state,bucket",
        "issue view 42 --json state,labels",
        "issue edit 42 --body create",
        "pr edit 42 --title merge",
        "issue comment 42 --body hello",
        "pr comment 42 --body <!--loom:judge-note-->",
        "issue create --help",
        "pr create --help",
        "pr merge --help",
        "--version",
        "",
    ] {
        assert_eq!(check(&argv(a)), None, "{a}");
    }
}

#[test]
fn rendered_banners_follow_lake_style_and_name_exact_replacements() {
    let cases: &[(&str, &[&str])] = &[
        (
            "auth token",
            &[
                "BLOCKED: Direct 'gh auth token'",
                "Safe alternative:",
                "loom-daemon forge wait-checks",
                "./.loom/scripts/create-issue.sh",
                "LOOM_GH_UNSAFE=1 gh auth token",
            ],
        ),
        (
            "auth status -t",
            &[
                "BLOCKED: 'gh auth status --show-token'",
                "gh auth status",
                "LOOM_GH_UNSAFE=1 gh auth status -t",
            ],
        ),
        (
            "issue create --title t",
            &[
                "BLOCKED: Direct 'gh issue create'",
                "./.loom/scripts/create-issue.sh --title",
                "LOOM_GH_UNSAFE=1 gh issue create --title t",
            ],
        ),
        (
            "pr create --title t",
            &[
                "BLOCKED: Direct 'gh pr create'",
                "./.loom/scripts/create-pr.sh --title",
                "LOOM_GH_UNSAFE=1 gh pr create --title t",
            ],
        ),
        (
            "pr merge 55 --squash",
            &[
                "BLOCKED: Direct 'gh pr merge'",
                "./.loom/scripts/merge-pr.sh 55",
                "LOOM_GH_UNSAFE=1 gh pr merge 55 --squash",
            ],
        ),
        (
            "pr view 88 --json state,statusCheckRollup",
            &[
                "BLOCKED: 'gh pr view --json statusCheckRollup'",
                "loom-daemon forge wait-checks 88",
                "gh pr checks 88",
                "gh pr view 88 --json state",
                "LOOM_GH_UNSAFE=1 gh pr view 88 --json state,statusCheckRollup",
            ],
        ),
    ];

    for (cmd, expected) in cases {
        let args = argv(cmd);
        let blocked = check(&args).unwrap_or_else(|| panic!("expected {cmd} to be blocked"));
        let plain = blocked.render(&args, false);
        assert!(
            plain.contains(
                "+======================================================================+"
            ),
            "missing lake-style box border in:\n{plain}"
        );
        assert!(!plain.contains("\x1b["), "non-TTY output must not include ANSI codes:\n{plain}");
        for needle in *expected {
            assert!(plain.contains(needle), "{cmd}: missing {needle:?} in:\n{plain}");
        }
        let colored = blocked.render(&args, true);
        assert!(colored.contains("\x1b[0;31m"), "TTY output should carry ANSI color");
    }
}
