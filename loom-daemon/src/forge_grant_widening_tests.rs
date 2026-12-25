#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;

fn wf(text: &str) -> Grants {
    workflow_grants(text).unwrap_or_else(|e| panic!("{e}: {text}"))
}

fn widens(base: &str, head: &str) -> Vec<String> {
    widenings(&wf(base), &wf(head))
}

const JOB: &str = "jobs: {check: {runs-on: x}}\n";

// ---- workflows: the token

#[test]
fn newly_granted_scope_or_read_to_write_widens() {
    let base = format!("permissions: {{contents: read}}\n{JOB}");
    assert_eq!(
        widens(&base, &format!("permissions: {{contents: write}}\n{JOB}")),
        vec!["token:contents: read -> write"]
    );
    assert_eq!(
        widens(&base, &format!("permissions: {{contents: read, issues: write}}\n{JOB}")),
        vec!["token:issues: none -> write"]
    );
    assert_eq!(
        widens(&base, &format!("permissions: write-all\n{JOB}")),
        vec!["token:*: none -> write"]
    );
}

#[test]
fn a_job_level_grant_widens_like_a_workflow_level_one() {
    let base = "permissions: {contents: read}\njobs: {a: {runs-on: x}, b: {runs-on: x}}\n";
    let head = "permissions: {contents: read}\njobs: {a: {runs-on: x}, b: {runs-on: x, permissions: {id-token: write}}}\n";
    assert_eq!(widens(base, head), vec!["token:id-token: none -> write"]);
}

#[test]
fn integers_beyond_64_bits_read_as_their_decimal_text() {
    // One past each end of the 64-bit range, then the ends of the 128-bit one.
    for value in [
        "18446744073709551616",
        "-9223372036854775809",
        "340282366920938463463374607431768211455",
        "-170141183460469231731687303715884105728",
    ] {
        assert!(matches!(parse_yaml(value), Ok(Y::Str(s)) if s == value), "{value}");
        // As a matrix value it leaves the workflow readable and its grants as stated.
        let job =
            format!("jobs: {{check: {{runs-on: x, strategy: {{matrix: {{n: [{value}]}}}}}}}}\n");
        let base = format!("permissions: {{contents: read}}\n{job}");
        assert_eq!(widens(&base, &base), Vec::<String>::new(), "{value}");
        assert_eq!(
            widens(&base, &format!("permissions: {{contents: write}}\n{job}")),
            vec!["token:contents: read -> write"],
            "{value}"
        );
    }
}

#[test]
fn uppercase_radix_prefixed_scalars_read_as_their_text() {
    for value in ["0X10", "0O20", "0B10000", "-0X10"] {
        assert!(matches!(parse_yaml(value), Ok(Y::Str(s)) if s == value), "{value}");
    }
    // `0X10` is a name of its own, so moving a job to it from `16` is a new environment.
    let job =
        |environment: &str| format!("jobs: {{a: {{runs-on: x, environment: {environment}}}}}\n");
    assert_eq!(widens(&job("16"), &job("0X10")), vec!["new environment:0X10"]);
    assert_eq!(widens(&job("0X10"), &job("0X10")), Vec::<String>::new());
    // As matrix keys, two that spell one number are different names; one written twice is not.
    let matrix = |keys: &str| {
        format!("jobs: {{a: {{runs-on: x, strategy: {{matrix: {{sample: [{{{keys}}}]}}}}}}}}\n")
    };
    let distinct = matrix("0X10: hex, 0O20: octal");
    assert_eq!(widens(&distinct, &distinct), Vec::<String>::new());
    assert!(workflow_grants(&matrix("0X10: hex, 0X10: again")).is_err());
}

#[test]
fn dropping_explicit_permissions_for_the_default_widens() {
    let base = format!("permissions: {{contents: read}}\n{JOB}");
    assert_eq!(widens(&base, JOB), vec!["token:*: none -> write"]);
    // A job that drops its own block inherits the workflow's: no change.
    let base = "permissions: {contents: read}\njobs: {a: {permissions: {contents: read}}}\n";
    let head = "permissions: {contents: read}\njobs: {a: {runs-on: x}}\n";
    assert!(widens(base, head).is_empty());
}

#[test]
fn narrowing_equivalent_and_renamed_jobs_do_not_widen() {
    let wide = format!("permissions: write-all\n{JOB}");
    for head in [
        format!("permissions: {{contents: write}}\n{JOB}"),
        format!("permissions: read-all\n{JOB}"),
        format!("permissions: {{}}\n{JOB}"),
    ] {
        assert!(widens(&wide, &head).is_empty(), "{head}");
    }
    // Renaming a job, or splitting it in two with the same grant, changes nothing.
    let base = "jobs: {build: {permissions: {contents: read}}}\n";
    let head =
        "jobs: {compile: {permissions: {contents: read}}, lint: {permissions: {contents: read}}}\n";
    assert!(widens(base, head).is_empty());
    // A mixed diff: one scope narrows, another widens -> still a widening.
    let base = format!("permissions: {{contents: write, issues: read}}\n{JOB}");
    let head = format!("permissions: {{contents: read, issues: write}}\n{JOB}");
    assert_eq!(widens(&base, &head), vec!["token:issues: read -> write"]);
}

/// Decide one modified workflow from its base and head text.
fn decide_workflow(base: &str, head: &str) -> Verdict {
    let list = entries(serde_json::json!([
        {"filename": ".github/workflows/ci.yml", "status": "modified", "patch": "@@\n+x\n"}
    ]));
    let (base, head) = (base.to_string(), head.to_string());
    decide_files(&list, move |_| Ok(base.clone()), move |_| Ok(head.clone()), no_recovery)
}

fn is_unreadable(v: &Verdict) -> bool {
    matches!(v, Verdict::Unreadable(why) if why.contains("default workflow permissions"))
}

#[test]
fn an_inherited_default_token_is_compared_under_both_repository_defaults() {
    // Base on the unknown default, head explicit write: no wider if the default is permissive,
    // a real increase if it is read-only. The answer depends on the default: unreadable.
    let explicit_write = format!("permissions: {{contents: write}}\n{JOB}");
    assert!(is_unreadable(&decide_workflow(JOB, &explicit_write)));
    // Explicit read is no wider under either default.
    let explicit_read = format!("permissions: {{contents: read}}\n{JOB}");
    assert_eq!(decide_workflow(JOB, &explicit_read), Verdict::NoWidening);
    // A scope the restrictive default lacks entirely.
    let issues = format!("permissions: {{issues: read}}\n{JOB}");
    assert!(is_unreadable(&decide_workflow(JOB, &issues)));
    // Dropping an explicit block for the default widens under both: definite.
    let wide = decide_workflow(&explicit_read, JOB);
    assert!(matches!(wide, Verdict::Widening(_)), "{wide:?}");
    // Both sides on the default: unchanged.
    assert_eq!(decide_workflow(JOB, JOB), Verdict::NoWidening);
}

// ---- workflows: credentials beside the token

#[test]
fn new_secret_environment_or_privileged_trigger_widens() {
    let base = "on: push\njobs: {a: {steps: [{run: 'echo ${{ secrets.A }}'}]}}\n";
    let head = "on: [push, pull_request_target]\njobs: {a: {environment: prod, steps: [{run: 'echo ${{ secrets.A }} ${{ secrets[\"B\"] }}'}]}}\n";
    let mut got = widens(base, head);
    got.sort();
    assert_eq!(
        got,
        vec![
            "new environment:prod",
            "new secret:B",
            "new trigger:pull_request_target"
        ]
    );
    let inherit = "jobs: {a: {uses: ./.github/workflows/x.yml, secrets: inherit}}\n";
    assert_eq!(widens("jobs: {a: {uses: ./x.yml}}\n", inherit), vec!["new secret:*inherit"]);
}

#[test]
fn github_token_and_literal_text_are_not_secrets() {
    let head =
        "jobs: {a: {steps: [{name: secrets.sh tests, run: 'gh x ${{ secrets.GITHUB_TOKEN }}'}]}}\n";
    assert!(wf(head).resources.is_empty(), "{:?}", wf(head).resources);
}

#[test]
fn unreadable_workflows_are_errors() {
    for text in [
        "",
        "jobs: [",
        "name: no jobs\n",
        "permissions: unknown\njobs: {a: {}}\n",
        "permissions: null\njobs: {a: {}}\n",
        "permissions: read-all\npermissions: write-all\njobs: {a: {}}\n",
        "jobs: {a: {}}\n---\njobs: {b: {}}\n",
        "jobs: {a: {permissions: {contents: maybe}}}\n",
    ] {
        assert!(workflow_grants(text).is_err(), "{text}");
    }
}

// ---- configuration files

#[test]
fn app_manifest_permissions_compare_by_scope() {
    let base = r#"{"name":"bot","default_permissions":{"contents":"read","issues":"write"}}"#;
    let narrower = r#"{"name":"bot","default_permissions":{"contents":"read"}}"#;
    let wider = r#"{"name":"bot","default_permissions":{"contents":"write","issues":"write"}}"#;
    let b = config_grants(base).unwrap();
    assert!(widenings(&b, &config_grants(narrower).unwrap()).is_empty());
    assert_eq!(
        widenings(&b, &config_grants(wider).unwrap()),
        vec!["cfg/default_permissions:contents: read -> write"]
    );
}

#[test]
fn repository_selection_and_lists_widen() {
    let base = "token: {repository_selection: selected, repositories: [loom], permissions: {contents: read}}\n";
    let all =
        "token: {repository_selection: all, repositories: [loom], permissions: {contents: read}}\n";
    let more = "token: {repository_selection: selected, repositories: [loom, 2am], permissions: {contents: read}}\n";
    let b = config_grants(base).unwrap();
    assert_eq!(
        widenings(&b, &config_grants(all).unwrap()),
        vec!["repository access at /token/ widens to all repositories"]
    );
    assert_eq!(
        widenings(&b, &config_grants(more).unwrap()),
        vec!["new cfg/token/repositories:2am"]
    );
    let scopes = "pat: {scopes: 'repo read:org'}\n";
    let wider = "pat: {scopes: 'repo read:org admin:org'}\n";
    assert_eq!(
        widenings(&config_grants(scopes).unwrap(), &config_grants(wider).unwrap()),
        vec!["new cfg/pat/scopes:admin:org"]
    );
}

#[test]
fn list_elements_are_keyed_by_identity_not_position() {
    let base = r#"[{"name":"a","permissions":{"contents":"read"}},{"name":"b","permissions":{"contents":"write"}}]"#;
    let swapped = r#"[{"name":"b","permissions":{"contents":"write"}},{"name":"a","permissions":{"contents":"read"}}]"#;
    let widened = r#"[{"name":"a","permissions":{"contents":"write"}},{"name":"b","permissions":{"contents":"write"}}]"#;
    let b = config_grants(base).unwrap();
    assert!(widenings(&b, &config_grants(swapped).unwrap()).is_empty());
    assert_eq!(widenings(&b, &config_grants(widened).unwrap()).len(), 1);
}

#[test]
fn non_grant_permissions_maps_are_not_grants() {
    // Claude Code settings: lists, not levels.
    let settings = r#"{"permissions":{"allow":["Bash(ls)"],"deny":[]}}"#;
    assert!(config_grants(settings).unwrap().scopes.is_empty());
    // No keyword: not even parsed (so an unrelated malformed file is not "unreadable").
    assert!(config_grants("{ not json").unwrap().scopes.is_empty());
    assert!(config_grants("permissions: [").is_err());
}

// ---- diff lines

fn patch_widenings(patch: &str) -> Vec<String> {
    let files =
        entries(serde_json::json!([{"filename":"tool.sh", "status":"modified", "patch":patch}]));
    match decide_files(&files, no_read, no_read, no_recovery) {
        Verdict::NoWidening => Vec::new(),
        Verdict::Widening(reasons) => reasons,
        Verdict::Unreadable(why) => panic!("unexpected unreadable patch: {why}"),
    }
}

#[test]
fn added_grant_lines_widen() {
    let patch = "@@ -1 +1 @@\n+  body='{permissions:{contents:\"write\"}}'\n";
    assert_eq!(patch_widenings(patch).len(), 1);
    for line in [
        "+gh auth refresh -h github.com --scopes admin:org",
        "+  \"repository_selection\": \"all\",",
        "+permissions: write-all",
        "+    \"oauth_scopes\": [\"repo\"]",
    ] {
        assert_eq!(patch_widenings(&format!("@@\n{line}\n")).len(), 1, "{line}");
    }
    // Reads, comments and unrelated code are not grants.
    for line in [
        "+  body='{permissions:{contents:\"read\"}}'",
        "+# contents: write is not needed here",
        "+let level = Level::Write;",
        "+mode: write",
    ] {
        assert!(patch_widenings(&format!("@@\n{line}\n")).is_empty(), "{line}");
    }
}

#[test]
fn removing_a_restriction_widens_unless_it_is_kept() {
    let dropped =
        "@@\n-  --data '{repositories:[$repo], permissions:{contents:\"read\"}}'\n+  --data '{}'\n";
    assert!(!patch_widenings(dropped).is_empty());
    // Narrowing a kept restriction: the restriction key is still added in the file.
    let narrowed = "@@\n-  permissions:{contents:\"write\"}\n+  permissions:{contents:\"read\"}\n";
    assert!(patch_widenings(narrowed).is_empty());
}

// ---- the whole-PR decision

fn entries(json: serde_json::Value) -> Vec<FileEntry> {
    serde_json::from_value(json).unwrap()
}

fn no_read(_: &str) -> Result<String, String> {
    Err("unexpected read".into())
}

/// Nothing here needs its patch recovered: every file the line scan reads is inline, a
/// structural file is compared at base and head, and a skipped file is not read.
fn no_recovery(e: &FileEntry) -> Result<Vec<u8>, String> {
    panic!("{}: no patch to recover", e.filename)
}

#[test]
fn hook_refactor_with_no_grant_is_not_a_widening() {
    let list = entries(serde_json::json!([
        {"filename": "defaults/hooks/guard-destructive.sh", "status": "modified",
         "patch": "@@\n-old_check() {\n+new_check() {\n"},
        {"filename": "defaults/hooks/tests/test-guard.sh", "status": "modified",
         "patch": "@@\n+permissions: write-all\n"},
        {"filename": "docs/guide.md", "status": "modified", "patch": "@@\n+contents: write\n"},
        {"filename": "img/logo.png", "status": "added"}
    ]));
    assert_eq!(decide_files(&list, no_read, no_read, no_recovery), Verdict::NoWidening);
}

#[test]
fn workflow_files_are_compared_at_base_and_head() {
    let list = entries(serde_json::json!([
        {"filename": ".github/workflows/ci.yml", "status": "modified", "patch": "@@\n+x\n"}
    ]));
    let base = |_: &str| Ok(format!("permissions: {{contents: read}}\n{JOB}"));
    let head = |_: &str| Ok(format!("permissions: {{contents: write}}\n{JOB}"));
    assert_eq!(
        decide_files(&list, base, head, no_recovery),
        Verdict::Widening(vec![".github/workflows/ci.yml: token:contents: read -> write".into()])
    );
    // Narrowing.
    assert_eq!(decide_files(&list, head, base, no_recovery), Verdict::NoWidening);
}

#[test]
fn added_removed_and_renamed_workflows() {
    let added = entries(serde_json::json!([
        {"filename": ".github/workflows/new.yml", "status": "added", "patch": "@@\n+x\n"}
    ]));
    let head = |_: &str| Ok(JOB.to_string());
    assert!(matches!(decide_files(&added, no_read, head, no_recovery), Verdict::Widening(_)));

    let removed = entries(serde_json::json!([
        {"filename": ".github/workflows/old.yml", "status": "removed", "patch": "@@\n-x\n"}
    ]));
    assert_eq!(decide_files(&removed, head, no_read, no_recovery), Verdict::NoWidening);

    // A rename reads the old path at the base: same grant, no widening.
    let renamed = entries(serde_json::json!([
        {"filename": ".github/workflows/b.yml", "previous_filename": ".github/workflows/a.yml",
         "status": "renamed"}
    ]));
    let base = |p: &str| {
        assert_eq!(p, ".github/workflows/a.yml");
        Ok(JOB.to_string())
    };
    assert_eq!(decide_files(&renamed, base, head, no_recovery), Verdict::NoWidening);
}

