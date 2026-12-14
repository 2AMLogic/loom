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

fn set(lines: &[&str]) -> HashSet<String> {
    lines.iter().map(|s| (*s).to_string()).collect()
}

#[test]
fn added_grant_lines_widen_unless_moved() {
    let patch = "@@ -1 +1 @@\n+  body='{permissions:{contents:\"write\"}}'\n";
    assert_eq!(line_widenings(patch, &set(&[]), &set(&[])).len(), 1);
    let moved = "body='{permissions:{contents:\"write\"}}'";
    assert!(line_widenings(patch, &set(&[moved]), &set(&[])).is_empty());
    for line in [
        "+gh auth refresh -h github.com --scopes admin:org",
        "+  \"repository_selection\": \"all\",",
        "+permissions: write-all",
        "+    \"oauth_scopes\": [\"repo\"]",
    ] {
        assert_eq!(
            line_widenings(&format!("@@\n{line}\n"), &set(&[]), &set(&[])).len(),
            1,
            "{line}"
        );
    }
    // Reads, comments and unrelated code are not grants.
    for line in [
        "+  body='{permissions:{contents:\"read\"}}'",
        "+# contents: write is not needed here",
        "+let level = Level::Write;",
        "+mode: write",
    ] {
        assert!(
            line_widenings(&format!("@@\n{line}\n"), &set(&[]), &set(&[])).is_empty(),
            "{line}"
        );
    }
}

#[test]
fn removing_a_restriction_widens_unless_it_is_kept() {
    let dropped =
        "@@\n-  --data '{repositories:[$repo], permissions:{contents:\"read\"}}'\n+  --data '{}'\n";
    assert!(!line_widenings(dropped, &set(&[]), &set(&[])).is_empty());
    // Narrowing a kept restriction: the restriction key is still added in the file.
    let narrowed = "@@\n-  permissions:{contents:\"write\"}\n+  permissions:{contents:\"read\"}\n";
    assert!(line_widenings(narrowed, &set(&[]), &set(&[])).is_empty());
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
fn no_recovery(e: &FileEntry) -> Result<String, String> {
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
        {"filename": "src/big.rs", "status": "modified"},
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
    // The forge's entry for the consumer resync (sg13g2-vco#606): counted lines, no patch.
    let omitted = entries(serde_json::json!([
        {"filename": HOOK, "status": "modified", "additions": 4090, "deletions": 636}
    ]));
    let inline = |patch: &str| {
        entries(serde_json::json!([{"filename": HOOK, "status": "modified", "patch": patch}]))
    };
    let recovering = |patch: &'static str| {
        move |e: &FileEntry| {
            assert_eq!(e.filename, HOOK, "only a file without an inline patch is recovered");
            Ok(patch.to_string())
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
            .to_string())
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
        Ok(ADDED.to_string())
    };
    assert!(matches!(
        decide_files(&not_moved, no_read, no_read, fresh),
        Verdict::Widening(_)
    ));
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
        Ok(String::new())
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
        "@@ -1,2 +1,2 @@ _loom_hook_log_dir() {\n # kept\n",
        "-DECISION_LOG=\"${LOOM_GUARD_DECISION_LOG_FILE:-}\"\n",
        "+diff --git a/not a header b/not a header\n",
        "+gh auth refresh --scopes admin:org\n",
        "@@@ -9,1 +9,1 @@\n \\ No newline at end of file\n",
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
    let files = split_diff(diff);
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
        "@@ -1,2 +1,2 @@ _loom_hook_log_dir() {\n # kept\n",
        "-DECISION_LOG=\"${LOOM_GUARD_DECISION_LOG_FILE:-}\"\n",
        "+diff --git a/not a header b/not a header\n",
        "+gh auth refresh --scopes admin:org\n",
        "@@@ -9,1 +9,1 @@\n \\ No newline at end of file\n",
    );
    assert_eq!(files["scripts/a b.sh"].hunks, hunks);
    assert_eq!(
        line_widenings(hunks, &set(&[]), &set(&[])),
        vec!["added grant: gh auth refresh --scopes admin:org"]
    );
    assert_eq!(files["scripts/mode b.sh"].hunks, "");
    assert!(!files["scripts/mode b.sh"].binary);
    assert!(files["img/logo.png"].binary);
    assert!(files["scripts/z b/q"].binary);
    assert_eq!(files["gone.sh"].hunks, "@@ -1 +0,0 @@\n-x\n");
    assert_eq!(files["scripts/new.sh"].hunks, "@@ -1 +1 @@\n-a\n+b\n");
    assert_eq!(files["scripts/y.sh"].hunks, "");
    assert_eq!(
        files["\u{201C}q\".sh"].hunks,
        "@@ -0,0 +1 @@\n+gh auth refresh --scopes admin:org\n"
    );
    // Nothing before the first header is a file.
    assert!(split_diff("@@ -1 +1 @@\n+x\n").is_empty());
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
        assert!(
            line_widenings(&format!("@@\n{line}\n"), &set(&[]), &set(&[])).is_empty(),
            "{line}"
        );
    }
    // A match arm whose body requests a grant, or a plain line, is still one.
    for line in [
        r#"+        "x" => request("contents: write"),"#,
        r#"+        "x" | "y" => "write-all","#,
        r#"+write-all"#,
    ] {
        assert_eq!(
            line_widenings(&format!("@@\n{line}\n"), &set(&[]), &set(&[])).len(),
            1,
            "{line}"
        );
    }
}

