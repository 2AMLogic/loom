//! Exercise the shipped DCO decision through the CLI with GitHub REST responses.
#![cfg(unix)]

use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use tempfile::TempDir;

const SHA: &str = "1111111111111111111111111111111111111111";
const BASE: &str = "2222222222222222222222222222222222222222";
const RULES: &str = "rules/branches/release%2Fchip?per_page=100&page=1";
const BRANCH: &str = "branches/release%2Fchip";
const HISTORY: &str = "commits?sha=release%2Fchip&per_page=15";
const JOB: &str = "actions/jobs/303";
const ANNOTATIONS: &str = "check-runs/101/annotations?per_page=100&page=1";

struct Forge(TempDir);

impl Forge {
    fn new() -> Self {
        let forge = Self(tempfile::tempdir().unwrap());
        let stub = forge.0.path().join("gh");
        fs::write(
            &stub,
            r#"#!/bin/sh
for arg do
    case "$arg" in
        repos/example/project/*)
            file=./responses/$(printf '%s' "${arg#repos/example/project/}" | tr '/' '@')
            if [ -f "$file" ]; then
                printf 'HTTP/2 200 OK\r\n\r\n'
                cat "$file"
                exit 0
            fi
            printf 'HTTP/2 403 Forbidden\r\n\r\n{"message":"unreadable fixture"}\n'
            exit 1
            ;;
    esac
done
exit 1
"#,
        )
        .unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        fs::create_dir(forge.0.path().join("responses")).unwrap();
        forge.put("pulls/17", json!({"head":{"sha": SHA}, "base":{"ref":"release/chip"}}));
        forge.put(
            RULES,
            json!([{"type":"required_status_checks","parameters":{
            "required_status_checks":[{"context":"signoff","integration_id":15368}]}}]),
        );
        forge.put(BRANCH, json!({"protected":false}));
        forge.put(&format!("commits/{SHA}"), commit(SHA, 1, "Change design"));
        forge.put(HISTORY, json!([]));
        forge
    }

    fn path(&self, route: &str) -> std::path::PathBuf {
        self.0
            .path()
            .join("responses")
            .join(route.replace('/', "@"))
    }

    fn put(&self, route: &str, value: Value) {
        fs::write(self.path(route), serde_json::to_vec(&value).unwrap()).unwrap();
    }

    fn runs(&self, sha: &str, runs: &[Value]) {
        self.put(
            &format!("commits/{sha}/check-runs?per_page=100"),
            json!({"total_count":runs.len(),"check_runs":runs}),
        );
    }

    fn failure_annotation(&self, message: &str) {
        self.put(ANNOTATIONS, json!([{"annotation_level":"failure","message":message}]));
    }

    fn check(&self, verdict: &str) {
        self.check_on("github", verdict);
    }

    fn check_on(&self, forge_type: &str, verdict: &str) {
        let root = self.0.path();
        let out = Command::new(env!("CARGO_BIN_EXE_loom-daemon"))
            .current_dir(root)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", root)
            .env("TMPDIR", root)
            .env("LOOM_MODE", "session")
            .env("LOOM_FORGE_TYPE", forge_type)
            .env("LOOM_GH_BIN", root.join("gh"))
            .args(["forge", "dco-gate", "17", "--repo", "example/project"])
            .output()
            .unwrap();
        let stdout = String::from_utf8(out.stdout).unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        if verdict.starts_with("DCO_GATE=") {
            assert!(out.status.success(), "{stderr}");
            assert_eq!(stdout.lines().count(), 1, "{stdout}");
            assert!(stdout.starts_with(verdict), "expected {verdict}: {stdout}");
        } else {
            assert!(!out.status.success(), "unreadable {verdict}: {stdout}");
            assert!(!stdout.contains("DCO_GATE="), "{stdout}");
            assert!(stderr.contains(verdict), "{stderr}");
        }
    }
}

fn commit(sha: &str, parent_count: usize, message: &str) -> Value {
    json!({"sha":sha, "parents":vec![json!({}); parent_count], "commit":{"message":message}})
}
fn run(slug: &str, id: i64, conclusion: Option<&str>) -> Value {
    json!({"id":101,"name":"signoff","app":{"slug":slug,"id":id},"conclusion":conclusion,
        "details_url":"https://github.com/example/project/actions/runs/2/job/303"})
}
fn actions(conclusion: &str) -> Value {
    run("github-actions", 15368, Some(conclusion))
}
fn job(step: &str) -> Value {
    json!({"steps":[{"name":step,"conclusion":"failure"}]})
}

#[test]
fn required_publisher_wins_in_either_order_for_rulesets_and_classic_protection() {
    let f = Forge::new();
    let good = actions("success");
    let other = run("dco", 123, Some("failure"));
    for classic in [false, true] {
        if classic {
            f.put(RULES, json!([]));
            f.put(
                BRANCH,
                json!({"protected":true,"protection":{"required_status_checks":{
                "contexts":["signoff"], "checks":[{"context":"signoff","app_id":15368}]}}}),
            );
        }
        for runs in [[other.clone(), good.clone()], [good.clone(), other.clone()]] {
            f.runs(SHA, &runs);
            f.check("DCO_GATE=proceed");
        }
    }
    f.put(
        BRANCH,
        json!({"protected":true,"protection":{"required_status_checks":{
        "contexts":["signoff"], "checks":[{"context":"signoff","app_id":123}]}}}),
    );
    f.check("DCO_GATE=operator");
}

#[test]
fn current_failed_verifier_outranks_history_on_unsigned_signed_and_merge_tips() {
    let f = Forge::new();
    f.put(HISTORY, json!([commit(BASE, 1, "Unsigned base")]));
    f.runs(BASE, &[actions("success")]);
    f.runs(SHA, &[actions("failure")]);
    f.put(JOB, job("Verify Signed-off-by on every commit"));
    for (parents, message) in [
        (1, "Unsigned"),
        (1, "Signed\n\nSigned-off-by: A <a@example.org>"),
        (2, "Merge main"),
    ] {
        f.put(&format!("commits/{SHA}"), commit(SHA, parents, message));
        f.check("DCO_GATE=operator");
    }
}

#[test]
fn failure_evidence_must_explain_a_missing_signoff() {
    let f = Forge::new();
    f.runs(SHA, &[actions("failure")]);
    f.put(JOB, job("Check signoff report for DRC mismatches"));
    f.put(
        ANNOTATIONS,
        json!([
        {"annotation_level":"failure","message":"DRC mismatch: missing signoff report"},
        {"annotation_level":"notice","message":"DCO metadata collected successfully"},
        {"annotation_level":"warning","message":"Missing Signed-off-by: in metadata example"}]),
    );
    f.check("DCO_GATE=proceed");
    f.put(
        &format!("commits/{SHA}"),
        commit(SHA, 1, "Change design\n\nSigned-off-by: A <a@example.org>"),
    );
    f.put(JOB, job("Verify GPG signature"));
    for message in [
        "Missing GPG signature (Signed-off-by trailer is present).",
        "Signed-off-by trailer is valid, but a GPG signature is required.",
        "GPG signature is missing\nSigned-off-by trailer is valid.",
        "Missing GPG signature. No missing Signed-off-by trailers.",
        "GPG verification does not require a Signed-off-by trailer.",
    ] {
        f.failure_annotation(message);
        f.check("DCO_GATE=proceed");
    }
    for message in [
        "Commit is missing a Signed-off-by trailer",
        "Signed-off-by trailer is invalid on an earlier commit.",
        "Commit abc1234 is not signed off.",
        "No Signed-off-by trailer found on commit abc1234.",
        "The tip has no missing Signed-off-by trailers, but commit abc1234 lacks a Signed-off-by trailer.",
    ] {
        f.failure_annotation(message);
        f.check("DCO_GATE=operator");
    }
}

#[test]
fn only_failure_annotations_can_report_a_trailer_defect_in_the_title() {
    let f = Forge::new();
    f.runs(SHA, &[actions("failure")]);
    f.put(JOB, job("Validate commit metadata"));
    for (level, verdict) in [
        ("warning", "DCO_GATE=proceed"),
        ("notice", "DCO_GATE=proceed"),
        ("failure", "DCO_GATE=operator"),
    ] {
        f.put(
            ANNOTATIONS,
            json!([{
                "annotation_level": level,
                "title": "Missing Signed-off-by trailer",
                "message": "Commit abc1234."
            }]),
        );
        f.check(verdict);
    }
    f.put(
        ANNOTATIONS,
        json!([{
            "annotation_level": "failure",
            "title": "Missing GPG signature",
            "message": "Signed-off-by trailer is valid."
        }]),
    );
    f.check("DCO_GATE=proceed");
}

#[test]
fn ambiguous_step_names_require_trailer_failure_evidence() {
    let f = Forge::new();
    f.runs(SHA, &[actions("failure")]);
    f.put(JOB, job("DCO check"));
    f.failure_annotation("Digitally controlled oscillator frequency out of range");
    f.check("DCO_GATE=proceed");
    f.failure_annotation("Commit is missing a Signed-off-by trailer");
    f.check("DCO_GATE=operator");
    f.put(JOB, job("Verify GPG signature and display Signed-off-by trailer"));
    f.failure_annotation("GPG signature verification failed.");
    f.check("DCO_GATE=proceed");
}

#[test]
fn passing_design_context_does_not_clear_an_independent_dco_requirement() {
    let f = Forge::new();
    f.put(
        BRANCH,
        json!({"protected":true,"protection":{"required_status_checks":{
        "contexts":["DCO"], "checks":[{"context":"DCO","app_id":-1}]}}}),
    );
    let mut dco = run("dco", 123, None);
    dco["name"] = json!("DCO");
    f.runs(SHA, &[actions("success"), dco]);
    f.check("DCO_GATE=operator");
}

#[test]
fn only_an_unsigned_nonmerge_pass_can_clear_a_candidate() {
    let f = Forge::new();
    f.runs(SHA, &[run("github-actions", 15368, None)]);
    f.check("DCO_GATE=proceed");
    f.put(
        HISTORY,
        json!([
            commit(&"3".repeat(40), 2, "Merge topic"),
            commit(&"4".repeat(40), 1, "Signed\n\nSigned-off-by: A <a@example.org>"),
            commit(BASE, 1, "Unsigned base")
        ]),
    );
    f.runs(&"3".repeat(40), &[actions("success")]);
    f.runs(&"4".repeat(40), &[actions("success")]);
    f.runs(BASE, &[actions("failure")]);
    f.put(JOB, job("Check that all commits have a Signed-off-by trailer"));
    f.check("DCO_GATE=operator");
    f.runs(BASE, &[actions("success")]);
    f.check("DCO_GATE=proceed");
}

#[test]
fn passing_head_with_quoted_signoff_has_no_git_trailer() {
    let f = Forge::new();
    f.runs(SHA, &[actions("success")]);
    f.put(HISTORY, json!([commit(BASE, 1, "Unsigned base")]));
    f.runs(BASE, &[actions("failure")]);
    f.put(JOB, job("Verify Signed-off-by on every commit"));

    let quoted = "Document trailers\n\nSigned-off-by: A <a@example.org>\n\nEnd of example.";
    f.put(&format!("commits/{SHA}"), commit(SHA, 1, quoted));
    f.check("DCO_GATE=proceed");

    let signed = format!("{quoted}\n\nsIgNeD-oFf-By: B <b@example.org>");
    f.put(&format!("commits/{SHA}"), commit(SHA, 1, &signed));
    f.check("DCO_GATE=operator");
}

#[test]
fn pending_head_finds_dco_app_on_signed_and_merge_base_commits() {
    let f = Forge::new();
    f.put(
        RULES,
        json!([{"type":"required_status_checks","parameters":{
        "required_status_checks":[{"context":"DCO","integration_id":123}]}}]),
    );
    f.runs(SHA, &[]);
    let mut dco = run("dco", 123, Some("success"));
    dco["name"] = json!("DCO");
    f.runs(BASE, &[dco]);
    for (parents, message) in [
        (1, "Base change\n\nSigned-off-by: A <a@example.org>"),
        (2, "Merge topic"),
    ] {
        f.put(HISTORY, json!([commit(BASE, parents, message)]));
        f.check("DCO_GATE=operator");
    }
}

#[test]
fn gitea_continues_when_github_evidence_is_unavailable() {
    let f = Forge::new();
    fs::remove_file(f.path("pulls/17")).unwrap();
    f.check_on("gitea", "DCO_GATE=proceed");
    f.check_on("github", "pulls/17");
}

#[test]
fn empty_policy_proceeds_but_each_unreadable_input_has_no_verdict() {
    let f = Forge::new();
    f.runs(SHA, &[actions("failure")]);
    f.put(JOB, job("DRC"));
    f.put(ANNOTATIONS, json!([]));
    let runs = format!("commits/{SHA}/check-runs?per_page=100");
    let head = format!("commits/{SHA}");
    for route in [
        "pulls/17",
        RULES,
        BRANCH,
        &head,
        &runs,
        JOB,
        ANNOTATIONS,
        HISTORY,
    ] {
        let path = f.path(route);
        let saved = fs::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        f.check(route);
        fs::write(path, saved).unwrap();
    }
    f.put(RULES, json!([{"type":"required_status_checks","parameters":{}}]));
    f.check("missing its checks");
    f.put(RULES, json!([]));
    f.check("DCO_GATE=proceed");
    f.put(BRANCH, json!({"protected":true}));
    f.check("withheld");
}