#[test]
fn unreadable_evidence_defers_but_a_widening_still_wins() {
    let list = entries(serde_json::json!([
        {"filename": ".github/workflows/ci.yml", "status": "modified", "patch": "@@\n+x\n"}
    ]));
    let fail = |_: &str| Err("HTTP 502".to_string());
    assert!(matches!(decide_files(&list, fail, fail, no_recovery), Verdict::Unreadable(_)));
    let bad = |_: &str| Ok("jobs: [".to_string());
    assert!(matches!(decide_files(&list, bad, bad, no_recovery), Verdict::Unreadable(_)));

    let no_patch = entries(serde_json::json!([
        {"filename": "src/big.rs", "status": "modified"}
    ]));
    let unavailable =
        |e: &FileEntry| Err(format!("the complete diff B...H could not be read ({})", e.status));
    assert_eq!(
        decide_files(&no_patch, no_read, no_read, unavailable),
        Verdict::Unreadable(
            "src/big.rs: the complete diff B...H could not be read (modified)".into()
        )
    );

    let mixed = entries(serde_json::json!([
        {"filename": "src/big.rs", "status": "modified", "deletions": 0},
        {"filename": "src/token.rs", "status": "modified", "patch": "@@\n+  \"contents\": \"write\",\n"}
    ]));
    assert!(matches!(
        decide_files(&mixed, no_read, no_read, unavailable),
        Verdict::Widening(_)
    ));
}

#[test]
fn a_grant_moved_between_files_is_not_a_widening() {
    let list = entries(serde_json::json!([
        {"filename": "scripts/a.sh", "status": "modified",
         "patch": "@@\n-  perms='{\"contents\":\"write\"}'\n"},
        {"filename": "scripts/lib/b.sh", "status": "added",
         "patch": "@@\n+  perms='{\"contents\":\"write\"}'\n"}
    ]));
    assert_eq!(decide_files(&list, no_read, no_read, no_recovery), Verdict::NoWidening);
}

// ---- a patch the forge omitted is recovered from the complete diff (#17429)

const HOOK: &str = "defaults/hooks/guard-destructive-generic.sh";

#[test]
fn an_omitted_patch_decides_like_the_same_patch_inline() {
    // The patch reader below supplies the same hunks as the inline case.
    let omitted = entries(serde_json::json!([
        {"filename": HOOK, "status": "modified"}
    ]));
    let inline = |patch: &str| {
        entries(serde_json::json!([{"filename": HOOK, "status": "modified", "patch": patch}]))
    };
    let recovering = |patch: &'static str| {
        move |e: &FileEntry| {
            assert_eq!(e.filename, HOOK, "only a file without an inline patch is recovered");
            Ok(patch.as_bytes().to_vec())
        }
    };
    // A non-grant edit: no widening, as with the same patch inline.
    let edit = concat!(
        "@@\n-_loom_hook_log_dir() {\n+_loom_hook_log_dir() {\n",
        "+# An append at the file-size limit raises SIGXFSZ.\n",
    );
    assert_eq!(decide_files(&omitted, no_read, no_read, recovering(edit)), Verdict::NoWidening);
    assert_eq!(decide_files(&inline(edit), no_read, no_read, no_recovery), Verdict::NoWidening);
    // A grant increase in the recovered hunks: exit 1 naming the file, as with it inline.
    let grant = "@@\n+  gh auth refresh -h github.com --scopes admin:org\n";
    let expected = Verdict::Widening(vec![format!(
        "{HOOK}: added grant: gh auth refresh -h github.com --scopes admin:org"
    )]);
    assert_eq!(decide_files(&omitted, no_read, no_read, recovering(grant)), expected);
    assert_eq!(decide_files(&inline(grant), no_read, no_read, no_recovery), expected);
    // So is a restriction the recovered hunks show removed.
    let dropped = "@@\n-  --data '{permissions:{contents:\\\"read\\\"}}'\n+  --data '{}'\n";
    for v in [
        decide_files(&omitted, no_read, no_read, recovering(dropped)),
        decide_files(&inline(dropped), no_read, no_read, no_recovery),
    ] {
        assert!(
            matches!(&v, Verdict::Widening(w) if w[0].starts_with(&format!("{HOOK}: removed restriction:"))),
            "{v:?}"
        );
    }
}

#[test]
fn a_line_moved_between_an_inline_and_a_recovered_patch_is_not_a_widening() {
    const ADDED: &str = "@@\n+  perms='{\"contents\":\"write\"}'\n";
    const REMOVED: &str = "@@\n-  perms='{\"contents\":\"write\"}'\n";
    let list = |removed: Option<&str>, added: Option<&str>| {
        entries(serde_json::json!([
            {"filename": "scripts/a.sh", "status": "modified", "patch": removed},
            {"filename": "scripts/lib/b.sh", "status": "added", "patch": added}
        ]))
    };
    assert_eq!(
        decide_files(&list(Some(REMOVED), Some(ADDED)), no_read, no_read, no_recovery),
        Verdict::NoWidening
    );
    // Either side's patch omitted: the recovered line still pairs with the inline one.
    for (files, missing) in [
        (list(Some(REMOVED), None), "scripts/lib/b.sh"),
        (list(None, Some(ADDED)), "scripts/a.sh"),
    ] {
        let recover = move |e: &FileEntry| {
            assert_eq!(e.filename, missing);
            Ok(if missing == "scripts/a.sh" {
                REMOVED
            } else {
                ADDED
            }
            .as_bytes()
            .to_vec())
        };
        assert_eq!(decide_files(&files, no_read, no_read, recover), Verdict::NoWidening);
    }
    // Only a line an examined file removed is a move: prose still does not excuse a
    // recovered one.
    let not_moved = entries(serde_json::json!([
        {"filename": "docs/example.md", "status": "modified", "patch": REMOVED},
        {"filename": "scripts/lib/b.sh", "status": "added"}
    ]));
    let fresh = move |e: &FileEntry| {
        assert_eq!(e.filename, "scripts/lib/b.sh");
        Ok(ADDED.as_bytes().to_vec())
    };
    assert!(matches!(
        decide_files(&not_moved, no_read, no_read, fresh),
        Verdict::Widening(_)
    ));
}

#[test]
fn an_omitted_workflow_patch_still_accounts_for_moves_to_a_script() {
    const WORKFLOW: &str = ".github/workflows/ci.yml";
    const LINE: &str = "echo 'permissions: write-all'";
    let removed = format!("@@ -7 +7 @@\n-          {LINE}\n+          ./scripts/run.sh\n");
    let added = format!("@@ -0,0 +1 @@\n+{LINE}\n");
    let head = "permissions: {contents: read}\njobs:\n  check:\n    runs-on: x\n    steps:\n      - run: |\n          ./scripts/run.sh\n";
    let base = head.replace("./scripts/run.sh", LINE);
    let read_base = |_: &str| Ok(base.clone());
    let read_head = |_: &str| Ok(head.to_string());
    for patch in [Some(&removed), None] {
        let files = entries(serde_json::json!([
            {"filename": WORKFLOW, "status": "modified", "patch": patch},
            {"filename": "scripts/run.sh", "status": "added", "patch": added}
        ]));
        let recover = |e: &FileEntry| {
            assert!(patch.is_none());
            assert_eq!(e.filename, WORKFLOW);
            Ok(removed.as_bytes().to_vec())
        };
        assert_eq!(decide_files(&files, read_base, read_head, recover), Verdict::NoWidening);
        // Recovering the moved line does not clear a separate structural permission increase.
        let write = |_: &str| Ok(head.replace("contents: read", "contents: write"));
        assert_eq!(
            decide_files(&files, read_base, write, recover),
            Verdict::Widening(vec![format!("{WORKFLOW}: token:contents: read -> write")])
        );
    }
}

#[test]
fn unavailable_move_evidence_only_defers_a_possible_move() {
    let workflow = |_: &str| Ok(format!("permissions: {{}}\n{JOB}"));
    let unavailable = |_: &FileEntry| Err("incomplete comparison".to_string());
    for missing in [".github/workflows/ci.yml", "other.sh"] {
        for (sign, line, finding, status, additions, deletions) in [
            ('+', "echo 'permissions: write-all'", "added grant", "added", 1, 0),
            ('-', "--data '{repositories: [demo]}'", "removed restriction", "removed", 0, 1),
        ] {
            let files = |status, added, deleted| {
                entries(serde_json::json!([
                    {"filename": missing, "status": status, "additions": added, "deletions": deleted},
                    {"filename": "tool.sh", "status": "modified", "patch": format!("@@\n{sign}{line}\n")}
                ]))
            };
            for total in [Some(1), None] {
                assert_eq!(
                    decide_files(&files("modified", total, total), workflow, workflow, unavailable),
                    Verdict::Unreadable(format!("{missing}: incomplete comparison"))
                );
            }
            // Both status and totals can establish that this line has no opposite-side edit.
            for files in [
                files(status, None, None),
                files("modified", Some(additions), Some(deletions)),
            ] {
                assert_eq!(
                    decide_files(&files, workflow, workflow, unavailable),
                    Verdict::Widening(vec![format!("tool.sh: {finding}: {line}")])
                );
            }
        }
    }
}

#[test]
fn unreadable_line_counts_bound_distinct_moves_across_files() {
    for (sign, first, second, change) in [
        ('+', "contents = \"write\"", "issues = \"write\"", "added grant"),
        ('-', "permissions: read", "repositories: [demo]", "removed restriction"),
    ] {
        let decide = |other_line, separate_files, missing_counts: &[Option<usize>]| {
            let first_patch = if separate_files {
                format!("@@\n{sign}{first}\n")
            } else {
                format!("@@\n{sign}{first}\n{sign}{other_line}\n")
            };
            let mut files = vec![serde_json::json!({
                "filename": "permissions.tf", "status": "modified", "patch": first_patch
            })];
            if separate_files {
                files.push(serde_json::json!({
                    "filename": "extra.tf", "status": "modified", "patch": format!("@@\n{sign}{other_line}\n")
                }));
            }
            for (i, count) in missing_counts.iter().enumerate() {
                files.push(serde_json::json!({
                    "filename": format!("missing-{i}.tf"), "status": "modified",
                    "additions": if sign == '-' { *count } else { Some(0) },
                    "deletions": if sign == '+' { *count } else { Some(0) }
                }));
            }
            decide_files(&entries(files.into()), no_read, no_read, |_| Err("unavailable".into()))
        };
        for (separate, paths) in [
            (false, "permissions.tf"),
            (true, "extra.tf, permissions.tf"),
        ] {
            assert_eq!(
                decide(second, separate, &[Some(1)]),
                Verdict::Widening(vec![format!(
                    "{paths}: at least 1 of 2 distinct {change} lines cannot be explained by moves"
                )])
            );
        }
        for counts in [vec![Some(2)], vec![Some(1), Some(1)], vec![Some(1), None]] {
            assert!(matches!(decide(second, false, &counts), Verdict::Unreadable(_)));
        }
        assert!(matches!(decide(first, true, &[Some(1)]), Verdict::Unreadable(_)));
    }
}

#[test]
fn a_patch_that_cannot_be_recovered_defers_naming_the_file_and_why() {
    let omitted = entries(serde_json::json!([
        {"filename": "src/token.rs", "status": "modified", "patch": "@@\n+let level = Level::Read;\n"},
        {"filename": "src/big.rs", "status": "modified"}
    ]));
    let unavailable = |e: &FileEntry| {
        Err(format!("the complete diff B...H could not be read: HTTP 502 ({})", e.filename))
    };
    assert_eq!(
        decide_files(&omitted, no_read, no_read, unavailable),
        Verdict::Unreadable(
            "src/big.rs: the complete diff B...H could not be read: HTTP 502 (src/big.rs)".into()
        )
    );
    // A rename without an inline patch is a pure rename only once the complete diff shows no
    // hunk for it; evidence that cannot be read defers there like anywhere else.
    let renamed = entries(serde_json::json!([
        {"filename": "defaults/hooks/guard.sh", "status": "renamed",
         "previous_filename": "defaults/hooks/old.sh"}
    ]));
    assert!(matches!(
        decide_files(&renamed, no_read, no_read, unavailable),
        Verdict::Unreadable(_)
    ));
    let pure = |e: &FileEntry| {
        assert_eq!(e.status, "renamed");
        Ok(Vec::new())
    };
    assert_eq!(decide_files(&renamed, no_read, no_read, pure), Verdict::NoWidening);
    // A skipped or structural file without an inline patch needs none recovered.
    let untouched = entries(serde_json::json!([
        {"filename": "img/logo.png", "status": "added"},
        {"filename": "docs/guide.md", "status": "modified"},
        {"filename": ".github/workflows/ci.yml", "status": "modified"}
    ]));
    let job = |_: &str| Ok(JOB.to_string());
    assert_eq!(decide_files(&untouched, job, job, no_recovery), Verdict::NoWidening);
}

#[test]
fn a_unified_diff_splits_into_hunks_by_head_path() {
    let diff = concat!(
        "diff --git a/scripts/mode b.sh b/scripts/mode b.sh\nold mode 100644\nnew mode 100755\n",
        "diff --git a/scripts/a b.sh b/scripts/a b.sh\nindex 4cb5f6ff..641489e2 100755\n",
        "--- a/scripts/a b.sh\t\n+++ b/scripts/a b.sh\t\n",
        "@@ -1,2 +1,3 @@ _loom_hook_log_dir() {\n # kept\n",
        "-DECISION_LOG=\"${LOOM_GUARD_DECISION_LOG_FILE:-}\"\n",
        "+diff --git a/not a header b/not a header\n",
        "+gh auth refresh --scopes admin:org\n",
        "\\ No newline at end of file\n",
        "diff --git a/scripts/old.sh b/scripts/new.sh\nsimilarity index 92%\n",
        "rename from scripts/old.sh\nrename to scripts/new.sh\n",
        "--- a/scripts/old.sh\n+++ b/scripts/new.sh\n@@ -1 +1 @@\n-a\n+b\n",
        "diff --git a/img/logo.png b/img/logo.png\nindex 0000000..abc\n",
        "Binary files /dev/null and b/img/logo.png differ\n",
        "diff --git a/gone.sh b/gone.sh\ndeleted file mode 100755\n",
        "--- a/gone.sh\n+++ /dev/null\n@@ -1 +0,0 @@\n-x\n",
        "diff --git a/scripts/x.png b/scripts/y.sh\nsimilarity index 100%\n",
        "rename from scripts/x.png\nrename to scripts/y.sh\n",
        r#"diff --git "a/\342\200\234q\".sh" "b/\342\200\234q\".sh""#,
        "\n",
        r#"--- "a/\342\200\234q\".sh""#,
        "\t\n",
        r#"+++ "b/\342\200\234q\".sh""#,
        "\t\n",
        "@@ -0,0 +1 @@\n+gh auth refresh --scopes admin:org\n",
        "diff --git a/scripts/z b/q b/scripts/z b/q\nGIT binary patch\n",
    );
    let files = split_diff(diff.as_bytes());
    assert!(files.values().all(|sections| sections.len() == 1));
    let keys: Vec<&str> = files.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "gone.sh",
            "img/logo.png",
            "scripts/a b.sh",
            "scripts/mode b.sh",
            "scripts/new.sh",
            "scripts/y.sh",
            "scripts/z b/q",
            "\u{201C}q\".sh",
        ]
    );
    // Hunks only: the `---` / `+++` headers are not lines the file lost or gained, while a
    // hunk line that merely looks like a header is kept.
    let hunks = concat!(
        "@@ -1,2 +1,3 @@ _loom_hook_log_dir() {\n # kept\n",
        "-DECISION_LOG=\"${LOOM_GUARD_DECISION_LOG_FILE:-}\"\n",
        "+diff --git a/not a header b/not a header\n",
        "+gh auth refresh --scopes admin:org\n",
        "\\ No newline at end of file\n",
    );
    assert_eq!(files["scripts/a b.sh"][0].hunks, hunks.as_bytes());
    assert_eq!(
        patch_widenings(hunks),
        ["tool.sh: added grant: gh auth refresh --scopes admin:org"]
    );
    assert!(files["scripts/mode b.sh"][0].hunks.is_empty());
    assert!(!files["scripts/mode b.sh"][0].binary);
    assert!(files["img/logo.png"][0].binary);
    assert!(files["scripts/z b/q"][0].binary);
    assert_eq!(files["gone.sh"][0].hunks, b"@@ -1 +0,0 @@\n-x\n");
    assert_eq!(files["scripts/new.sh"][0].hunks, b"@@ -1 +1 @@\n-a\n+b\n");
    assert!(files["scripts/y.sh"][0].hunks.is_empty());
    assert_eq!(
        files["\u{201C}q\".sh"][0].hunks,
        b"@@ -0,0 +1 @@\n+gh auth refresh --scopes admin:org\n"
    );
    // Nothing before the first header is a file.
    assert!(split_diff(b"@@ -1 +1 @@\n+x\n").is_empty());
}