#[test]
fn this_detectors_own_source_does_not_widen() {
    let source = include_str!("forge_grant_widening.rs");
    let patch: String = std::iter::once("@@\n".to_string())
        .chain(source.lines().map(|l| format!("+{l}\n")))
        .collect();
    assert!(line_widenings(&patch, &set(&[]), &set(&[])).is_empty());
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
use std::path::PathBuf;
#[cfg(unix)]
use tempfile::tempdir;

const BASE: &str = "1111111111111111111111111111111111111111";
const HEAD: &str = "2222222222222222222222222222222222222222";
const MERGE_BASE: &str = "3333333333333333333333333333333333333333";
const MOVED: &str = "4444444444444444444444444444444444444444";

/// An executable stub `gh` answering the verb's reads from `dir`: the PR (its head `HEAD` on
/// the first read, `later` after), its merge base, its file list, and `diff` for the
/// `application/vnd.github.diff` compare read (`None`: that read fails). Every argv is appended
/// to `argv.log`.
#[cfg(unix)]
fn stub_gh(dir: &Path, files: &str, diff: Option<&str>, later: Option<&str>) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(dir.join("files.json"), files).unwrap();
    if let Some(diff) = diff {
        std::fs::write(dir.join("diff.txt"), diff).unwrap();
    }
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
  *"/compare/"*) printf '{{"merge_base_commit":{{"sha":"{MERGE_BASE}"}}}}'; exit 0 ;;
  *"pulls/7")
    if [ -f "$d/read" ]; then printf '{{"head":{{"sha":"{}"}},"base":{{"sha":"{BASE}"}}}}'
    else touch "$d/read"; printf '{{"head":{{"sha":"{HEAD}"}},"base":{{"sha":"{BASE}"}}}}'; fi
    exit 0 ;;
esac
echo "unexpected: $*" >&2; exit 1
"#,
            dir.display(),
            match diff {
                Some(_) => format!("exec cat \"{}\"", dir.join("diff.txt").display()),
                None => r#"echo 'gh: Resource not accessible (HTTP 502)' >&2; exit 1"#.to_string(),
            },
            later.unwrap_or(HEAD),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    gh
}

#[cfg(unix)]
fn verb(dir: &Path, files: &str, diff: Option<&str>, later: Option<&str>) -> Verdict {
    let gh = stub_gh(dir, files, diff, later);
    let args = Args {
        pr: 7,
        repo: None,
        head: Some(HEAD.into()),
    };
    run(&gh, "acme/widgets", &args)
}

/// The forge's entry for the consumer resync's hook (sg13g2-vco#606): 4,090 additions and
/// 636 deletions, no patch.
#[cfg(unix)]
const HOOK_ENTRY: &str = r#"[{"filename":"defaults/hooks/guard-destructive-generic.sh","status":"modified","additions":4090,"deletions":636}]"#;

#[cfg(unix)]
fn hook_diff(tail: &str) -> String {
    format!(
        "diff --git a/{h} b/{h}\nindex 4cb5f6ff..641489e2 100755\n--- a/{h}\n+++ b/{h}\n\
         @@ -176,13 +176,20 @@ _loom_hook_log_dir() {{\n # decision_log_enabled() below.\n\
         -DECISION_LOG=\"${{LOOM_GUARD_DECISION_LOG_FILE:-}}\"\n+\n\
         +# An append at the file-size limit raises SIGXFSZ.\n{tail}",
        h = HOOK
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
            "api -H Accept: application/vnd.github.diff repos/acme/widgets/compare/{MERGE_BASE}...{HEAD}"
        )]
    );
    // The same hunks with a grant added: exit 1, naming the file.
    let dir = tempdir().unwrap();
    assert_eq!(
        verb(
            dir.path(),
            HOOK_ENTRY,
            Some(&hook_diff("+gh auth refresh --scopes admin:org\n")),
            None
        ),
        Verdict::Widening(vec![format!(
            "{HOOK}: added grant: gh auth refresh --scopes admin:org"
        )])
    );
}

#[cfg(unix)]
#[test]
fn evidence_that_cannot_be_recovered_defers_with_an_actionable_reason() {
    const TOOL: &str = r#"[{"filename":"scripts/tool","status":"modified"}]"#;
    let binary = "diff --git a/scripts/tool b/scripts/tool\nindex 0000000..abc\n\
                  Binary files /dev/null and b/scripts/tool differ\n";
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
        verb(dir.path(), TOOL, Some(binary), Some(MOVED)),
        Verdict::Unreadable(format!("the PR head moved while reading: {MOVED}"))
    );
    // A proven widening elsewhere still wins while the head stays current.
    let dir = tempdir().unwrap();
    let files = concat!(
        r#"[{"filename":"scripts/tool","status":"modified"},"#,
        r#"{"filename":"src/token.rs","status":"modified","patch":"@@\n+  \"contents\": \"write\",\n"}]"#
    );
    assert_eq!(
        verb(dir.path(), files, None, None),
        Verdict::Widening(vec!["src/token.rs: added grant: \"contents\": \"write\",".into()])
    );
}
