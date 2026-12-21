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