#[test]
fn file_kinds() {
    assert_eq!(kind(".github/workflows/ci.yml"), Kind::Workflow);
    assert_eq!(kind("defaults/.github/workflows/x.yaml"), Kind::Workflow);
    assert_eq!(kind("infra/app.json"), Kind::Config);
    assert_eq!(kind("loom-daemon/src/tokens.rs"), Kind::Lines);
    assert_eq!(kind("defaults/scripts/tests/test-x.sh"), Kind::Skip);
    assert_eq!(kind("loom-daemon/src/x_tests.rs"), Kind::Skip);
    assert_eq!(kind("README.md"), Kind::Skip);
}

// ---- review findings (#16717): false negatives the detector must not have

const MINT_BASE: &str = "jobs:\n  pin:\n    runs-on: x\n    permissions: {contents: read}\n    steps:\n      - uses: actions/create-github-app-token@v1\n        with:\n          repositories: ${{ github.event.repository.name }}\n          permission-contents: write\n          permission-pull-requests: write\n";

#[test]
fn app_token_minting_inputs_are_compared() {
    let dropped =
        MINT_BASE.replace("          repositories: ${{ github.event.repository.name }}\n", "");
    // No `repositories` input means the current repository: the same target.
    assert!(widens(MINT_BASE, &dropped).is_empty());
    // With an `owner` and no list, the token spans every repository of that owner.
    let all_of_owner = format!("{dropped}          owner: SomeOrg\n");
    let got = widens(MINT_BASE, &all_of_owner);
    assert!(got.contains(&"new mint-repository:@all-of:someorg".to_string()), "{got:?}");
    let raised = format!("{MINT_BASE}          permission-administration: write\n");
    assert_eq!(widens(MINT_BASE, &raised), vec!["mint:administration: none -> write"]);
    let owner = format!("{MINT_BASE}          owner: someorg\n");
    assert_eq!(widens(MINT_BASE, &owner), vec!["new mint-owner:someorg"]);
    assert!(widens(MINT_BASE, MINT_BASE).is_empty());
    // Narrowing a minted grant is not a widening.
    let narrower =
        MINT_BASE.replace("permission-pull-requests: write", "permission-pull-requests: read");
    assert!(widens(MINT_BASE, &narrower).is_empty());
}

#[test]
fn a_jobs_own_widening_is_not_hidden_by_the_file_maximum() {
    let base =
        "jobs: {deploy: {permissions: {contents: write}}, lint: {permissions: {contents: read}}}\n";
    let head = "jobs: {deploy: {permissions: {contents: write}}, lint: {permissions: {contents: write}}}\n";
    assert_eq!(widens(base, head), vec!["job lint: token:contents: read -> write"]);
    // A job only at head is judged against the base file's maximum: a rename or split is quiet.
    let renamed = "jobs: {deploy: {permissions: {contents: write}}, lint2: {permissions: {contents: read}}}\n";
    assert!(widens(base, renamed).is_empty());
    let split = "jobs: {deploy: {permissions: {contents: write}}, lint: {permissions: {contents: read}}, extra: {permissions: {contents: write}}}\n";
    assert!(widens(base, split).is_empty());
}

#[test]
fn removing_a_structural_restriction_widens() {
    let base = r#"{"repositories":["loom"],"permissions":{"contents":"read"}}"#;
    let g = |t: &str| config_grants(t).unwrap();
    let no_perms = widenings(&g(base), &g(r#"{"repositories":["loom"]}"#));
    assert_eq!(no_perms, vec!["removed restriction /permissions"]);
    let no_repos = widenings(&g(base), &g(r#"{"permissions":{"contents":"read"}}"#));
    assert_eq!(no_repos, vec!["repository access at / widens to all repositories"]);
    assert!(widenings(&g(base), &g(base)).is_empty());
    // The map that held the restriction going away entirely is not a removed restriction.
    assert!(widenings(&g(base), &g(r#"[1]"#)).is_empty());
}

#[test]
fn removing_the_last_grant_keyword_still_widens() {
    let g = |t: &str| config_grants(t).unwrap();
    let base = r#"{"name":"x","default_permissions":{"contents":"read"}}"#;
    assert_eq!(
        widenings(&g(base), &g(r#"{"name":"x"}"#)),
        vec!["removed restriction /default_permissions"]
    );
    let only = r#"{"permissions":{"contents":"read"}}"#;
    assert_eq!(
        widenings(&g(only), &g(r#"{"note":"x"}"#)),
        vec!["removed restriction /permissions"]
    );
    // End to end: the file keeps its map but loses its only restriction.
    let list = entries(serde_json::json!([
        {"filename": ".github/app-token-request.json", "status": "modified",
         "patch": "@@\n-  \"permissions\": {\"contents\": \"read\"}\n"}
    ]));
    let read = |_: &str| Ok(r#"{"name":"fleet-dispatch"}"#.to_string());
    let base_read =
        |_: &str| Ok(r#"{"name":"fleet-dispatch","permissions":{"contents":"read"}}"#.to_string());
    assert!(matches!(
        decide_files(&list, base_read, read, no_recovery),
        Verdict::Widening(_)
    ));
}

fn mint(with: &str) -> String {
    format!(
        "jobs:\n  pin:\n    runs-on: x\n    permissions: {{contents: read}}\n    steps:\n      - uses: actions/create-github-app-token@v1\n        with:\n{with}"
    )
}

#[test]
fn equivalent_app_token_repository_targets_do_not_widen() {
    let one = mint("          permission-contents: read\n          repositories: loom, 2am\n");
    for same in [
        "          permission-contents: read\n          repositories: 2AM,loom\n",
        "          permission-contents: read\n          repositories: |\n            loom\n            2am\n            loom\n",
    ] {
        assert!(widens(&one, &mint(same)).is_empty(), "{same}");
    }
    // The current repository, named by expression or left implicit, is one target.
    let implicit = mint("          permission-contents: read\n");
    let named = mint(
        "          permission-contents: read\n          repositories: ${{   github.event.repository.name }}\n",
    );
    assert!(widens(&implicit, &named).is_empty());
    assert!(widens(&named, &implicit).is_empty());
    // A different, wider target still widens.
    let more =
        mint("          permission-contents: read\n          repositories: loom, 2am, extra\n");
    assert_eq!(widens(&one, &more), vec!["new mint-repository:extra"]);
}

#[test]
fn restricting_one_installation_to_selected_repositories_narrows() {
    let all = mint("          owner: Sample\n          permission-contents: read\n");
    let one = format!("{all}          repositories: Project\n");
    assert_eq!(decide_workflow(&all, &one), Verdict::NoWidening);
    assert_eq!(decide_workflow(&one, &one.replace("Sample", "SAMPLE")), Verdict::NoWidening);
    assert!(matches!(decide_workflow(&one, &all), Verdict::Widening(_)));
    let config = |s| config_grants(s).unwrap();
    let all = config("token: {repository_selection: all}");
    let one = config("token: {repository_selection: selected, repositories: [Project]}");
    assert!(widenings(&all, &one).is_empty());
    assert!(!widenings(&one, &all).is_empty());
    let unknown = config("token: {repository_selection: selected}");
    assert!(matches!(
        compare(&[one.clone(), one.clone()], &[unknown.clone(), unknown]),
        Cmp::Unknown(_)
    ));
    let scoped = config("token: {owner: Sample, repository_selection: all}");
    let subset =
        config("token: {owner: SAMPLE, repository_selection: selected, repositories: [project]}");
    assert!(widenings(&scoped, &subset).is_empty());
    let elsewhere = config("token: {owner: elsewhere, repository_selection: all}");
    assert!(!widenings(&scoped, &elsewhere).is_empty());
}

#[test]
fn each_minted_token_keeps_its_permissions_and_targets() {
    let base = "jobs: {build: {steps: [
        {id: lint, uses: actions/create-github-app-token@v2, with: {owner: org, repositories: lint, permission-contents: read}},
        {id: deploy, uses: actions/create-github-app-token@v2, with: {owner: org, repositories: deploy, permission-contents: write}}
    ]}}";
    for head in [
        base.replace("repositories: lint", "repositories: deploy"),
        base.replace("permission-contents: read", "permission-contents: write"),
    ] {
        assert!(matches!(decide_workflow(base, &head), Verdict::Widening(_)));
    }
    assert_eq!(
        decide_workflow(base, &base.replace("id: lint", "id: lint_again")),
        Verdict::NoWidening
    );
    let inherits = base.replace(", permission-contents: write", "");
    assert!(matches!(
        decide_workflow(&inherits, &inherits.replace(", permission-contents: read", "")),
        Verdict::Unreadable(_)
    ));
}

#[test]
fn an_app_token_that_stops_stating_permissions_inherits_the_installation() {
    let explicit = mint("          permission-contents: read\n");
    let inherited = mint("          repositories: ${{ github.event.repository.name }}\n");
    // Explicit -> inherited: the installation's permissions are unavailable.
    let v = decide_workflow(&explicit, &inherited);
    assert!(matches!(&v, Verdict::Unreadable(why) if why.contains("installation")), "{v:?}");
    // Inherited -> explicit narrows; inherited on both sides is unchanged.
    assert_eq!(decide_workflow(&inherited, &explicit), Verdict::NoWidening);
    assert_eq!(decide_workflow(&inherited, &inherited), Verdict::NoWidening);
    // A first token that inherits is a new credential of unstated width.
    let none = "jobs: {a: {permissions: {contents: read}}}\n";
    let v = decide_workflow(none, &inherited);
    assert!(matches!(v, Verdict::Widening(_)), "{v:?}");
}

#[test]
fn an_unparseable_head_cannot_prove_a_restriction_survived() {
    let list = entries(serde_json::json!([
        {"filename": ".github/app-token-request.json", "status": "modified",
         "patch": "@@\n-  \"permissions\": {\"contents\": \"read\"}\n"}
    ]));
    let base = |_: &str| Ok(r#"{"name":"x","permissions":{"contents":"read"}}"#.to_string());
    let broken = |_: &str| Ok("{ \"name\": ".to_string());
    assert!(matches!(decide_files(&list, base, broken, no_recovery), Verdict::Unreadable(_)));
    // Neither side declares a grant: the unparseable file is irrelevant.
    let plain = |_: &str| Ok(r#"{"name":"x"}"#.to_string());
    assert_eq!(decide_files(&list, plain, broken, no_recovery), Verdict::NoWidening);
    assert_eq!(decide_files(&list, broken, broken, no_recovery), Verdict::NoWidening);
}

#[test]
fn a_grant_removed_from_a_skipped_file_does_not_excuse_adding_it_elsewhere() {
    let list = entries(serde_json::json!([
        {"filename": "docs/example.md", "status": "modified",
         "patch": "@@\n-  \"contents\": \"write\",\n"},
        {"filename": "scripts/mint-token.sh", "status": "modified",
         "patch": "@@\n+  \"contents\": \"write\",\n"}
    ]));
    assert!(matches!(
        decide_files(&list, no_read, no_read, no_recovery),
        Verdict::Widening(_)
    ));
}

// ---- the detector's own parser is not a grant (#16717)

#[test]
fn lines_that_interpret_or_define_grants_are_not_grants() {
    for line in [
        r#"+        "write-all" => Ok(Perm::All(Level::Write)),"#,
        r#"+        "write-all" => grants.raise(format!("cfg{path}:*"), Level::Write),"#,
        r#"+                    "scopes" | "oauth_scopes" | "token_scopes" => {"#,
        r##"+            r#"(?i)\b(?:oauth|token)[_-]scopes\b|x-oauth-scopes|["']scopes["']\s*:"#.to_string(),"##,
        r#"+            r"(?i)\bwrite-all\b".to_string(),"#,
    ] {
        assert!(patch_widenings(&format!("@@\n{line}\n")).is_empty(), "{line}");
    }
    // A match arm whose body requests a grant, or a plain line, is still one.
    for line in [
        r#"+        "x" => request("contents: write"),"#,
        r#"+        "x" | "y" => "write-all","#,
        r#"+write-all"#,
    ] {
        assert_eq!(patch_widenings(&format!("@@\n{line}\n")).len(), 1, "{line}");
    }
}

#[test]
fn this_detectors_own_source_does_not_widen() {
    let source = include_str!("forge_grant_widening.rs");
    let patch: String = std::iter::once("@@\n".to_string())
        .chain(source.lines().map(|l| format!("+{l}\n")))
        .collect();
    assert!(patch_widenings(&patch).is_empty());
}

// ---- OAuth scope lists compare by effective scope (#16717)

#[test]
fn oauth_scope_lists_compare_by_normalized_scope() {
    let cfg = |scopes: &str| config_grants(&format!(r#"{{"oauth_scopes": {scopes}}}"#)).unwrap();
    let widen = |base: &str, head: &str| widenings(&cfg(base), &cfg(head));
    // Narrowing: `user` already includes `user:email`.
    assert!(widen(r#"["user"]"#, r#"["user:email"]"#).is_empty());
    assert!(widen(r#"["repo"]"#, r#"["public_repo", "repo:status"]"#).is_empty());
    assert!(widen(r#"["admin:org"]"#, r#"["read:org"]"#).is_empty());
    // Equivalent normalized lists.
    assert!(widen(r#"["user"]"#, r#"["user", "user:email", "read:user"]"#).is_empty());
    assert!(widen(r#"["USER"]"#, r#"["user:email"]"#).is_empty());
    // Expansion.
    assert!(!widen(r#"["user:email"]"#, r#"["user"]"#).is_empty());
    assert!(!widen(r#"["user"]"#, r#"["user", "repo"]"#).is_empty());
    assert!(!widen(r#"["read:org"]"#, r#"["write:org"]"#).is_empty());
    assert!(!widen(r#"["user"]"#, r#"["admin:org"]"#).is_empty());
    // The implication is per list, not across fields.
    let two = |a: &str, b: &str| {
        config_grants(&format!(r#"{{"a": {{"scopes": {a}}}, "b": {{"scopes": {b}}}}}"#)).unwrap()
    };
    assert!(
        !widenings(&two(r#"["user"]"#, "[]"), &two(r#"["user"]"#, r#"["user:email"]"#)).is_empty()
    );
}

// ---- the verb over the forge (#17429)

#[cfg(unix)]
use tempfile::tempdir;

const BASE: &str = "1111111111111111111111111111111111111111";
const HEAD: &str = "2222222222222222222222222222222222222222";
const MERGE_BASE: &str = "3333333333333333333333333333333333333333";
const MOVED: &str = "4444444444444444444444444444444444444444";

/// An executable stub `gh` answering the verb's reads from `dir`: the PR (`HEAD` and `BASE`
/// on the first read, `later` after), its merge base, its file list, and `diff` for the
/// `application/vnd.github.diff` compare read (`None`: that read fails). Every argv is appended
/// to `argv.log`.
#[cfg(unix)]
fn verb_with_bytes(
    dir: &Path,
    files: &str,
    diff: Option<&[u8]>,
    later: Option<(&str, &str)>,
) -> Verdict {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(dir.join("files.json"), files).unwrap();
    if let Some(diff) = diff {
        std::fs::write(dir.join("diff.txt"), diff).unwrap();
    }
    let (later_head, later_base) = later.unwrap_or((HEAD, BASE));
    let gh = dir.join("gh");
    std::fs::write(
        &gh,
        format!(
            r#"#!/bin/sh
d="{}"
printf '%s\n' "$*" >> "$d/argv.log"
case "$*" in
  *"Accept: application/vnd.github.diff"*)
    {} ;;
  *"/files"*) exec cat "$d/files.json" ;;
  *"/git/trees/{MERGE_BASE}?recursive=1") exec cat "$d/base-tree.json" ;;
  *"/git/trees/{HEAD}?recursive=1") exec cat "$d/head-tree.json" ;;
  *"/git/trees/"*) exec cat "$d/tree-${{*##*/}}.json" ;;
  *"/compare/"*) printf '{{"merge_base_commit":{{"sha":"{MERGE_BASE}"}}}}'; exit 0 ;;
  *"pulls/7")
    if [ -f "$d/read" ]; then printf '{{"head":{{"sha":"{later_head}"}},"base":{{"sha":"{later_base}"}}}}'
    else touch "$d/read"; printf '{{"head":{{"sha":"{HEAD}"}},"base":{{"sha":"{BASE}"}}}}'; fi
    exit 0 ;;
esac
echo "unexpected: $*" >&2; exit 1
"#,
            dir.display(),
            match diff {
                Some(bytes) if bytes.contains(&0x1b) => r#"case " $* " in
                    *" --allow-escape-sequences "*) exec cat "$d/diff.txt" ;;
                    *) echo 'the response contains terminal escape sequences' >&2; exit 1 ;;
                esac"#,
                Some(_) => r#"exec cat "$d/diff.txt""#,
                None => r#"echo 'gh: Resource not accessible (HTTP 502)' >&2; exit 1"#,
            },
        ),
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let args = Args {
        pr: 7,
        repo: None,
        head: Some(HEAD.into()),
    };
    run(&gh, "acme/widgets", &args)
}

#[cfg(unix)]
fn verb(dir: &Path, files: &str, diff: Option<&str>, later: Option<(&str, &str)>) -> Verdict {
    verb_with_bytes(dir, files, diff.map(str::as_bytes), later)
}

/// The forge's entry for the consumer resync's hook (sg13g2-vco#606): 4,090 additions and
/// 636 deletions, no patch.
#[cfg(unix)]
const HOOK_ENTRY: &str = r#"[{"filename":"defaults/hooks/guard-destructive-generic.sh","status":"modified","additions":4090,"deletions":636}]"#;

#[cfg(unix)]
fn hook_diff(last_line: &str) -> String {
    format!(
        "diff --git a/{HOOK} b/{HOOK}\n--- a/{HOOK}\n+++ b/{HOOK}\n\
         @@ -1,636 +1,4090 @@\n{}{}+{last_line}\n",
        "-old check\n".repeat(636),
        "+# updated check\n".repeat(4089),
    )
}

#[cfg(unix)]
#[test]
fn an_omitted_patch_is_recovered_from_the_pinned_complete_diff() {
    let dir = tempdir().unwrap();
    assert_eq!(verb(dir.path(), HOOK_ENTRY, Some(&hook_diff("")), None), Verdict::NoWidening);
    let argv = std::fs::read_to_string(dir.path().join("argv.log")).unwrap();
    let reads: Vec<&str> = argv
        .lines()
        .filter(|l| l.contains("vnd.github.diff"))
        .collect();
    assert_eq!(
        reads,
        [format!(
            "api --allow-escape-sequences -H Accept: application/vnd.github.diff repos/acme/widgets/compare/{MERGE_BASE}...{HEAD}"
        )]
    );
    // The same hunks with a grant added: exit 1, naming the file.
    let dir = tempdir().unwrap();
    assert_eq!(
        verb(
            dir.path(),
            HOOK_ENTRY,
            Some(&hook_diff("gh auth refresh --scopes admin:org")),
            None
        ),
        Verdict::Widening(vec![format!(
            "{HOOK}: added grant: gh auth refresh --scopes admin:org"
        )])
    );
}

#[cfg(unix)]
#[test]
fn recovers_a_script_beside_files_with_other_encodings() {
    let files = r#"[{"filename":"encoded.txt","status":"modified","additions":1,"deletions":1},
                    {"filename":"tool.sh","status":"modified","additions":1,"deletions":1}]"#;
    let header = b"diff --git a/encoded.txt b/encoded.txt\n@@ -1 +1 @@\n-\xff\n+\x1b$BF|\x1b(B\n\
                   diff --git a/tool.sh b/tool.sh\n--- a/tool.sh\n+++ b/tool.sh\n@@ -1 +1 @@\n-old\n";
    let run_diff = |edit: &[u8]| {
        let dir = tempdir().unwrap();
        verb_with_bytes(dir.path(), files, Some(&[header.as_slice(), edit].concat()), None)
    };
    assert_eq!(run_diff(b"+echo hello\n"), Verdict::NoWidening);
    let Verdict::Widening(reasons) = run_diff(b"+echo '\x1b[31m permissions: write-all'\n") else {
        panic!("expected a grant widening");
    };
    assert_eq!(
        one_line(&reasons[0]),
        "tool.sh: added grant: echo ' [31m permissions: write-all'"
    );
    // An undecodable hunk in the script itself cannot participate in exact line matching.
    assert!(
        matches!(run_diff(b"+\xff\n"), Verdict::Unreadable(why) if why.contains("tool.sh") && why.contains("non-UTF-8"))
    );
}

#[cfg(unix)]
#[test]
fn recovery_only_decodes_changed_lines() {
    let files = r#"[{"filename":"tool.sh","status":"modified","additions":1,"deletions":1}]"#;
    let header = b"diff --git a/tool.sh b/tool.sh\n@@ -1,2 +1,2 @@ caf\xe9\n";
    for (body, expected) in [
        (b"-echo old\n+echo new\n # caf\xe9\n".as_slice(), Verdict::NoWidening),
        (
            b"-echo old\n+echo 'contents: write'\n # caf\xe9\n",
            Verdict::Widening(vec!["tool.sh: added grant: echo 'contents: write'".into()]),
        ),
    ] {
        let dir = tempdir().unwrap();
        let diff = [header.as_slice(), body].concat();
        assert_eq!(verb_with_bytes(dir.path(), files, Some(&diff), None), expected);
    }
}

#[cfg(unix)]
#[test]
fn intact_inline_edits_need_no_compare_for_unrelated_caret_notation() {
    for (extra, expected) in [
        ("", Verdict::NoWidening),
        (
            "+echo 'contents: write'\n",
            Verdict::Widening(vec!["tool.sh: added grant: echo 'contents: write'".into()]),
        ),
    ] {
        let dir = tempdir().unwrap();
        let additions = 1 + usize::from(!extra.is_empty());
        let files = serde_json::json!([
            {"filename":"tool.sh", "status":"modified", "additions":additions, "deletions":1,
             "patch":format!("@@ -1 +1,{additions} @@\n-echo old\n+pattern='^[0-9]+$'\n{extra}")},
        ]);
        assert_eq!(verb(dir.path(), &files.to_string(), None, None), expected);
        let argv = std::fs::read_to_string(dir.path().join("argv.log")).unwrap();
        assert!(!argv.contains("application/vnd.github.diff"));
    }
}

#[cfg(unix)]
#[test]
fn a_recovered_non_utf8_edit_preserves_other_evidence() {
    let files = r#"[{"filename":"tool.sh","status":"added","additions":2,"deletions":0}]"#;
    let header = b"diff --git a/tool.sh b/tool.sh\nnew file mode 100644\n@@ -0,0 +1,2 @@\n";
    for (body, expected) in [
        (b"+  # caf\xe9\n+echo new\n".as_slice(), Verdict::NoWidening),
        (
            b"+  # caf\xe9\n+echo 'contents: write'\n",
            Verdict::Widening(vec!["tool.sh: added grant: echo 'contents: write'".into()]),
        ),
        (
            b"+caf\xe9\n+echo 'contents: write'\n",
            Verdict::Widening(vec!["tool.sh: added grant: echo 'contents: write'".into()]),
        ),
    ] {
        let dir = tempdir().unwrap();
        let diff = [header.as_slice(), body].concat();
        assert_eq!(verb_with_bytes(dir.path(), files, Some(&diff), None), expected);
    }
}

#[cfg(unix)]
#[test]
fn a_non_utf8_addition_can_keep_a_restriction_in_the_same_file() {
    let files = r#"[{"filename":"tool.sh","status":"modified","additions":1,"deletions":1}]"#;
    let diff = b"diff --git a/tool.sh b/tool.sh\n@@ -1 +1 @@\n\
                 -permissions: read\n+permissions: read # caf\xe9\n";
    let dir = tempdir().unwrap();
    assert!(matches!(
        verb_with_bytes(dir.path(), files, Some(diff), None),
        Verdict::Unreadable(why) if why.contains("tool.sh") && why.contains("non-UTF-8")
    ));
}

#[cfg(unix)]
fn move_files(display: &str, inline_source: bool, inline_dest: bool) -> serde_json::Value {
    serde_json::json!([
        {"filename":"source.sh", "status":"removed", "additions":0, "deletions":1,
         "patch":inline_source.then(|| format!("@@ -1 +0,0 @@\n-{display}\n"))},
        {"filename":"dest.sh", "status":"added", "additions":1, "deletions":0,
         "patch":inline_dest.then(|| format!("@@ -0,0 +1 @@\n+{display}\n"))},
    ])
}

#[cfg(unix)]
fn move_verdict(files: &serde_json::Value, source: &[u8], dest: Option<&[u8]>) -> Verdict {
    let diff = dest.map(|dest| {
        [
            b"diff --git a/source.sh b/source.sh\ndeleted file mode 100644\n@@ -1 +0,0 @@\n-",
            source,
            b"\ndiff --git a/dest.sh b/dest.sh\nnew file mode 100644\n@@ -0,0 +1 @@\n+",
            dest,
            b"\n",
        ]
        .concat()
    });
    let dir = tempdir().unwrap();
    verb_with_bytes(dir.path(), &files.to_string(), diff.as_deref(), None)
}

#[cfg(unix)]
#[test]
fn a_colored_line_move_is_independent_of_inline_patch_availability() {
    const DISPLAY: &str = "echo '^[[31m contents: write'";
    const RAW: &[u8] = b"echo '\x1b[31m contents: write'";
    for inline_source in [true, false] {
        for inline_dest in [true, false] {
            let files = move_files(DISPLAY, inline_source, inline_dest);
            assert_eq!(move_verdict(&files, RAW, Some(RAW)), Verdict::NoWidening);
        }
    }
    // Literal caret notation and an actual escape can render identically in inline patches.
    assert_eq!(
        move_verdict(&move_files(DISPLAY, true, false), RAW, Some(DISPLAY.as_bytes())),
        Verdict::Widening(vec![format!("dest.sh: added grant: {DISPLAY}")])
    );
    let mut files = move_files(DISPLAY, true, true);
    assert!(matches!(
        move_verdict(&files, RAW, None), Verdict::Unreadable(why)
        if why.contains("dest.sh") && why.contains("HTTP 502")
    ));
    files.as_array_mut().unwrap().push(serde_json::json!({
        "filename":"independent.sh", "status":"added", "additions":1, "deletions":0,
        "patch":"@@ -0,0 +1 @@\n+echo 'issues: write'\n",
    }));
    assert_eq!(
        move_verdict(&files, RAW, None),
        Verdict::Widening(vec!["independent.sh: added grant: echo 'issues: write'".into()]),
    );
}

#[cfg(unix)]
#[test]
fn a_latin1_line_move_is_independent_of_inline_patch_availability() {
    const DISPLAY: &str = "echo 'caf\u{fffd} contents: write'";
    const RAW: &[u8] = b"echo 'caf\xe9 contents: write'";
    for inline_source in [false, true] {
        for inline_dest in [false, true] {
            let files = move_files(DISPLAY, inline_source, inline_dest);
            assert_eq!(
                move_verdict(&files, RAW, Some(RAW)),
                Verdict::NoWidening,
                "inline source: {inline_source}, inline destination: {inline_dest}"
            );
            // A literal UTF-8 replacement character is distinct from the original byte.
            assert_eq!(
                move_verdict(&files, RAW, Some(DISPLAY.as_bytes())),
                Verdict::Widening(vec![format!("dest.sh: added grant: {DISPLAY}")])
            );
            // Neither different non-UTF-8 bytes nor a missing comparison prove identity.
            assert!(matches!(
                move_verdict(&files, RAW, Some(b"echo 'caf\xe8 contents: write'")),
                Verdict::Unreadable(_)
            ));
            assert!(matches!(
                move_verdict(&files, RAW, None),
                Verdict::Unreadable(why) if why.contains("HTTP 502")
            ));
        }
    }
    // The source bytes alone cannot resolve the destination's inline rendering.
    let files = move_files(DISPLAY, false, true);
    let diff = [
        b"diff --git a/source.sh b/source.sh\ndeleted file mode 100644\n@@ -1 +0,0 @@\n-",
        RAW,
        b"\n",
    ]
    .concat();
    let dir = tempdir().unwrap();
    assert!(matches!(
        verb_with_bytes(dir.path(), &files.to_string(), Some(&diff), None),
        Verdict::Unreadable(why) if why.contains("dest.sh") && why.contains("no section")
    ));
}

#[cfg(unix)]
#[test]
fn recovery_requires_complete_hunks_and_matching_file_totals() {
    const FILE: &str =
        r#"[{"filename":"tool.sh","status":"modified","additions":1,"deletions":1}]"#;
    const HEADER: &str = "diff --git a/tool.sh b/tool.sh\n--- a/tool.sh\n+++ b/tool.sh\n";
    // The first hunk has all the advertised edits but lacks its context line.
    // The second diff ends on a hunk boundary before all advertised edits arrive.
    for (hunks, reason) in [
        ("@@ -1,2 +1,2 @@\n-a\n+b\n", "ends before the last hunk is complete"),
        ("@@ -1 +0,0 @@\n-a\n", "contains +0/-1 lines, expected +1/-1 from the file list"),
        ("@@ -1 +1 @@\n-a\n+b", "ends in the middle of a hunk line"),
        ("@@ -1 +1 @@\n-a\n+b\n extra\n", "contains an invalid hunk body"),
        ("@@ -1,2 +1,2 @@\n-a\n+b\n@@ -5 +5 @@\n tail\n", "contains an incomplete hunk"),
        ("@@ -1 +1\n-a\n+b\n", "contains an invalid hunk header"),
    ] {
        let dir = tempdir().unwrap();
        assert_eq!(
            verb(dir.path(), FILE, Some(&format!("{HEADER}{hunks}")), None),
            Verdict::Unreadable(format!(
                "tool.sh: the complete diff {MERGE_BASE}...{HEAD} {reason}"
            ))
        );
    }
    let dir = tempdir().unwrap();
    let missing_total = r#"[{"filename":"tool.sh","status":"modified","deletions":1}]"#;
    let diff = format!("{HEADER}@@ -1 +1 @@\n-a\n+b\n");
    assert!(
        matches!(verb(dir.path(), missing_total, Some(&diff), None), Verdict::Unreadable(why) if why.contains("file-list additions and deletions"))
    );
}

#[cfg(unix)]
#[test]
fn hunkless_recovery_requires_content_identity() {
    let complete = concat!(
        "diff --git a/mode.sh b/mode.sh\nold mode 100644\nnew mode 100755\n",
        "diff --git a/old.sh b/new.sh\nsimilarity index 100%\nrename from old.sh\nrename to new.sh\n",
        "diff --git a/gone.sh b/gone.sh\ndeleted file mode 100644\n",
        "diff --git a/empty.sh b/empty.sh\nnew file mode 100644\n",
    );
    let mut files = vec![
        serde_json::json!({"filename":"mode.sh", "status":"modified", "additions":0, "deletions":0}),
        serde_json::json!({"filename":"new.sh", "previous_filename":"old.sh", "status":"renamed",
                           "additions":0, "deletions":0}),
        serde_json::json!({"filename":"gone.sh", "status":"removed", "additions":0, "deletions":0}),
        serde_json::json!({"filename":"empty.sh", "status":"added", "additions":0, "deletions":0}),
    ];
    let empty = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";
    let tree = |entries: &[(&str, &str)]| {
        let entries: Vec<_> = entries
            .iter()
            .map(|(path, sha)| serde_json::json!({"path":path, "sha":sha, "type":"blob"}))
            .collect();
        serde_json::json!({"truncated":false, "tree":entries}).to_string()
    };
    let dir = tempdir().unwrap();
    std::fs::write(
        dir.path().join("base-tree.json"),
        tree(&[
            ("mode.sh", BASE),
            ("old.sh", BASE),
            ("gone.sh", empty),
            ("tool.sh", BASE),
        ]),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("head-tree.json"),
        tree(&[
            ("mode.sh", BASE),
            ("new.sh", BASE),
            ("empty.sh", empty),
            ("tool.sh", HEAD),
        ]),
    )
    .unwrap();
    assert_eq!(
        verb(dir.path(), &serde_json::to_string(&files).unwrap(), Some(complete), None),
        Verdict::NoWidening
    );
    let argv = std::fs::read_to_string(dir.path().join("argv.log")).unwrap();
    assert_eq!(
        argv.lines()
            .filter(|line| line.contains("/git/trees/"))
            .count(),
        2
    );

    let incomplete =
        format!("{complete}diff --git a/tool.sh b/tool.sh\nindex abcdef0..abcdef1 100644\n");
    files.push(serde_json::json!({"filename":"tool.sh", "status":"modified", "additions":0, "deletions":0}));
    assert_eq!(
        verb(dir.path(), &serde_json::to_string(&files).unwrap(), Some(&incomplete), None),
        Verdict::Unreadable(format!(
            "tool.sh: the complete diff {MERGE_BASE}...{HEAD} has no text hunks for changed file contents"
        ))
    );
}

#[cfg(unix)]
#[test]
fn hunkless_renames_verify_leaf_type_and_id_in_both_tree_lookups() {
    const SUBTREE: &str = "5555555555555555555555555555555555555555";
    let files = r#"[{"filename":"runtime/new tool.sh","previous_filename":"runtime/old tool.sh",
                    "status":"renamed","additions":0,"deletions":0}]"#;
    let diff = "diff --git a/runtime/old tool.sh b/runtime/new tool.sh\n\
                similarity index 100%\nrename from runtime/old tool.sh\nrename to runtime/new tool.sh\n";
    let dir = tempdir().unwrap();
    let write = |file: &str, tree: serde_json::Value| {
        std::fs::write(dir.path().join(file), tree.to_string()).unwrap();
    };
    write("base-tree.json", serde_json::json!({"truncated":true, "tree":[]}));
    write(
        &format!("tree-{MERGE_BASE}.json"),
        serde_json::json!({"truncated":false, "tree":[
            {"path":"runtime","type":"tree","sha":SUBTREE}
        ]}),
    );
    for kind in ["blob", "commit"] {
        write(
            &format!("tree-{SUBTREE}.json"),
            serde_json::json!({"truncated":false, "tree":[
                {"path":"old tool.sh","type":kind,"sha":BASE}
            ]}),
        );
        for (new_kind, sha) in [(kind, BASE), (kind, HEAD), ("tree", BASE)] {
            write(
                "head-tree.json",
                serde_json::json!({"truncated":false, "tree":[
                    {"path":"runtime/new tool.sh","type":new_kind,"sha":sha}
                ]}),
            );
            let verdict = verb(dir.path(), files, Some(diff), None);
            if new_kind == kind && sha == BASE {
                assert_eq!(verdict, Verdict::NoWidening);
            } else {
                assert!(
                    matches!(verdict, Verdict::Unreadable(why) if why.contains("runtime/new tool.sh"))
                );
            }
        }
        // A gitlink may point outside the repository. Its object type still has to match.
        let other_kind = if kind == "blob" { "commit" } else { "blob" };
        write(
            "head-tree.json",
            serde_json::json!({"truncated":false, "tree":[
                {"path":"runtime/new tool.sh","type":other_kind,"sha":BASE}
            ]}),
        );
        assert!(matches!(verb(dir.path(), files, Some(diff), None), Verdict::Unreadable(_)));
    }
}

#[cfg(unix)]
#[test]
fn a_base_change_invalidates_the_pinned_comparison() {
    let diff = hook_diff("echo 'permissions: write-all'");
    let dir = tempdir().unwrap();
    assert!(matches!(verb(dir.path(), HOOK_ENTRY, Some(&diff), None), Verdict::Widening(_)));
    let dir = tempdir().unwrap();
    assert_eq!(
        verb(dir.path(), HOOK_ENTRY, Some(&diff), Some((HEAD, MOVED))),
        Verdict::Unreadable(format!("the PR base moved while reading: {BASE} -> {MOVED}"))
    );
}

#[cfg(unix)]
#[test]
fn a_type_change_recovers_the_section_for_each_file_list_entry() {
    const PATH: &str = "scripts/tool";
    let removed = format!(
        "diff --git a/{PATH} b/{PATH}\ndeleted file mode 120000\n--- a/{PATH}\n+++ /dev/null\n\
         @@ -1 +0,0 @@\n-target\n\\ No newline at end of file\n"
    );
    let added = format!(
        "diff --git a/{PATH} b/{PATH}\nnew file mode 100755\n--- /dev/null\n+++ b/{PATH}\n\
         @@ -0,0 +1 @@\n+permissions: write-all\n"
    );
    let files = serde_json::json!([
        {"filename":PATH, "status":"removed", "additions":0, "deletions":1},
        {"filename":PATH, "status":"added", "additions":1, "deletions":0}
    ]);
    for diff in [format!("{removed}{added}"), format!("{added}{removed}")] {
        let dir = tempdir().unwrap();
        assert_eq!(
            verb(dir.path(), &files.to_string(), Some(&diff), None),
            Verdict::Widening(vec![format!("{PATH}: added grant: permissions: write-all")])
        );
    }
    // A missing side, or two sections claiming the same side, cannot identify the addition.
    for diff in [removed.clone(), format!("{removed}{added}{added}")] {
        let dir = tempdir().unwrap();
        let result = verb(dir.path(), &files.to_string(), Some(&diff), None);
        assert!(matches!(&result, Verdict::Unreadable(why) if why.contains(PATH)), "{result:?}");
    }
}

#[cfg(unix)]
#[test]
fn evidence_that_cannot_be_recovered_defers_with_an_actionable_reason() {
    const TOOL: &str = r#"[{"filename":"scripts/tool","status":"modified"}]"#;
    let binary = "diff --git a/scripts/tool b/scripts/tool\nindex abc..def 100644\n\
                  Binary files a/scripts/tool and b/scripts/tool differ\n";
    let elsewhere = "diff --git a/other.sh b/other.sh\n@@ -1 +1 @@\n-a\n+b\n";
    let named = format!("scripts/tool: the complete diff {MERGE_BASE}...{HEAD}");
    for (diff, expected) in [
        (None, format!("{named} could not be read: forge read of `repos/acme/widgets/compare/{MERGE_BASE}...{HEAD}` failed: gh exited with status 1: gh: Resource not accessible (HTTP 502)")),
        (Some(binary), format!("{named} holds a binary diff for it")),
        (Some(elsewhere), format!("{named} has no section for it")),
    ] {
        let dir = tempdir().unwrap();
        assert_eq!(verb(dir.path(), TOOL, diff, None), Verdict::Unreadable(expected));
    }
    // A head that moves while the evidence is read.
    let dir = tempdir().unwrap();
    assert_eq!(
        verb(dir.path(), TOOL, Some(binary), Some((MOVED, BASE))),
        Verdict::Unreadable(format!("the PR head moved while reading: {MOVED}"))
    );
    // A proven widening elsewhere still wins while the head stays current.
    let dir = tempdir().unwrap();
    let files = concat!(
        r#"[{"filename":"scripts/tool","status":"modified","deletions":0},"#,
        r#"{"filename":"src/token.rs","status":"modified","patch":"@@\n+  \"contents\": \"write\",\n"}]"#
    );
    assert_eq!(
        verb(dir.path(), files, None, None),
        Verdict::Widening(vec!["src/token.rs: added grant: \"contents\": \"write\",".into()])
    );
}

#[test]
fn a_latin1_comment_does_not_hide_a_proven_grant_or_removed_restriction() {
    let patch = b"@@ -0,0 +1 @@\n+X='{\"contents\":\"write\"}' # caf\xe9\n";
    let edits = EditLines::read(patch, false);
    assert_eq!(edits.added.len(), 1);
    assert!(edits.added[0].proven_in_lossy(false, &[]).is_some());
    let patch = b"@@ -1 +0,0 @@\n-permissions=read # caf\xe9\n";
    let edits = EditLines::read(patch, false);
    assert_eq!(edits.removed.len(), 1);
    assert!(edits.removed[0]
        .proven_in_lossy(true, &edits.added)
        .is_some());
    // Latin-1 text without a grant proves nothing.
    let edits = EditLines::read(b"+echo 'caf\xe9'\n", false);
    assert!(edits.added[0].proven_in_lossy(false, &[]).is_none());
}

#[test]
fn a_crlf_to_lf_change_of_a_latin1_line_compares_equal() {
    let a = EditLines::read(b"-echo 'caf\xe9'\r\n+echo 'caf\xe9'\n", false);
    assert_eq!(a.added[0].bytes(), a.removed[0].bytes());
}

// ---- AWS IAM policy documents (#17763)

const READ: &str = r#"{"Sid":"Read","Effect":"Allow","Action":["s3:GetObject","s3:ListBucket"],"Resource":["arn:aws:s3:::b/*","arn:aws:s3:::b"]}"#;
const DENY: &str =
    r#"{"Sid":"NoLogs","Effect":"Deny","Action":"s3:*","NotResource":"arn:aws:s3:::b/logs/*"}"#;
const RESTRICTED: &str = r#"{"Effect":"Allow","Action":"s3:*","Resource":"*","Condition":{"StringEquals":{"aws:RequestedRegion":["us-east-1"],"aws:username":["alice"]}}}"#;
const TRUST: &str = r#"{"Effect":"Allow","Principal":{"AWS":"arn:aws:iam::111111111111:role/a"},"Action":"sts:AssumeRole"}"#;

fn policy(statements: &str) -> String {
    format!(r#"{{"Version":"2012-10-17","Statement":[{statements}]}}"#)
}

/// Decide one modified file from its base and head text.
fn amended(file: &str, base: &str, head: &str) -> Verdict {
    let list = entries(serde_json::json!([
        {"filename": file, "status": "modified", "patch": "@@\n+x\n"}
    ]));
    let (base, head) = (base.to_string(), head.to_string());
    decide_files(&list, move |_| Ok(base.clone()), move |_| Ok(head.clone()), no_recovery)
}

fn iam_widens(file: &str, base: &str, head: &str) -> String {
    match amended(file, base, head) {
        Verdict::Widening(reasons) => reasons.join("; "),
        other => {
            panic!("expected a widening of {file}, got {other:?}\n  base: {base}\n  head: {head}")
        }
    }
}

fn iam_unreadable(file: &str, base: &str, head: &str) -> String {
    match amended(file, base, head) {
        Verdict::Unreadable(why) => why,
        other => panic!(
            "expected the unreadable on {file}, got {other:?}\n  base: {base}\n  head: {head}"
        ),
    }
}

#[test]
fn an_added_allow_action_or_resource_widens_naming_the_file() {
    let file = "infra/policy.json";
    let more = READ.replace(r#""s3:ListBucket"]"#, r#""s3:ListBucket","s3:PutObject"]"#);
    assert_eq!(
        iam_widens(file, &policy(READ), &policy(&more)),
        "infra/policy.json: IAM Allow statement at / widened: the head names `Action` \
         `s3:putobject` the base does not"
    );
    assert_eq!(
        iam_widens(
            file,
            &policy(READ),
            &policy(
                &READ.replace(r#""arn:aws:s3:::b"]"#, r#""arn:aws:s3:::b","arn:aws:s3:::c/*"]"#)
            )
        ),
        "infra/policy.json: IAM Allow statement at / widened: the head names `Resource` \
         `arn:aws:s3:::c/*` the base does not"
    );
    // A wider pattern, a new statement, an exclusion removed.
    assert_eq!(
        iam_widens(file, &policy(READ), &policy(&READ.replace("s3:GetObject", "s3:Get*"))),
        "infra/policy.json: IAM Allow statement at / widened: the head names `Action` `s3:get*` \
         the base does not"
    );
    assert_eq!(
        iam_widens(file, &policy(READ), &policy(&format!("{READ},{RESTRICTED}"))),
        "infra/policy.json: IAM Allow statement at / widened: the head names `Action` `s3:*` the \
         base does not"
    );
    let except = r#"{"Effect":"Allow","NotAction":["iam:*","kms:*"],"Resource":"*"}"#;
    assert_eq!(
        iam_widens(file, &policy(except), &policy(&except.replace(r#","kms:*""#, ""))),
        "infra/policy.json: IAM Allow statement at / widened: the head does not exclude `kms:*` \
         under `NotAction`, the base does"
    );
    // Narrowing: an action or a resource removed from an `Allow`, an exclusion or a condition
    // added.
    for narrower in [
        READ.replace(r#","s3:ListBucket""#, ""),
        READ.replace(r#","arn:aws:s3:::b""#, ""),
        READ.replace(
            r#""arn:aws:s3:::b"]"#,
            r#""arn:aws:s3:::b"],"Condition":{"Bool":{"aws:SecureTransport":"true"}}"#,
        ),
    ] {
        assert_eq!(
            amended(file, &policy(READ), &policy(&narrower)),
            Verdict::NoWidening,
            "{narrower}"
        );
    }
    assert_eq!(
        amended(
            file,
            &policy(except),
            &policy(&except.replace(r#""iam:*""#, r#""iam:*","sts:*""#))
        ),
        Verdict::NoWidening
    );
    // An `Allow` removed or turned into a `Deny` narrows.
    assert_eq!(
        amended(file, &policy(&format!("{READ},{RESTRICTED}")), &policy(READ)),
        Verdict::NoWidening
    );
    assert_eq!(
        amended(file, &policy(READ), &policy(&READ.replace("Allow", "Deny"))),
        Verdict::NoWidening
    );
    assert_eq!(amended(file, &policy(READ), &policy("")), Verdict::NoWidening);
}

#[test]
fn a_narrowed_or_removed_deny_widens() {
    let file = "infra/policy.json";
    let base = policy(&format!("{READ},{DENY}"));
    // An entry added to a `Deny`'s `NotResource` or `NotAction`: less denied.
    let exempted = base.replace(
        r#""NotResource":"arn:aws:s3:::b/logs/*""#,
        r#""NotResource":["arn:aws:s3:::b/logs/*","arn:aws:s3:::b/public/*"]"#,
    );
    assert_eq!(
        iam_widens(file, &base, &exempted),
        "infra/policy.json: IAM Deny statement at / narrowed: the base does not exclude \
         `arn:aws:s3:::b/public/*` under `NotResource`, the head does"
    );
    let no_iam = r#"{"Sid":"NoIam","Effect":"Deny","NotAction":["iam:*"],"Resource":"*"}"#;
    let with_no_iam = policy(&format!("{READ},{no_iam}"));
    assert_eq!(
        iam_widens(file, &with_no_iam, &with_no_iam.replace(r#""iam:*"]"#, r#""iam:*","sts:*"]"#)),
        "infra/policy.json: IAM Deny statement at / narrowed: the base does not exclude `sts:*` \
         under `NotAction`, the head does"
    );
    // The `Deny` removed, or narrowed to fewer actions.
    assert_eq!(
        iam_widens(file, &base, &policy(READ)),
        "infra/policy.json: IAM Deny statement at / narrowed: no head statement covers (Deny \
         `s3:*` on all resources but `arn:aws:s3:::b/logs/*`)"
    );
    assert_eq!(
        iam_widens(file, &base, &base.replace(r#""Action":"s3:*""#, r#""Action":"s3:Put*""#)),
        "infra/policy.json: IAM Deny statement at / narrowed: the base names `Action` `s3:*` the \
         head does not"
    );
    // A `Deny` made wider (a smaller exclusion, or none), or a `Deny` added, narrows.
    for wider in [
        base.replace("b/logs/*", "b/logs/exact"),
        base.replace(r#","NotResource":"arn:aws:s3:::b/logs/*""#, r#","Resource":"*""#),
    ] {
        assert_eq!(amended(file, &base, &wider), Verdict::NoWidening, "{wider}");
    }
    assert_eq!(amended(file, &policy(READ), &base), Verdict::NoWidening);
    assert_eq!(amended(file, &base, &base), Verdict::NoWidening);
    // A `Deny` tightened by a `Condition` covers less.
    let everywhere = r#"{"Sid":"NoLogs","Effect":"Deny","Action":"s3:*","Resource":"*"}"#;
    let tight = everywhere.replace(
        r#""Resource":"*""#,
        r#""Resource":"*","Condition":{"Bool":{"aws:SecureTransport":"false"}}"#,
    );
    assert_eq!(
        iam_widens(
            file,
            &policy(&format!("{READ},{everywhere}")),
            &policy(&format!("{READ},{tight}"))
        ),
        "infra/policy.json: IAM Deny statement at / narrowed: the base has no `Condition`, the \
         head does"
    );
}

#[test]
fn reordered_statements_and_lists_are_the_same_document() {
    let file = "infra/policy.json";
    let allow_all = r#"{"Sid":"All","Effect":"Allow","Action":"*","Resource":"*"}"#;
    let base = policy(&format!("{READ},{DENY},{allow_all}"));
    let reordered = policy(&format!(
        "{allow_all},{},{}",
        DENY.replace("NoLogs", "Renamed"),
        r#"{"Resource":["arn:aws:s3:::b","arn:aws:s3:::b/*"],"Effect":"Allow","Sid":"Read","Action":["s3:ListBucket","s3:GetObject"]}"#
    ));
    assert_eq!(amended(file, &base, &reordered), Verdict::NoWidening);
    // Action names ignore case, as IAM matches them.
    assert_eq!(
        amended(file, &policy(READ), &policy(&READ.replace("s3:GetObject", "s3:GETOBJECT"))),
        Verdict::NoWidening
    );
    // An `Allow` covered only by the union of two base statements is not proven covered, so
    // the operator sees it rather than the verb guessing.
    let list_only = READ
        .replace(r#""s3:GetObject","#, "")
        .replace("Read", "List");
    let split = policy(&format!(
        r#"{{"Effect":"Allow","Action":"s3:GetObject","Resource":["arn:aws:s3:::b/*","arn:aws:s3:::b"]}},{list_only}"#
    ));
    assert_eq!(
        iam_widens(file, &split, &policy(READ)),
        "infra/policy.json: IAM Allow statement at / widened: the head names `Action` \
         `s3:listbucket` the base does not"
    );
}

#[test]
fn effect_condition_and_principal_changes_do_not_pass() {
    let file = "infra/policy.json";
    // `Deny` -> `Allow`: the same actions are now granted, and no longer denied.
    let base = policy(&format!("{READ},{DENY}"));
    assert_eq!(
        iam_widens(file, &base, &policy(&format!("{READ},{}", DENY.replace("Deny", "Allow")))),
        "infra/policy.json: IAM Allow statement at / widened: the head names `Action` `s3:*` the \
         base does not; infra/policy.json: IAM Deny statement at / narrowed: no head statement \
         covers (Deny `s3:*` on all resources but `arn:aws:s3:::b/logs/*`)"
    );
    // A `Condition` removed, loosened, or losing a key.
    let bare = r#"{"Effect":"Allow","Action":"s3:*","Resource":"*"}"#;
    assert_eq!(
        iam_widens(file, &policy(RESTRICTED), &policy(bare)),
        "infra/policy.json: IAM Allow statement at / widened: the head has no `Condition`, the \
         base does"
    );
    assert_eq!(
        iam_widens(
            file,
            &policy(RESTRICTED),
            &policy(
                &RESTRICTED
                    .replace(r#""aws:username":["alice"]"#, r#""aws:username":["alice","bob"]"#)
            )
        ),
        "infra/policy.json: IAM Allow statement at / widened: the head's `Condition` \
         `StringEquals aws:username` admits `bob`, the base's does not"
    );
    assert_eq!(
        iam_widens(
            file,
            &policy(RESTRICTED),
            &policy(&RESTRICTED.replace(r#""aws:RequestedRegion":["us-east-1"],"#, ""))
        ),
        "infra/policy.json: IAM Allow statement at / widened: the head's `Condition` lacks \
         `StringEquals aws:requestedregion`, which the base has"
    );
    let not_bob = r#"{"Effect":"Allow","Action":"s3:*","Resource":"*","Condition":{"StringNotEquals":{"aws:username":["bob"]}}}"#;
    assert_eq!(
        iam_widens(file, &policy(not_bob), &policy(&not_bob.replace(r#"["bob"]"#, "[]"))),
        "infra/policy.json: IAM Allow statement at / widened: the base's `Condition` \
         `StringNotEquals aws:username` excludes `bob`, the head's does not"
    );
    // Tightening a `Condition` on an `Allow` narrows, and so does a negative operator
    // excluding more.
    for tighter in [
        RESTRICTED.replace(r#""aws:username":["alice"]"#, r#""aws:username":[]"#),
        RESTRICTED.replace(
            r#""aws:username":["alice"]}"#,
            r#""aws:username":["alice"],"aws:SourceIp":["10.0.0.0/8"]}"#,
        ),
    ] {
        assert_eq!(
            amended(file, &policy(RESTRICTED), &policy(&tighter)),
            Verdict::NoWidening,
            "{tighter}"
        );
    }
    assert_eq!(
        amended(
            file,
            &policy(not_bob),
            &policy(&not_bob.replace(r#"["bob"]"#, r#"["bob","mallory"]"#))
        ),
        Verdict::NoWidening
    );
    // A `Principal` added to a trust policy, or a kind of principal it did not have.
    let second = TRUST.replace(
        r#"{"AWS":"arn:aws:iam::111111111111:role/a"}"#,
        r#"{"AWS":["arn:aws:iam::111111111111:role/a","arn:aws:iam::111111111111:role/b"]}"#,
    );
    assert_eq!(
        iam_widens(file, &policy(TRUST), &policy(&second)),
        "infra/policy.json: IAM Allow statement at / widened: the head names principal \
         `AWS:arn:aws:iam::111111111111:role/b` the base does not"
    );
    assert_eq!(
        iam_widens(
            file,
            &policy(TRUST),
            &policy(&TRUST.replace(r#"{"AWS":"#, r#"{"Service":"ecs-tasks.amazonaws.com","AWS":"#))
        ),
        "infra/policy.json: IAM Allow statement at / widened: the head names principal \
         `Service:ecs-tasks.amazonaws.com` the base does not"
    );
    let anyone = TRUST.replace(r#"{"AWS":"arn:aws:iam::111111111111:role/a"}"#, r#""*""#);
    assert_eq!(
        iam_widens(file, &policy(TRUST), &policy(&anyone)),
        "infra/policy.json: IAM Allow statement at / widened: the head names principal `*` the \
         base does not"
    );
    assert_eq!(amended(file, &policy(&anyone), &policy(TRUST)), Verdict::NoWidening);
    // A narrower trust policy, and every principal of a kind for one.
    assert_eq!(amended(file, &policy(&second), &policy(TRUST)), Verdict::NoWidening);
    let account = TRUST.replace(r#"{"AWS":"arn:aws:iam::111111111111:role/a"}"#, r#"{"AWS":"*"}"#);
    assert_eq!(amended(file, &policy(&anyone), &policy(&account)), Verdict::NoWidening);
    assert_eq!(amended(file, &policy(&account), &policy(TRUST)), Verdict::NoWidening);
}

#[test]
fn iam_this_verb_cannot_evaluate_is_unreadable_not_clean() {
    let file = "infra/policy.json";
    let unreadable = |base: &str, head: &str, why: &str| {
        let got = amended(file, &policy(base), &policy(head));
        assert!(
            matches!(&got, Verdict::Unreadable(reason) if reason.starts_with(&format!("{file}: an IAM Allow statement at / cannot be compared: ")) && reason.ends_with(why)),
            "{got:?}"
        );
    };
    // Naming what was excluded, and the other way round.
    let all = r#"{"Effect":"Allow","Action":"s3:*","Resource":"*"}"#;
    let except = r#"{"Effect":"Allow","NotAction":["iam:*"],"Resource":"*"}"#;
    unreadable(all, except, "one side names `Action` where the other excludes `NotAction`");
    unreadable(except, all, "one side names `Action` where the other excludes `NotAction`");
    // Everything is covered by a statement naming everything.
    assert_eq!(
        amended(
            file,
            &policy(r#"{"Effect":"Allow","Action":"*","Resource":"*"}"#),
            &policy(except)
        ),
        Verdict::NoWidening
    );
    // A condition operator that orders, or one this verb does not know.
    let dated = |date: &str| {
        format!(
            r#"{{"Effect":"Allow","Action":"s3:*","Resource":"*","Condition":{{"DateLessThan":{{"aws:CurrentTime":"{date}"}}}}}}"#
        )
    };
    unreadable(
        &dated("2025-01-01"),
        &dated("2026-01-01"),
        "the value of `Condition` `DateLessThan aws:currenttime` changed, and which value is \
         wider is not read",
    );
    let odd = |v: &str| {
        format!(
            r#"{{"Effect":"Allow","Action":"s3:*","Resource":"*","Condition":{{"StringFrobnicate":{{"k":"{v}"}}}}}}"#
        )
    };
    unreadable(&odd("v"), &odd("w"), "condition operator `StringFrobnicate` is not evaluated");
    // A `Principal` or a `Resource` on one side only.
    let role = r#"{"Effect":"Allow","Principal":{"AWS":"arn:aws:iam::111111111111:role/a"},"Action":"s3:*","Resource":"*"}"#;
    unreadable(
        all,
        role,
        "one side names a `Principal` and the other does not (the head versus the base)",
    );
    let with_resource = format!("{},\"Resource\":\"*\"}}", TRUST.strip_suffix('}').unwrap());
    unreadable(TRUST, &with_resource, "one side names a `Resource` and the other does not");
    // A value this verb cannot read as written: identical is the same, changed is not read.
    let computed = |arn: &str| {
        format!(
            r#"{{"Effect":"Allow","Action":["s3:GetObject"],"Resource":[{{"Fn::If":["Cond","arn:aws:s3:::a/*","{arn}"]}}]}}"#
        )
    };
    assert_eq!(
        amended(
            file,
            &policy(&computed("arn:aws:s3:::b/*")),
            &policy(&computed("arn:aws:s3:::b/*"))
        ),
        Verdict::NoWidening
    );
    unreadable(
        &computed("arn:aws:s3:::b/*"),
        &computed("arn:aws:s3:::c/*"),
        "a value this verb cannot read as written differs",
    );
    // A statement AWS would reject: a policy it rejects grants nothing, which is not weighed.
    for broken in [
        r#"{"Effect":"Maybe","Action":"s3:*","Resource":"*"}"#,
        r#"{"Effect":"Allow","Resource":"*"}"#,
        r#"{"Effect":"Allow","Action":"s3:*","Resources":"*"}"#,
        r#"{"Effect":"Allow","Action":"s3:*","NotAction":"iam:*","Resource":"*"}"#,
        r#"{"Effect":"Deny","NotPrincipal":{"AWS":"*"},"Principal":{"AWS":"*"},"Action":"s3:*","Resource":"*"}"#,
        r#"{"Effect":"Allow","Action":{"Fn::GetAtt":"A.B"},"Resource":"*","Condition":true}"#,
    ] {
        assert!(config_grants(&policy(broken)).is_err(), "{broken}");
    }
    // A statement is recognized in any case and read only as AWS spells it: `ALLOW` is no
    // `Effect`, and neither `effect` nor `aws` is an element of AWS's.
    for odd_case in [
        r#"{"effect":"allow","action":"s3:*","resource":"*"}"#,
        r#"{"Effect":"ALLOW","Action":"s3:*","Resource":"*"}"#,
        r#"{"Effect":"Allow ","Action":"s3:*","Resource":"*"}"#,
        r#"{"Effect":"Allow","Action":"s3:*","Resource":"*","Principal":{"aws":"*"}}"#,
    ] {
        assert!(config_grants(&policy(odd_case)).is_err(), "{odd_case}");
        assert!(
            matches!(amended(file, &policy(odd_case), &policy(odd_case)), Verdict::Unreadable(_)),
            "{odd_case}"
        );
    }
    // A list read as statements holds nothing else.
    assert!(config_grants(
        r#"{"Statement":[{"Effect":"Allow","Action":"s3:*","Resource":"*"},"x"]}"#
    )
    .is_err());
    // A `Statement` that is not IAM at all is not read.
    for not_a_policy in [
        r#"{"Statement":"SELECT 1"}"#,
        r#"{"Statement":7}"#,
        r#"{"Statement":["a"]}"#,
        r#"{"Statement":[]}"#,
        r#"{"Statement":{}}"#,
        r#"{"Statement":[{}]}"#,
        r#"{"Statement":[{"Action":"s3:*","Resource":"*"}]}"#,
        r#"{"Statement":[{"Action":"s3:*"}]}"#,
        r#"{"statement":{"sql":"SELECT 1","effect":1}}"#,
    ] {
        assert!(
            config_grants(not_a_policy)
                .unwrap_or_else(|e| panic!("{e}: {not_a_policy}"))
                .iam
                .is_empty(),
            "{not_a_policy}"
        );
    }
    assert_eq!(
        amended(file, r#"{"Statement":"SELECT 1"}"#, r#"{"Statement":"SELECT 2"}"#),
        Verdict::NoWidening
    );
    // End to end: the broken side is named.
    assert_eq!(
        amended(file, &policy(READ), &policy(r#"{"Effect":"Maybe","Action":"s3:*"}"#)),
        Verdict::Unreadable(
            "infra/policy.json at the head: IAM statement [0] has no `Effect` of `Allow` or `Deny`"
                .into(),
        )
    );
    // A JSON / YAML file with no IAM policy content keeps today's verdict.
    assert_eq!(amended(file, r#"{"name":"a"}"#, r#"{"name":"b"}"#), Verdict::NoWidening);
    assert_eq!(
        amended(
            "infra/.claude/settings.json",
            r#"{"permissions":{"allow":["Bash(ls)"],"deny":[]}}"#,
            r#"{"permissions":{"allow":["Bash(ls)"]}}"#,
        ),
        Verdict::NoWidening
    );
    assert_eq!(
        amended(
            "infra/.claude/settings.json",
            r#"{"permissions":{"allow":["Bash(ls)"]}}"#,
            r#"{"permissions":{"allow":["Bash(ls)"],"deny":[]}}"#,
        ),
        Verdict::NoWidening
    );
    // A template of a policy document this verb cannot parse.
    let templated = "{{ if .Values.policy }}\nStatement:\n  - Effect: Allow\n    Action: s3:*\n    Resource: '*'\n{{ end }}\n";
    assert_eq!(
        amended("infra/policy.yaml", templated, &templated.replace("s3:*", "s3:Get*")),
        Verdict::Unreadable("infra/policy.yaml at the merge base: unparseable YAML/JSON".into())
    );
}

#[test]
fn a_file_that_merely_names_an_effect_keeps_todays_verdict() {
    // A dependency named `effect`, and a name ending in it, are not IAM: the file still
    // parses, and holds no policy.
    let lock = |version: &str| {
        format!(
            "{{\n  \"name\": \"app\",\n  \"dependencies\": {{\n    \"@radix-ui/react-use-layout-effect\": \"{version}\",\n    \"effect\": \"{version}\"\n  }}\n}}\n"
        )
    };
    let file = "quickstarts/webapp/package-lock.json";
    assert_eq!(amended(file, &lock("1.1.4"), &lock("1.2.0")), Verdict::NoWidening);
    assert!(config_grants(&lock("1")).unwrap().iam.is_empty());
    // Too large to read is the same for a file that names an IAM key as for any other.
    let huge = format!("{{\"statement\": \"{}\"}}", "x".repeat(MAX_BYTES));
    assert!(config_grants(&huge).unwrap().unparsed.is_some());
    // A file with a grant key and a YAML tag, but no IAM key, is read as strictly as before.
    assert!(config_grants("permissions: !Ref something\n").is_err());
}

#[test]
fn condition_values_are_patterns_only_for_the_like_operators() {
    let file = "infra/policy.json";
    let with = |operator: &str, value: &str| {
        format!(
            r#"{{"Effect":"Allow","Action":"s3:*","Resource":"*","Condition":{{"{operator}":{{"aws:username":"{value}"}}}}}}"#
        )
    };
    // `StringEquals` matches the literal `a*`, which covers nothing else.
    assert_eq!(
        iam_widens(
            file,
            &policy(&with("StringEquals", "a*")),
            &policy(&with("StringEquals", "abc"))
        ),
        "infra/policy.json: IAM Allow statement at / widened: the head's `Condition` \
         `StringEquals aws:username` admits `abc`, the base's does not"
    );
    // `StringLike` matches a pattern: `a*` admits `abc`, so trading one for the other widens
    // in one direction and narrows in the other.
    assert_eq!(
        amended(file, &policy(&with("StringLike", "a*")), &policy(&with("StringLike", "abc"))),
        Verdict::NoWidening
    );
    assert_eq!(
        iam_widens(file, &policy(&with("StringLike", "abc")), &policy(&with("StringLike", "a*"))),
        "infra/policy.json: IAM Allow statement at / widened: the head's `Condition` \
         `StringLike aws:username` admits `a*`, the base's does not"
    );
    let deny = |value: &str| {
        format!(
            r#"{{"Effect":"Deny","Action":"s3:*","Resource":"*","Condition":{{"StringNotLike":{{"aws:username":"{value}"}}}}}}"#
        )
    };
    // A `Deny` for all but `a*` already denies `ab`, which a `Deny` for all but `abc` does not.
    assert_eq!(amended(file, &policy(&deny("a*")), &policy(&deny("abc"))), Verdict::NoWidening);
    assert_eq!(
        iam_widens(file, &policy(&deny("abc")), &policy(&deny("a*"))),
        "infra/policy.json: IAM Deny statement at / narrowed: the head's `Condition` \
         `StringNotLike aws:username` excludes `a*`, the base's does not"
    );
    // An operator is compared as AWS spells it, and an unknown one is not read.
    assert!(matches!(
        amended(
            file,
            &policy(&with("StringEqualsIfExists", "a")),
            &policy(&with("StringEquals", "a"))
        ),
        Verdict::Widening(_)
    ));
}

#[test]
fn a_cloudformation_template_with_intrinsic_tags_is_compared() {
    const TEMPLATE: &str = r#"Parameters:
  RoleName: {Type: String, Default: deploy}
  Extra: {Type: String, Default: kept}
Resources:
  Role:
    Type: AWS::IAM::Role
    Properties:
      RoleName: !Ref RoleName
      AssumeRolePolicyDocument:
        Statement:
          - Effect: Allow
            Principal:
              Service: !Sub "${AWS::Region}.amazonaws.com"
            Action: sts:AssumeRole
      Policies:
        - PolicyName: s3
          PolicyDocument:
            Statement:
              - Effect: Allow
                Action: [ACTIONS]
                Resource: !GetAtt Bucket.Arn
  Bucket: {Type: AWS::S3::Bucket}
"#;
    let stack = |actions: &str, extra: &str| {
        TEMPLATE
            .replace("ACTIONS", actions)
            .replace("Default: kept", &format!("Default: {extra}"))
    };
    let file = "infra/stack.yaml";
    // The template is not plain YAML: the strict reader rejects it, the tagged one reads it.
    assert!(parse_yaml(&stack("s3:GetObject", "kept")).is_err());
    assert!(config_grants(&stack("s3:GetObject", "kept")).is_ok());
    assert_eq!(
        iam_widens(
            file,
            &stack("s3:GetObject", "kept"),
            &stack("s3:GetObject, s3:PutObject", "kept")
        ),
        "infra/stack.yaml: IAM Allow statement at /Resources/Role/Properties/Policies[0]/PolicyDocument \
         widened: the head names `Action` `s3:putobject` the base does not"
    );
    // An intrinsic value is compared as written.
    assert_eq!(
        iam_widens(
            file,
            &stack("s3:GetObject", "kept"),
            &stack("s3:GetObject", "kept").replace("Bucket.Arn", "Other.Arn")
        ),
        "infra/stack.yaml: IAM Allow statement at /Resources/Role/Properties/Policies[0]/PolicyDocument \
         widened: the head names `Resource` `Other.Arn` the base does not"
    );
    // What an intrinsic computes is read from the rest of the file: with the document as it
    // was, any other change to the template is not read.
    assert_eq!(
        iam_unreadable(file, &stack("s3:GetObject", "kept"), &stack("s3:GetObject", "changed")),
        "infra/stack.yaml: an IAM statement names an intrinsic function or a variable whose value \
         is read from the rest of the file, which changed"
    );
    assert_eq!(
        amended(file, &stack("s3:GetObject", "kept"), &stack("s3:GetObject", "kept")),
        Verdict::NoWidening
    );
    // A template without IAM is read as before: its tags are not an error.
    let plain = |extra: &str| {
        format!(
            "Parameters:\n  RoleName: {{Type: String, Default: deploy}}\n  Extra: {{Type: String, Default: {extra}}}\nResources:\n  Role:\n    Type: AWS::IAM::Role\n    Properties:\n      RoleName: !Ref RoleName\n"
        )
    };
    assert_eq!(amended(file, &plain("kept"), &plain("changed")), Verdict::NoWidening);
    // A policy written out in full depends on nothing else in the file.
    let literal = |extra: &str| {
        format!(
            "Parameters:\n  Extra: {{Type: String, Default: {extra}}}\nResources:\n  Role:\n    Type: AWS::IAM::Role\n    Properties:\n      Policies:\n        - PolicyName: s3\n          PolicyDocument:\n            Statement:\n              - Effect: Allow\n                Action: [s3:GetObject]\n                Resource: arn:aws:s3:::b/*\n"
        )
    };
    assert_eq!(amended(file, &literal("kept"), &literal("changed")), Verdict::NoWidening);
    assert_eq!(
        amended(file, &literal("kept"), &literal("kept").replace("s3:GetObject]", "s3:GetObject, s3:PutObject]")),
        Verdict::Widening(vec![
            "infra/stack.yaml: IAM Allow statement at /Resources/Role/Properties/Policies[0]/PolicyDocument \
             widened: the head names `Action` `s3:putobject` the base does not"
                .into()
        ])
    );
}

#[test]
fn what_a_variable_or_a_long_form_intrinsic_computes_is_read_from_the_rest_of_the_file() {
    let file = "infra/stack.json";
    let template = |default: &str, resource: serde_json::Value| {
        serde_json::to_string(&serde_json::json!({
            "Parameters": {"Bucket": {"Type": "String", "Default": default}},
            "Resources": {
                "Role": {"Type": "AWS::IAM::Role", "Properties": {"Policies": [{
                    "PolicyName": "s3",
                    "PolicyDocument": {"Statement": [{
                        "Effect": "Allow",
                        "Action": ["s3:GetObject"],
                        "Resource": resource
                    }]}
                }]}},
                "Bucket": {"Type": "AWS::S3::Bucket"}
            }
        }))
        .unwrap()
    };
    // A variable in a value: the document is compared as written, and the rest of the file
    // is what the variable is read from.
    let variable = template("b", serde_json::json!("arn:aws:s3:::${Bucket}/*"));
    assert_eq!(amended(file, &variable, &variable), Verdict::NoWidening);
    assert_eq!(
        iam_unreadable(
            file,
            &variable,
            &template("*", serde_json::json!("arn:aws:s3:::${Bucket}/*"))
        ),
        "infra/stack.json: an IAM statement names an intrinsic function or a variable whose value \
         is read from the rest of the file, which changed"
    );
    assert_eq!(
        iam_widens(file, &variable, &template("b", serde_json::json!("arn:aws:s3:::*"))),
        "infra/stack.json: IAM Allow statement at /Resources/Role/Properties/Policies[0]/PolicyDocument \
         widened: the head names `Resource` `arn:aws:s3:::*` the base does not"
    );
    // A long-form intrinsic function is not read as a value: only an identical statement is
    // proven to cover one.
    let intrinsic = template("b", serde_json::json!({"Fn::Sub": "arn:aws:s3:::${Bucket}/*"}));
    assert_eq!(amended(file, &intrinsic, &intrinsic), Verdict::NoWidening);
    assert_eq!(
        iam_unreadable(
            file,
            &intrinsic,
            &template("*", serde_json::json!({"Fn::Sub": "arn:aws:s3:::${Bucket}/*"}))
        ),
        "infra/stack.json: an IAM statement names an intrinsic function or a variable whose value \
         is read from the rest of the file, which changed"
    );
    assert_eq!(
        iam_unreadable(
            file,
            &intrinsic,
            &template("b", serde_json::json!({"Fn::Sub": "arn:aws:s3:::${Bucket}/*"})).replace("arn:aws:s3:::${Bucket}", "arn:aws:s3:::${Other}")
        ),
        "infra/stack.json: an IAM Allow statement at /Resources/Role/Properties/Policies[0]/PolicyDocument \
         cannot be compared: a value this verb cannot read as written differs"
    );
}

#[test]
fn a_policy_document_held_as_a_json_string_is_read() {
    let doc = |statements: &str| format!("PolicyDocument: '{}'\nOther: 1\n", policy(statements));
    let file = "infra/role.yaml";
    assert_eq!(amended(file, &doc(READ), &doc(READ)), Verdict::NoWidening);
    assert_eq!(
        iam_widens(
            file,
            &doc(READ),
            &doc(&READ.replace(r#""s3:ListBucket"]"#, r#""s3:ListBucket","s3:PutObject"]"#))
        ),
        "infra/role.yaml: IAM Allow statement at /PolicyDocument/#json widened: the head names \
         `Action` `s3:putobject` the base does not"
    );
    // A template of a policy document cannot be read.
    let templated = "PolicyDocument: '{\"Statement\": [{{ .Values.statement }}]}'\n";
    assert_eq!(
        amended(file, templated, templated),
        Verdict::Unreadable(
            "infra/role.yaml at the merge base: the JSON document held as a string at /PolicyDocument does not parse".into(),
        )
    );
}

#[test]
fn policy_text_held_in_a_string_no_document_is_read_from_is_not_ignored() {
    // A policy passed to the AWS CLI in a workflow, which no structural reader sees.
    let workflow = |action: &str, extra: &str| {
        format!(
            "on: push\njobs:\n  deploy:\n    runs-on: x\n    steps:{extra}\n      - run: aws s3api put-bucket-policy --bucket b --policy '{{\"Statement\":[{{\"Effect\":\"Allow\",\"Action\":\"{action}\",\"Resource\":\"*\"}}]}}'\n"
        )
    };
    let file = ".github/workflows/deploy.yml";
    let entry = entries(serde_json::json!([
        {"filename": file, "status": "modified", "patch": "@@\n+x\n"}
    ]));
    let decide = |base: String, head: String| {
        decide_files(&entry, move |_| Ok(base.clone()), move |_| Ok(head.clone()), no_recovery)
    };
    assert_eq!(
        decide(workflow("s3:GetObject", ""), workflow("s3:GetObject", "")),
        Verdict::NoWidening
    );
    assert_eq!(
        decide(
            workflow("s3:GetObject", ""),
            workflow("s3:GetObject", "\n      - uses: actions/checkout@v4")
        ),
        Verdict::NoWidening
    );
    assert_eq!(
        decide(workflow("s3:GetObject", ""), workflow("s3:*", "")),
        Verdict::Unreadable(format!(
            "{file}: IAM policy text this verb does not evaluate changed: aws s3api \
                 put-bucket-policy --bucket b --policy '{{\"Statement\":[{{\"Effect\":\"Allow\",\
                 \"Action\":\"s3:*\",\"Resource\":\"*\"}}]}}'"
        ))
    );
    // Removing the text is a change to it: the dropped policy may have been a `Deny`.
    let idle = "on: push\njobs:\n  deploy:\n    runs-on: x\n    steps:\n      - run: true\n";
    let denying = workflow("s3:*", "").replace("\"Allow\"", "\"Deny\"");
    let twice = format!("{denying}{}", denying.lines().last().unwrap_or_default());
    for (base, head) in [
        (denying.clone(), idle.to_string()),
        (twice, denying.clone()),
    ] {
        let verdict = decide(base, head);
        assert!(
            matches!(&verdict, Verdict::Unreadable(why) if why.contains("does not evaluate changed")),
            "{verdict:?}"
        );
    }
    // So is deleting the file that holds it.
    let removed = entries(serde_json::json!([
        {"filename": file, "status": "removed", "patch": "@@\n-x\n"}
    ]));
    let verdict = decide_files(
        &removed,
        move |_| Ok(denying.clone()),
        |_| Err("a removed file has no head".into()),
        no_recovery,
    );
    assert!(
        matches!(&verdict, Verdict::Unreadable(why) if why.contains("does not evaluate changed")),
        "{verdict:?}"
    );
    // The same in a YAML file that is not a workflow, and as a block of policy text.
    let config = |lines: &str| format!("setup:\n  script:\n    {lines}\n");
    assert_eq!(
        amended(
            "infra/setup.yaml",
            &config("aws iam put-role-policy --policy-document '{\"Effect\":\"Allow\",\"Action\":\"sts:AssumeRole\"}'"),
            &config("aws iam put-role-policy --policy-document '{\"Effect\":\"Allow\",\"Action\":\"*\"}'"),
        ),
        Verdict::Unreadable(
            "infra/setup.yaml: IAM policy text this verb does not evaluate changed: aws iam \
             put-role-policy --policy-document '{\"Effect\":\"Allow\",\"Action\":\"*\"}'".into(),
        )
    );
    assert_eq!(
        amended(
            "infra/setup.yaml",
            &config("aws iam put-role-policy --policy-document '{\"Effect\":\"Allow\",\"Action\":\"*\"}'"),
            &config("aws iam put-role-policy --policy-document '{\"Effect\":\"Allow\",\"Action\":\"*\"}'"),
        ),
        Verdict::NoWidening
    );
}

#[test]
fn statements_with_no_document_around_them_are_one_document() {
    let serverless = |statements: &str| {
        format!(
            "service: demo\nprovider:\n  name: aws\n  iamRoleStatements:\n{statements}\nfunctions:\n  hello:\n    handler: handler.hello\n"
        )
    };
    let a =
        "    - Effect: Allow\n      Action: [s3:GetObject]\n      Resource: 'arn:aws:s3:::a/*'\n";
    let b = "    - Effect: Deny\n      Action: [s3:*]\n      Resource: 'arn:aws:s3:::a/logs/*'\n";
    let c =
        "    - Effect: Allow\n      Action: [s3:ListBucket]\n      Resource: 'arn:aws:s3:::b'\n";
    let file = "serverless.yml";
    assert_eq!(
        amended(file, &serverless(&format!("{a}{b}")), &serverless(&format!("{b}{a}"))),
        Verdict::NoWidening
    );
    assert_eq!(
        iam_widens(file, &serverless(&format!("{a}{b}")), &serverless(&format!("{a}{b}{c}"))),
        "serverless.yml: IAM Allow statement at /provider/iamRoleStatements widened: the head \
         names `Action` `s3:listbucket` the base does not"
    );
    assert_eq!(
        iam_widens(file, &serverless(&format!("{a}{b}")), &serverless(a)),
        "serverless.yml: IAM Deny statement at /provider/iamRoleStatements narrowed: no head \
         statement covers (Deny `s3:*` on `arn:aws:s3:::a/logs/*`)"
    );
    // A narrower action on the `Allow`, and a `Deny` that denies more.
    let wide = a.replace("s3:GetObject", "s3:Get*");
    let denies_more = format!(
        "{b}    - Effect: Deny\n      Action: s3:*\n      Resource: 'arn:aws:s3:::a/tmp/*'\n"
    );
    for narrowing in [format!("{a}{b}"), format!("{wide}{denies_more}")] {
        assert_eq!(
            amended(file, &serverless(&format!("{wide}{b}")), &narrowing),
            Verdict::NoWidening,
            "{narrowing}"
        );
    }
    // A list that is not every one of its elements a statement is no document: the statement
    // in it is read on its own.
    let mixed = config_grants(
        "items:\n  - Effect: Allow\n    Action: [s3:GetObject]\n    Resource: '*'\n  - name: other\n",
    )
    .unwrap();
    assert_eq!(mixed.iam.keys().collect::<Vec<_>>(), vec!["/items[0]"]);
}

#[test]
fn a_renamed_container_keeps_its_policy_document() {
    let stack = |role: &str, action: &str| {
        format!(
            "Resources:\n  {role}:\n    Type: AWS::IAM::Role\n    Properties:\n      Policies:\n        \
             - PolicyName: s3\n          PolicyDocument:\n            Statement:\n              - Effect: \
             Allow\n                Action: {action}\n                Resource: '*'\n"
        )
    };
    let file = "infra/stack.yaml";
    assert_eq!(
        amended(file, &stack("Role", "s3:GetObject"), &stack("TaskRole", "s3:GetObject")),
        Verdict::NoWidening
    );
    assert_eq!(
        iam_widens(file, &stack("Role", "s3:GetObject"), &stack("TaskRole", "s3:*")),
        "infra/stack.yaml: IAM Allow statement at a moved document widened: the head names \
         `Action` `s3:*` the base does not"
    );
}

#[test]
fn an_added_or_removed_policy_document_counts() {
    let file = "infra/policies.json";
    let with = |statements: &str| {
        format!(
            r#"{{"Policies":[{{"PolicyName":"a","PolicyDocument":{}}}]}}"#,
            policy(statements)
        )
    };
    assert_eq!(
        iam_widens(file, &with(DENY), r#"{"Policies":[]}"#),
        "infra/policies.json: IAM Deny statement removed (Deny `s3:*` on all resources but \
         `arn:aws:s3:::b/logs/*`)"
    );
    assert_eq!(
        iam_widens(file, r#"{"Policies":[]}"#, &with(READ)),
        "infra/policies.json: new IAM Allow statement (Allow `s3:getobject` and 1 more on \
         `arn:aws:s3:::b` and 1 more)"
    );
    assert_eq!(amended(file, r#"{"Policies":[]}"#, &with(DENY)), Verdict::NoWidening);
    assert_eq!(amended(file, &with(READ), r#"{"Policies":[]}"#), Verdict::NoWidening);
    // A file added or removed.
    let read = |text: String| move |_: &str| Ok(text.clone());
    let added = entries(serde_json::json!([
        {"filename": file, "status": "added", "patch": "@@\n+x\n"}
    ]));
    assert!(matches!(
        decide_files(&added, no_read, read(with(READ)), no_recovery),
        Verdict::Widening(_)
    ));
    let removed = entries(serde_json::json!([
        {"filename": file, "status": "removed", "patch": "@@\n-x\n"}
    ]));
    assert_eq!(
        decide_files(&removed, read(with(DENY)), no_read, no_recovery),
        Verdict::Widening(vec![
            "infra/policies.json: IAM Deny statement removed (Deny `s3:*` on all resources but \
             `arn:aws:s3:::b/logs/*`)"
                .into()
        ])
    );
    assert_eq!(
        decide_files(&removed, read(with(READ)), no_read, no_recovery),
        Verdict::NoWidening
    );
}

/// A line-scan file and the readers its diff makes it use.
fn scanned(file: &str, patch: &str, base: &str, head: &str) -> Verdict {
    let list = entries(serde_json::json!([
        {"filename": file, "status": "modified", "patch": patch}
    ]));
    let (base, head) = (base.to_string(), head.to_string());
    decide_files(&list, move |_| Ok(base.clone()), move |_| Ok(head.clone()), no_recovery)
}

fn lines(patch: &str) -> Verdict {
    scanned("infra/iam.tf", patch, "", "")
}

#[test]
fn iam_outside_a_json_or_yaml_document_is_read_line_by_line() {
    // A statement added, or a `Deny` removed, where the structure cannot be read.
    assert_eq!(
        lines("@@\n+      Effect = \"Allow\"\n+      Action = [\"s3:PutObject\"]\n"),
        Verdict::Widening(vec![
            "infra/iam.tf: added IAM Allow statement (Effect = \"Allow\")".into()
        ])
    );
    assert_eq!(
        lines("@@\n-      Effect = \"Deny\"\n-      Action = \"*\"\n"),
        Verdict::Widening(vec![
            "infra/iam.tf: removed IAM Deny statement (Effect = \"Deny\")".into()
        ])
    );
    let inline = r#"  policy = "{\"Statement\":[{\"Effect\":\"Allow\",\"Action\":\"*\"}]}"#;
    assert_eq!(
        lines(&format!("@@\n+{inline}\n")),
        Verdict::Widening(vec![format!(
            "infra/iam.tf: added IAM Allow statement ({})",
            inline.trim()
        )])
    );
    // A `Deny` turned into an `Allow` widens; an `Effect` written again in another spelling is
    // not read as a change of sign.
    assert_eq!(
        lines("@@\n-    effect = \"Deny\"\n+    effect = \"Allow\"\n"),
        Verdict::Widening(vec![
            "infra/iam.tf: added IAM Allow statement (effect = \"Allow\")".into(),
            "infra/iam.tf: removed IAM Deny statement (effect = \"Deny\")".into(),
        ])
    );
    assert_eq!(
        lines("@@\n-    Effect = \"ALLOW\"\n+    Effect = \"Allow\"\n"),
        Verdict::Unreadable(
            "infra/iam.tf: IAM policy text is not evaluated here: Effect = \"Allow\"".into()
        )
    );
    assert_eq!(
        lines("@@\n+    Effect = \"Deny\"\n-    Effect = \"Deny \"\n"),
        Verdict::Unreadable(
            "infra/iam.tf: IAM policy text is not evaluated here: Effect = \"Deny\"".into()
        )
    );
    // Anything else changed inside a statement, or a known action or a principal on its own,
    // is unreadable: the statement around the line cannot be seen.
    for (patch, line) in [
        ("+          \"s3:PutObject\",\n", "\"s3:PutObject\","),
        (
            "+  principal = \"arn:aws:iam::111111111111:role/a\"\n",
            "principal = \"arn:aws:iam::111111111111:role/a\"",
        ),
        ("+  effect = \"Deny\"\n", "effect = \"Deny\""),
        ("+  policyDocument = {}\n+  x = 1\n", "policyDocument = {}"),
        (
            "+        Statement = [\n+          {\n+            Action = \"*\"\n",
            "Statement = [",
        ),
        ("+  not_actions = [\"iam:*\"]\n", "not_actions = [\"iam:*\"]"),
        (
            "+        test = \"StringEquals\"\n+        values = [\"alice\"]\n",
            "test = \"StringEquals\"",
        ),
        (
            "-        Effect = \"Allow\"\n-        Action = \"s3:*\"\n-        Resource = \"*\"\n",
            "Effect = \"Allow\"",
        ),
    ] {
        let got = lines(&format!("@@\n{patch}"));
        assert_eq!(
            got,
            Verdict::Unreadable(format!(
                "infra/iam.tf: IAM policy text is not evaluated here: {line}"
            )),
            "{patch}"
        );
    }
    // Once a statement's own line changed, every other changed line of the file counts.
    assert_eq!(
        lines("@@\n+    effect = \"Allow\"\n+  tags = { Name = \"x\" }\n"),
        Verdict::Widening(vec![
            "infra/iam.tf: added IAM Allow statement (effect = \"Allow\")".into()
        ])
    );
    assert_eq!(
        lines("@@\n+    Statement = [\n+      Sid = \"Read\"\n+  tags = { Name = \"x\" }\n"),
        Verdict::Unreadable(
            "infra/iam.tf: IAM policy text is not evaluated here: Statement = [".into()
        )
    );
    // The same block elsewhere in the file is a move.
    let block = "      Effect = \"Deny\"\n      Action = \"s3:*\"\n      Resource = \"*\"\n";
    let moved: String = block
        .lines()
        .map(|l| format!("-{l}\n"))
        .chain(block.lines().map(|l| format!("+{l}\n")))
        .collect();
    assert_eq!(lines(&format!("@@\n{moved}")), Verdict::NoWidening);
    // Infrastructure that is not IAM, and code that only uses the words, are untouched.
    for patch in [
        "+  instance_type = \"t3.micro\"\n",
        "+  s3_bucket = aws_s3_bucket.logs.id\n",
        "+fn statement(effect: &str) -> Statement {\n",
        "+    let principal = match input {\n",
        "+action=\"$2\"\n",
        "+  action = \"index\"\n",
        "+  resource = \"user\"\n",
        "+  condition = \"Ready\"\n",
        "+if condition {\n",
        "+    statements: [\n",
        "+    logs: Log\n",
        "+    s3: Object\n",
        "+    sns: Publish\n",
        "+    statement = conn.prepareStatement(sql)\n",
        "+  statement_timeout: 30s\n",
    ] {
        assert_eq!(lines(&format!("@@\n{patch}")), Verdict::NoWidening, "{patch}");
    }
    // A template of a JSON policy.
    assert_eq!(
        scanned("infra/policy.json.tpl", "@@\n+    \"Effect\": \"Allow\",\n", "", ""),
        Verdict::Widening(vec![
            "infra/policy.json.tpl: added IAM Allow statement (\"Effect\": \"Allow\",)".into()
        ])
    );
}

#[test]
fn an_hcl_file_that_holds_a_statement_is_read_from_the_file() {
    // The statement's actions, resources and condition are stated on lines that name them
    // alone, so whether they are IAM's is read from the file the diff touches.
    let tf = |resources: &str, versioned: &str| {
        format!(
            "data \"aws_iam_policy_document\" \"p\" {{\n  statement {{\n    sid = \"Read\"\n    \
             effect = \"Allow\"\n    actions = [\"s3:GetObject\"]\n    resources = [{resources}]\n  }}\n}}\n\
             resource \"aws_s3_bucket\" \"b\" {{\n  versioning_enabled = {versioned}\n}}\n"
        )
    };
    let changed = "@@\n-    resources = [\"arn:aws:s3:::b/*\"]\n+    resources = [\"*\"]\n";
    assert_eq!(
        scanned(
            "infra/iam.tf",
            changed,
            &tf("\"arn:aws:s3:::b/*\"", "false"),
            &tf("\"*\"", "false")
        ),
        Verdict::Unreadable(
            "infra/iam.tf: IAM policy text is not evaluated here: resources = [\"*\"]".into()
        )
    );
    // A line of the statement with no IAM text of its own counts the same.
    assert_eq!(
        scanned(
            "infra/iam.tf",
            "@@\n+    values = [\"alice\"]\n",
            &tf("\"*\"", "false"),
            &tf("\"*\"", "false")
        ),
        Verdict::Unreadable(
            "infra/iam.tf: IAM policy text is not evaluated here: values = [\"alice\"]".into()
        )
    );
    // The same lines in a file that holds no statement, or in a file that is not HCL, are
    // code like any other; and a file that cannot be read is not assumed to hold none.
    let plain = "resource \"aws_s3_bucket\" \"b\" {\n  values = [\"a\"]\n  condition {\n    host_header = \"x\"\n  }\n}\n";
    assert_eq!(
        scanned(
            "infra/bucket.tf",
            "@@\n-  values = [\"a\"]\n+  values = [\"a\", \"b\"]\n",
            plain,
            plain
        ),
        Verdict::NoWidening
    );
    let list = entries(serde_json::json!([
        {"filename": "infra/policy.ts", "status": "modified", "patch": "@@\n+  values = [\"alice\"]\n"}
    ]));
    assert_eq!(decide_files(&list, no_read, no_read, no_recovery), Verdict::NoWidening);
    let list = entries(serde_json::json!([
        {"filename": "infra/iam.tf", "status": "modified", "patch": "@@\n+  values = [\"alice\"]\n"}
    ]));
    assert_eq!(
        decide_files(&list, |_: &str| Err("forge down".into()), no_read, no_recovery),
        Verdict::Unreadable("infra/iam.tf: forge down".into())
    );
    // A diff that touches none of those lines reads nothing.
    let list = entries(serde_json::json!([
        {"filename": "infra/iam.tf", "status": "modified", "patch": "@@\n+  tags = { Name = \"x\" }\n"}
    ]));
    assert_eq!(
        decide_files(
            &list,
            |_: &str| panic!("the file should not be read"),
            |_: &str| panic!("the file should not be read"),
            no_recovery
        ),
        Verdict::NoWidening
    );
}

#[test]
fn an_iam_document_inside_a_workflow_is_compared() {
    let with = |action: &str| {
        format!(
            "on: push\njobs:\n  deploy:\n    runs-on: x\n    steps:\n      - uses: aws-actions/configure-aws-credentials@v4\n        with:\n          role-to-assume: arn:aws:iam::111111111111:role/deploy\n          policy:\n            Statement:\n              - Effect: Allow\n                Action: {action}\n                Resource: '*'\n"
        )
    };
    let entry = entries(serde_json::json!([
        {"filename": ".github/workflows/deploy.yml", "status": "modified", "patch": "@@\n+x\n"}
    ]));
    let decide = |base: String, head: String| {
        decide_files(&entry, move |_| Ok(base.clone()), move |_| Ok(head.clone()), no_recovery)
    };
    assert_eq!(
        decide(with("s3:GetObject"), with("s3:*")),
        Verdict::Widening(vec![
            ".github/workflows/deploy.yml: IAM Allow statement at /jobs/deploy/steps[0]/with/policy \
             widened: the head names `Action` `s3:*` the base does not"
                .into()
        ])
    );
    assert_eq!(decide(with("s3:GetObject"), with("s3:GetObject")), Verdict::NoWidening);
    // A workflow that only assumes a role names a principal this verb cannot place.
    assert_eq!(
        decide(with("s3:*"), with("s3:*").replace("role/deploy", "role/admin")),
        Verdict::Unreadable(
            ".github/workflows/deploy.yml: IAM policy text this verb does not evaluate changed: \
             arn:aws:iam::111111111111:role/admin"
                .into()
        )
    );
}
