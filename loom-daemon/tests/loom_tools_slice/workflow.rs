//! Compare each binary's observable results, including state across retries.
use super::traced_attempt::run_in_attempt;
use super::{base, run, DAEMON, TOOLS};
use loom_daemon::telemetry::trace::TraceAttributes;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

#[path = "../support/write_scope_root.rs"]
mod write_scope_root;

pub(super) struct Forge(tempfile::TempDir);

impl Forge {
    pub(super) fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_scope_root::writable_env(root);
        fs::write(root.join("gh"), include_bytes!("gh.py")).unwrap();
        fs::set_permissions(root.join("gh"), fs::Permissions::from_mode(0o755)).unwrap();
        let forge = Self(tmp);
        forge.set("comments", "");
        forge.set("labels", "[]");
        forge.set("body", "");
        forge
    }

    pub(super) fn root(&self) -> &Path {
        self.0.path()
    }
    pub(super) fn set(&self, name: &str, value: &str) {
        fs::write(self.root().join(name), value).unwrap()
    }
    pub(super) fn get(&self, name: &str) -> String {
        fs::read_to_string(self.root().join(name)).unwrap()
    }

    fn command(&self, bin: &str, args: &[&str], env: &[(&str, &str)]) -> Command {
        let mut cmd = base(bin, self.root(), self.root());
        cmd.env("LOOM_GH_BIN", self.root().join("gh"))
            .env("LOOM_LISTING_CACHE_DIR", self.root().join("etag"))
            .env("LOOM_WRITE_SCOPE_CACHE_DIR", self.root().join("scope"))
            .env("LOOM_FORGE_TYPE", "github")
            .envs(env.iter().copied())
            .args(args);
        cmd
    }

    pub(super) fn call(&self, bin: &str, args: &[&str], env: &[(&str, &str)]) -> Output {
        run(self.command(bin, args, env), None)
    }

    /// The same invocation inside a traced attempt, whose closing span carries
    /// the label journal the run emitted.
    pub(super) fn call_traced(
        &self,
        bin: &str,
        args: &[&str],
        env: &[(&str, &str)],
    ) -> (Output, TraceAttributes) {
        run_in_attempt(&mut self.command(bin, args, env))
    }
}

fn compare(scenario: impl Fn(&Forge, &str) -> Vec<Output>) {
    let tools = scenario(&Forge::new(), TOOLS);
    let daemon = scenario(&Forge::new(), DAEMON);
    assert_eq!(tools, daemon, "status, stdout or stderr differed");
}

pub(super) const CURATE: &[&str] = &[
    "curation-complete",
    "--repo",
    "acme/role-probe",
    "--issue",
    "12",
    "--model",
    "test",
    "--runtime",
    "test",
    "--completion-id",
    "abc",
    "--workspace-root",
    ".",
];
pub(super) const NOTIFY: &[&str] = &["notify-cleared-blockers", "--closed", "10"];
pub(super) const PARK: &str =
    "<!-- loom:park Blocked by: #10 by=curator at=2026-01-01T00:00:00Z -->";

#[test]
fn hold_diagnostics_read_only_parity() {
    compare(|f, bin| {
        let mut outputs = Vec::new();
        let mut check = |args: &[&str], code, expected: &str| {
            let mut argv = vec!["champion-hold"];
            argv.extend(args);
            argv.extend(["--repo", "acme/role-probe"]);
            let out = f.call(bin, &argv, &[("PERMISSION", "denied")]);
            assert_eq!(out.status.code(), Some(code), "{out:?}");
            assert!(String::from_utf8_lossy(&out.stdout).contains(expected), "{out:?}");
            if code != 0 {
                assert!(out.stdout.is_empty());
            }
            outputs.push(out);
        };
        check(&["classify", "--pr", "12"], 0, "state=clear");
        f.set("unreadable", "");
        check(&["classify", "--pr", "12"], 3, "");
        check(&["ratification", "--pr", "12"], 0, "verdict=clear");
        check(&["self-release-calibration"], 0, "scanned 0 merged PRs");
        check(&["merge-failed-marker", "--pr", "12", "--head", "abc"], 0, "head=abc");
        f.set("comments", "\"<!-- champion:merge-failed head=abc -->\"");
        check(&["merge-failed-marker", "--pr", "12", "--head", "abc"], 1, "");
        assert!(!f.get("calls").contains(".permissions"));
        outputs
    });
}

#[test]
fn calibration_reports_incomplete_records_alongside_valid_releases() {
    use serde_json::json;
    let f = Forge::new();
    let git = |args: &[&str]| super::worktree_fixture_git(f.root(), f.root(), args);
    git(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "commit",
        "--allow-empty",
        "-m",
        "fixture",
    ]);
    git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);

    let marker = "<!-- champion:merge-risk-self-release -->";
    let cases = [
        (
            167,
            "OWNER",
            "**Champion self-release** at `e42f81f`. Confidence 0.97 against the 0.90 threshold.",
        ),
        (168, "OWNER", "Threshold 0.90"),
        (169, "OWNER", "Confidence — 1.3 (threshold 0.90)"),
        (170, "OWNER", "Confidence — 0.93 (threshold 0.90)"),
        (171, "NONE", "Confidence 0.99"),
        (172, "OWNER", "Minimum confidence: 0.90."),
        (173, "OWNER", "Required confidence: 0.90. Actual confidence: 0.97."),
        (174, "OWNER", "Threshold: 0.90 confidence."),
        (175, "OWNER", "Threshold: 0.90 confidence. Actual confidence: 0.97."),
        (176, "OWNER", "Confidence: 0.90 minimum. Actual confidence: 0.97."),
        (177, "OWNER", "1. Confidence was not recorded."),
        (
            178,
            "OWNER",
            "I assessed review depth at 0.97 confidence against the 0.90 threshold.",
        ),
        (179, "OWNER", "Self-release requires 0.90 confidence."),
        (180, "OWNER", "Self-release requires 0.90 confidence. Actual confidence: 0.97."),
        (181, "OWNER", "Release policy: >= 0.90 confidence. Actual confidence: 0.97."),
        (182, "OWNER", "Confidence: 0.90 (minimum). Actual confidence: 0.97."),
        // Soft-wrapped counterparts to 179, 180 and the release on 167.
        (183, "OWNER", "Self-release requires\n0.90 confidence."),
        (184, "OWNER", "Self-release requires\n0.90 confidence. Actual confidence: 0.97."),
        (
            185,
            "OWNER",
            "**Champion self-release** at `e42f81f`. Confidence\n0.97 against the 0.90 threshold.",
        ),
    ];
    let mut merged = Vec::new();
    let mut comments = json!({});
    for (pr, association, text) in cases {
        merged.push(json!({
            "number": pr,
            "mergedAt": "2025-01-01T00:00:00Z",
            "mergeCommit": {"oid": "abc"}
        }));
        comments[pr.to_string()] = json!([{
            "user": {"login": "reviewer"},
            "author_association": association,
            "body": format!("{marker}\n{text}")
        }]);
    }
    f.set("merged-prs", &json!(merged).to_string());
    f.set("calibration-comments", &comments.to_string());
    let args = [
        "champion-hold",
        "self-release-calibration",
        "--repo",
        "acme/role-probe",
    ];
    let out = f.call(DAEMON, &args, &[]);
    assert!(out.status.success(), "{out:?}");
    let report = String::from_utf8(out.stdout).unwrap();
    for expected in [
        "PR #167 confidence=0.97",
        "PR #170 confidence=0.93",
        "PR #168 omitted: missing confidence",
        "PR #169 omitted: confidence 1.3 is outside [0,1]",
        "PR #172 omitted: missing confidence",
        "PR #173 confidence=0.97",
        "PR #174 omitted: missing confidence",
        "PR #175 confidence=0.97",
        "PR #176 confidence=0.97",
        "PR #177 omitted: missing confidence",
        "PR #178 confidence=0.97",
        "PR #179 omitted: missing confidence",
        "PR #180 confidence=0.97",
        "PR #181 confidence=0.97",
        "PR #182 confidence=0.97",
        "PR #183 omitted: missing confidence",
        "PR #184 confidence=0.97",
        "PR #185 confidence=0.97",
        "[0.90,0.95) 1 0 100%",
        "[0.95,1.00] 10 0 100%",
    ] {
        assert!(report.contains(expected), "{report}");
    }
    assert!(!report.contains("#171"), "{report}");

    merged[3]["mergeCommit"] = json!(null);
    f.set("merged-prs", &json!(merged).to_string());
    let out = f.call(DAEMON, &args, &[]);
    assert_eq!(out.status.code(), Some(3));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("PR #170: merge commit unreadable"));
}

const RATIFICATION: &[&str] = &[
    "champion-hold",
    "ratification",
    "--pr",
    "12",
    "--repo",
    "acme/role-probe",
];

#[test]
fn ratification_walks_files_and_trusted_comments_and_refuses_partial_listings() {
    const WALK: &[(&str, &str)] = &[("LOOM_GH_PAGE_WALK", "1")];
    const NOTICE: &str =
        "<!-- champion:ratification-hold -->\n<!-- champion:hold-state head=abc -->";
    compare(|f, bin| {
        f.set("paginated-ratification", NOTICE);
        let refresh = f.call(bin, RATIFICATION, WALK);
        assert!(refresh.status.success(), "{refresh:?}");
        let stdout = String::from_utf8_lossy(&refresh.stdout);
        assert!(
            stdout.contains("verdict=hold action=hold") && stdout.contains(" held=true "),
            "{stdout}"
        );
        assert!(stdout.contains(" ee=- market=- "), "{stdout}");
        let stamp = stdout
            .split_whitespace()
            .find_map(|s| s.strip_prefix("reviews="))
            .unwrap();

        f.set(
            "paginated-ratification",
            &format!("{NOTICE}\n<!-- champion:ratification-reviews {stamp} -->"),
        );
        let paginated = f.call(bin, RATIFICATION, &[]);
        f.set("calls", "");
        let walked = f.call(bin, RATIFICATION, WALK);
        assert_eq!(walked, paginated);
        assert!(walked.status.success(), "{walked:?}");
        let stdout = String::from_utf8_lossy(&walked.stdout);
        assert!(stdout.contains("verdict=hold action=stands"), "{stdout}");
        assert!(stdout.contains("files=spec/workflow.md"));
        let calls = f.get("calls");
        for endpoint in ["pulls/12/files", "issues/12/comments"] {
            assert!(calls.contains(&format!("{endpoint}?per_page=100&page=2")), "{calls}");
        }
        let mut outputs = vec![refresh, walked];
        for (failure, diagnostic) in [
            ("fail-files", "file list"),
            ("fail-comments", "trusted comments"),
        ] {
            f.set(failure, "");
            let out = f.call(bin, RATIFICATION, WALK);
            assert_eq!(out.status.code(), Some(3), "{out:?}");
            assert!(out.stdout.is_empty());
            assert!(String::from_utf8_lossy(&out.stderr).contains(diagnostic), "{out:?}");
            fs::remove_file(f.root().join(failure)).unwrap();
            outputs.push(out);
        }
        outputs
    });
}

#[test]
fn ratification_file_limit_requires_a_complete_listing_and_warns_judge_before_approval() {
    use serde_json::json;
    let f = Forge::new();
    let head = "0123456789abcdef0123456789abcdef01234567";
    let pin = json!({"repo": "acme/role-probe", "path": "key.md", "commit": head});
    f.set(
        ".loom/config.json",
        &json!({
            "ratificationLane": {"enabled":true, "ee":pin, "market":pin}
        })
        .to_string(),
    );
    for (reported, listed, rc, reads_files) in [
        (Some(2999), 2999, 0, true),
        (Some(3000), 3000, 0, true),
        (Some(2999), 2998, 3, true),
        (None, 1, 3, false),
        (Some(3001), 3000, 3, false),
    ] {
        let files: Vec<_> = (0..listed)
            .map(|i| json!({"filename": format!("raw/{i}.txt"), "status": "added"}))
            .collect();
        let mut pull =
            json!({"head":{"sha":head}, "base":{"repo":{"full_name":"acme/role-probe"}}});
        if let Some(n) = reported {
            pull["changed_files"] = json!(n);
        }
        f.set(
            "api-responses",
            &json!({
                "pulls/12": pull, "pulls/12/files": files, "issues/12/comments": []
            })
            .to_string(),
        );
        f.set("calls", "");
        let out = f.call(DAEMON, RATIFICATION, &[]);
        assert_eq!(out.status.code(), Some(rc), "reported={reported:?}, listed={listed}: {out:?}");
        assert_eq!(f.get("calls").contains("/files"), reads_files);
        if rc == 0 {
            assert!(String::from_utf8_lossy(&out.stdout).contains("verdict=clear"));
        } else {
            assert!(out.stdout.is_empty());
        }
    }

    let gate = f.call(
        DAEMON,
        &[
            "forge",
            "verdict-gate",
            "12",
            "--repo",
            "acme/role-probe",
            "--sha",
            head,
            "--verdict",
            "approved",
        ],
        &[],
    );
    assert_eq!(gate.status.code(), Some(3), "{gate:?}");
    let line = String::from_utf8(gate.stdout).unwrap();
    assert!(line.starts_with("LOOM-VERDICT-GATE REFUSE"), "{line}");
    assert!(
        line.contains("3001") && line.contains("Pack raw records") && line.contains("split the PR"),
        "{line}"
    );
    assert!(!f.get("calls").contains("/files"));
}

#[test]
fn ratification_reads_authors_only_for_a_pending_doctor_handoff() {
    use serde_json::json;
    let f = Forge::new();
    let head = "0123456789abcdef0123456789abcdef01234567";
    let hold =
        format!("<!-- champion:ratification-hold -->\n<!-- champion:hold-state head={head} -->");
    let released = format!("<!-- champion:ratification-release-respected -->\n<!-- champion:hold-state head={head} -->");
    let routed = format!("{released}\n<!-- champion:ratification-doctor head={head} -->");
    let rejection = format!("<!-- RATIFY-KEY: ee verdict=request-changes block=acme/role-probe#12 sha={head} reviewer=ratification-ee date=2026-12-03T12:00:00Z -->");

    let tick = |declares: bool, history: &[&str], commit_count: u64| {
        let comments: Vec<_> = history
            .iter()
            .enumerate()
            .map(|(id, body)| {
                json!({
                    "id": id + 1, "body": body, "user": {"login": "maintainer"},
                    "author_association": "OWNER", "created_at": "2026-12-03T12:00:00Z",
                    "html_url": format!("https://example/pull/12#issuecomment-{}", id + 1),
                })
            })
            .collect();
        let responses = json!({
            "pulls/12": {"head": {"sha": head}, "base": {"repo": {"full_name": "acme/role-probe"}},
                         "user": {"login": "author"}, "commits": commit_count, "changed_files": 1},
            "pulls/12/files": [{"filename": "spec/workflow.md", "status": "modified"}],
            "contents/spec/workflow.md": if declares { "Ratified only by the operator." } else { "Draft." },
            "issues/12/comments": comments,
            "pulls/12/commits": [{"author": {"login": "author"}}],
        });
        f.set("api-responses", &responses.to_string());
        f.set("calls", "");
        f.call(DAEMON, RATIFICATION, &[])
    };
    let assert_action = |out: &Output, action: &str| {
        assert!(out.status.success(), "{action}: {out:?}");
        let line = String::from_utf8_lossy(&out.stdout);
        assert!(line.contains(&format!(" action={action} ")), "{line}");
        assert!(line.contains(" ee=request-changes "), "{line}");
    };
    let standing = [hold.as_str(), rejection.as_str()];
    for (declares, history, action) in [
        (true, &[hold.as_str(), &rejection, "clear the hold"][..], "release"),
        (true, &[rejection.as_str(), &released], "none"),
        (true, &[rejection.as_str(), &routed], "routed"),
        (false, &[rejection.as_str()][..], "none"),
        (false, standing.as_slice(), "clear"),
    ] {
        assert_action(&tick(declares, history, 251), action);
        assert!(!f.get("calls").contains("/pulls/12/commits"), "{action}");
    }

    assert_action(&tick(true, &standing, 1), "doctor");
    assert!(f.get("calls").contains("/pulls/12/commits"));
    let refused = tick(true, &standing, 251);
    assert_eq!(refused.status.code(), Some(3), "{refused:?}");
    assert!(refused.stdout.is_empty());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("author set could not be read"));
}

#[test]
fn curation_retries_complete_stale_cleanup() {
    compare(|f, bin| {
        f.set("labels", r#"["points:2","important"]"#);
        f.set("body", "<!-- loom:points=x -->");
        let invalid = f.call(bin, CURATE, &[]);
        assert!(!invalid.status.success());
        assert!(String::from_utf8_lossy(&invalid.stderr).contains("malformed"), "{invalid:?}");
        assert_eq!(f.get("labels"), r#"["points:2","important"]"#);
        f.set("body", "<!-- loom:points=5 -->");
        f.set("fail-edit", "");
        let partial = f.call(bin, CURATE, &[]);
        assert!(!partial.status.success());
        assert!(f.get("labels").contains("points:2") && f.get("labels").contains("points:5"));
        fs::remove_file(f.root().join("fail-edit")).unwrap();
        let done = f.call(bin, CURATE, &[]);
        let retry = f.call(bin, CURATE, &[]);
        assert!(done.status.success() && retry.status.success(), "{done:?}");
        assert_eq!(f.get("labels"), r#"["important", "loom:curated", "points:5"]"#);
        vec![invalid, partial, done, retry]
    });
}

#[test]
fn notification_preview_unpark_failure_and_retry() {
    compare(|f, bin| {
        f.set("body", PARK);
        f.set("labels", r#"["loom:blocked"]"#);
        let mut preview = NOTIFY.to_vec();
        preview.push("--dry-run");
        let dry = f.call(bin, &preview, &[]);
        assert!(String::from_utf8_lossy(&dry.stdout).contains("would unpark"), "{dry:?}");
        assert_eq!(f.get("labels"), r#"["loom:blocked"]"#);
        f.set("fail-edit", "");
        let failure = f.call(bin, &["notify-cleared-blockers", "--resweep"], &[]);
        assert!(failure.status.success());
        assert!(
            String::from_utf8_lossy(&failure.stderr).contains("unpark failed"),
            "{failure:?}"
        );
        assert_eq!(f.get("labels"), r#"["loom:blocked"]"#);
        let calls = f.get("calls");
        assert!(calls.contains("\"--add-label\", \"loom:curated\""), "{calls}");
        assert!(!calls.contains("\"--remove-label\", \"loom:blocked\""), "{calls}");
        assert!(f.get("comments").is_empty());
        let ordinary = f.call(bin, NOTIFY, &[]);
        let comment = f.get("comments");
        assert!(comment.contains("loom:blocker-cleared:#10") && !comment.contains("**Unparked**"));
        let retry = f.call(bin, NOTIFY, &[]);
        assert_eq!(f.get("comments"), comment);
        fs::remove_file(f.root().join("fail-edit")).unwrap();
        let success = f.call(bin, &["notify-cleared-blockers", "--resweep"], &[]);
        assert_eq!(f.get("labels"), r#"["loom:curated"]"#);
        assert!(f.get("comments").contains("**Unparked**"));
        vec![dry, failure, ordinary, retry, success]
    });
}

/// #17441: an eligible Curator park that still carries `loom:triage` returns
/// to Curator instead of being marked curated, and a `loom:curated` beside
/// `loom:triage` does not survive it. A park without `loom:triage` keeps the
/// #13331 restoration. From either binary, the resulting labels, the notice,
/// the report and the label journal state the same transition.
#[test]
fn notification_unparks_to_exactly_one_stage_label() {
    for (labels, want, report, journal, notice, unsaid) in [
        // A pre-curation park: the iapyx#34 shape.
        (
            r#"["loom:blocked","loom:triage"]"#,
            r#"["loom:triage"]"#,
            "unparked to loom:triage",
            "12:-loom:blocked",
            "has returned to Curator",
            "restored",
        ),
        // Both stage labels on input: loom:triage stays, alone.
        (
            r#"["loom:blocked","loom:curated","loom:triage"]"#,
            r#"["loom:triage"]"#,
            "unparked to loom:triage",
            "12:-loom:blocked,-loom:curated",
            "has returned to Curator",
            "restored",
        ),
        // A curated park that kept its label, and one that lost it.
        (
            r#"["loom:blocked","loom:curated"]"#,
            r#"["loom:curated"]"#,
            "unparked to loom:curated",
            "12:-loom:blocked",
            "`loom:curated` restored",
            "returned to Curator",
        ),
        (
            r#"["loom:blocked"]"#,
            r#"["loom:curated"]"#,
            "unparked to loom:curated",
            "12:+loom:curated,-loom:blocked",
            "`loom:curated` restored",
            "returned to Curator",
        ),
    ] {
        compare(|f, bin| {
            f.set("body", PARK);
            f.set("labels", labels);
            let mut preview = NOTIFY.to_vec();
            preview.push("--dry-run");
            let dry = f.call(bin, &preview, &[]);
            let preview = String::from_utf8_lossy(&dry.stdout);
            assert!(
                preview.contains(&report.replacen("unparked", "would unpark", 1)),
                "{labels}: {dry:?}"
            );
            assert_eq!(f.get("labels"), labels, "a dry run writes nothing");
            assert!(f.get("comments").is_empty(), "a dry run posts nothing");

            let (out, attrs) = f.call_traced(bin, NOTIFY, &[]);
            assert!(out.status.success(), "{labels}: {out:?}");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                stdout.contains("notified issue #12") && stdout.contains(report),
                "{labels}: {stdout}"
            );
            assert_eq!(f.get("labels"), want, "the resulting labels of {labels}");
            let comment = f.get("comments");
            assert!(comment.contains("**Unparked**"), "{labels}: {comment}");
            assert!(comment.contains(notice) && !comment.contains(unsaid), "{labels}: {comment}");
            // No curation is recorded, and no work is promoted.
            assert!(!comment.contains("loom:points="), "{labels}: {comment}");
            assert!(
                comment.contains("Promotion to `loom:issue` is unchanged"),
                "{labels}: {comment}"
            );
            assert_eq!(
                attrs.get("loom.output.labels").map(String::as_str),
                Some(journal),
                "{labels}: the journal states the actual mutations"
            );
            vec![dry, out]
        });
    }
}

#[test]
fn notification_uses_stage_labels_at_the_write_boundary() {
    compare(|f, bin| {
        f.set("body", PARK);
        f.set("labels", r#"["loom:blocked","loom:curated","loom:triage"]"#);
        f.set("labels-during-blocker-read", r#"["loom:blocked","loom:curated"]"#);
        let (out, attrs) = f.call_traced(bin, NOTIFY, &[]);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(f.get("labels"), r#"["loom:curated"]"#);
        assert!(f.get("comments").contains("`loom:curated` restored"));
        assert!(String::from_utf8_lossy(&out.stdout).contains("unparked to loom:curated"));
        assert_eq!(attrs.get("loom.output.labels").map(String::as_str), Some("12:-loom:blocked"));
        vec![out]
    });
}

/// A blocker that reopens while the writer waits for the lock must defer the
/// release: the evidence that authorizes it is read again after the wait.
#[test]
fn notification_rereads_blockers_after_the_lock_wait() {
    compare(|f, bin| {
        f.set("body", PARK);
        f.set("labels", r#"["loom:blocked","loom:triage"]"#);
        f.set("reopen-blocker-after-first-read", "");
        let out = f.call(bin, NOTIFY, &[]);
        assert_eq!(f.get("labels"), r#"["loom:blocked","loom:triage"]"#);
        assert!(f.get("comments").is_empty());
        assert!(!f.get("calls").contains("\"edit\""));
        assert!(String::from_utf8_lossy(&out.stderr).contains("unpark deferred"));
        vec![out]
    });
}

#[test]
fn notification_checks_a_blocker_added_to_the_thread_before_releasing() {
    let labels = r#"["loom:blocked","loom:triage","loom:curated"]"#;
    let comment = "\"Blocked by #11\"\n";
    // A new comment and an edited comment with the same count must both
    // contribute their current citations after the lock wait.
    for initial in [comment, "", "\"Investigating\"\n"] {
        compare(|f, bin| {
            f.set("body", PARK);
            f.set("labels", labels);
            f.set("comments", initial);
            if initial != comment {
                fs::create_dir(f.root().join("after-lock")).unwrap();
                f.set("after-lock/comments", comment);
            }
            let out = f.call(bin, NOTIFY, &[]);
            assert!(out.status.success(), "{out:?}");
            assert_eq!(f.get("labels"), labels);
            assert!(!f.get("calls").contains("\"edit\""));
            assert!(f.get("calls").contains("/issues/11"), "new citation was never read");
            assert!(!f.get("comments").contains("**Unparked**"));
            if initial != comment {
                assert_eq!(f.get("comments"), comment, "no notice from stale discovery");
                assert!(String::from_utf8_lossy(&out.stderr).contains("unpark deferred"));
            }
            vec![out]
        });
    }
}

#[test]
fn notification_removes_the_queue_label_only_for_a_currently_finished_split() {
    for (initial, reopen) in [("CLOSED", false), ("OPEN", false), ("CLOSED", true)] {
        compare(|f, bin| {
            f.set("body", PARK);
            f.set("labels", r#"["loom:blocked","loom:triage","loom:issue"]"#);
            f.set("split-child-state", initial);
            if reopen {
                fs::create_dir(f.root().join("after-lock")).unwrap();
                f.set("after-lock/split-child-state", "OPEN");
            }
            let (out, attrs) = f.call_traced(bin, NOTIFY, &[]);
            assert!(out.status.success(), "{out:?}");
            let closed = initial == "CLOSED" && !reopen;
            let expected = if closed {
                vec!["loom:triage"]
            } else {
                vec!["loom:issue", "loom:triage"]
            };
            assert_eq!(serde_json::from_str::<Vec<String>>(&f.get("labels")).unwrap(), expected);
            let comment = f.get("comments");
            assert_eq!(comment.lines().count(), 1);
            assert!(comment.contains("has returned to Curator"));
            assert_eq!(comment.contains("children are all closed (#13)"), closed);
            let journal = if closed {
                "12:-loom:blocked,-loom:issue"
            } else {
                "12:-loom:blocked"
            };
            assert_eq!(attrs.get("loom.output.labels").map(String::as_str), Some(journal));
            vec![out]
        });
    }
}

#[test]
fn notification_rereads_blockers_after_the_stage_edit() {
    let added_blocker = "\"Blocked by #11\"\n";
    for (initial, change, value, expected_comments) in [
        ("", "comments", added_blocker, added_blocker),
        ("\"Investigating\"\n", "comments", added_blocker, added_blocker),
        (
            "",
            "api-responses",
            r#"{"issues/10":{"number":10,"state":"open","labels":[]}}"#,
            "",
        ),
    ] {
        compare(|f, bin| {
            f.set("body", PARK);
            f.set("labels", r#"["loom:blocked","loom:triage","loom:curated"]"#);
            f.set("comments", initial);
            fs::create_dir(f.root().join("after-stage-edit")).unwrap();
            f.set(&format!("after-stage-edit/{change}"), value);

            let (out, attrs) = f.call_traced(bin, NOTIFY, &[]);
            assert!(out.status.success(), "{out:?}");
            assert_eq!(f.get("labels"), r#"["loom:blocked", "loom:triage"]"#, "{change}: {out:?}");
            assert_eq!(f.get("comments"), expected_comments);
            assert!(!f
                .get("calls")
                .contains(r#""--remove-label", "loom:blocked""#));
            assert!(String::from_utf8_lossy(&out.stderr).contains("unpark deferred"));
            assert!(!attrs.contains_key("loom.output.labels"), "{attrs:?}");
            vec![out]
        });
    }
}

#[test]
fn notification_rechecks_the_split_after_the_stage_edit() {
    compare(|f, bin| {
        f.set("body", PARK);
        f.set("labels", r#"["loom:blocked","loom:curated","loom:issue","loom:triage"]"#);
        f.set("split-child-state", "CLOSED");
        fs::create_dir(f.root().join("after-stage-edit")).unwrap();
        f.set("after-stage-edit/split-child-state", "OPEN");

        let (out, attrs) = f.call_traced(bin, NOTIFY, &[]);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(f.get("labels"), r#"["loom:issue", "loom:triage"]"#, "{out:?}");
        let comment = f.get("comments");
        assert_eq!(comment.lines().count(), 1);
        assert!(comment.contains("has returned to Curator"));
        assert!(!comment.contains("children are all closed"));
        assert_eq!(
            attrs.get("loom.output.labels").map(String::as_str),
            Some("12:-loom:blocked,-loom:curated")
        );
        vec![out]
    });
}

/// #17729: a child that reopens between the split check and the release must
/// not take the tracker out of the queue. The notice reads the children
/// again before it is posted: it puts `loom:issue` back, says so, and never
/// calls the tracker finished.
#[test]
fn notification_restores_the_queue_label_when_a_child_reopens_before_the_release() {
    compare(|f, bin| {
        f.set("body", PARK);
        f.set("labels", r#"["loom:blocked","loom:triage","loom:issue"]"#);
        f.set("split-child-state", "CLOSED");
        f.set("reopen-child-after-release", "");
        let (out, attrs) = f.call_traced(bin, NOTIFY, &[]);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(f.get("labels"), r#"["loom:issue", "loom:triage"]"#);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("notified issue #12") && stdout.contains("unparked to loom:triage"),
            "{stdout}"
        );
        let comment = f.get("comments");
        assert_eq!(comment.lines().count(), 1, "{comment}");
        assert!(comment.contains("has returned to Curator"), "{comment}");
        assert!(
            comment.contains("`loom:issue` was removed with the hold and has been put back"),
            "{comment}"
        );
        assert!(!comment.contains("children are all closed"), "{comment}");
        assert_eq!(
            attrs.get("loom.output.labels").map(String::as_str),
            Some("12:+loom:issue,-loom:blocked,-loom:issue"),
            "the journal states both mutations: {attrs:?}"
        );
        let again = f.call(bin, NOTIFY, &[]);
        assert_eq!(f.get("comments"), comment, "the notice is not repeated");
        assert!(!String::from_utf8_lossy(&again.stdout).contains("notified issue #12"));
        vec![out, again]
    });
}

/// #17729: a notice retained by a failed delivery is checked the same way
/// when a later run posts it.
#[test]
fn notification_checks_the_children_again_before_posting_a_retained_notice() {
    compare(|f, bin| {
        f.set("body", PARK);
        f.set("labels", r#"["loom:blocked","loom:triage","loom:issue"]"#);
        f.set("split-child-state", "CLOSED");
        f.set("fail-read-after-release", "");
        let first = f.call(bin, NOTIFY, &[]);
        assert_eq!(f.get("labels"), r#"["loom:triage"]"#, "{first:?}");
        assert!(f.get("comments").is_empty());
        fs::remove_file(f.root().join("fail-read-after-release")).unwrap();
        f.set("reopen-child-after-release", "");
        let (retry, attrs) = f.call_traced(bin, NOTIFY, &[]);
        assert_eq!(f.get("labels"), r#"["loom:issue", "loom:triage"]"#, "{retry:?}");
        let comment = f.get("comments");
        assert_eq!(comment.lines().count(), 1, "{comment}");
        assert!(
            comment.contains("has been put back") && comment.contains("loom:blocker-cleared:#10"),
            "{comment}"
        );
        assert!(!comment.contains("children are all closed"), "{comment}");
        assert_eq!(attrs.get("loom.output.labels").map(String::as_str), Some("12:+loom:issue"));
        vec![first, retry]
    });
}

/// #17729: a split state that cannot be read before the release keeps the
/// hold. Neither dropping `loom:issue` nor leaving it is known to be right.
#[test]
fn notification_keeps_the_hold_while_the_split_state_is_unreadable() {
    compare(|f, bin| {
        let held = r#"["loom:blocked", "loom:triage", "loom:issue"]"#;
        f.set("body", PARK);
        f.set("labels", held);
        f.set("split-child-state", "CLOSED");
        f.set("fail-split-read", "");
        let (out, attrs) = f.call_traced(bin, NOTIFY, &[]);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(f.get("labels"), held);
        assert!(f.get("comments").is_empty());
        assert!(!f.get("calls").contains("\"edit\""));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("unpark deferred") && stderr.contains("the split state of #12"),
            "{stderr}"
        );
        assert!(!attrs.contains_key("loom.output.labels"), "{attrs:?}");
        fs::remove_file(f.root().join("fail-split-read")).unwrap();
        let (recovered, attrs) = f.call_traced(bin, NOTIFY, &[]);
        assert_eq!(f.get("labels"), r#"["loom:triage"]"#, "{recovered:?}");
        assert!(f.get("comments").contains("children are all closed (#13)"));
        assert_eq!(
            attrs.get("loom.output.labels").map(String::as_str),
            Some("12:-loom:blocked,-loom:issue")
        );
        vec![out, recovered]
    });
}

/// #17729: a split state that cannot be read after the release posts no
/// "all children are closed" claim and stays retryable.
#[test]
fn notification_claims_nothing_while_the_children_are_unreadable_after_the_release() {
    compare(|f, bin| {
        f.set("body", PARK);
        f.set("labels", r#"["loom:blocked","loom:triage","loom:issue"]"#);
        f.set("split-child-state", "CLOSED");
        f.set("fail-split-read-after-release", "");
        let (first, attrs) = f.call_traced(bin, NOTIFY, &[]);
        assert_eq!(f.get("labels"), r#"["loom:triage"]"#, "{first:?}");
        assert!(f.get("comments").is_empty(), "no claim from an unreadable read");
        let stderr = String::from_utf8_lossy(&first.stderr);
        assert!(
            stderr.contains("the split state of #12") && stderr.contains("could not be read"),
            "{stderr}"
        );
        assert_eq!(
            attrs.get("loom.output.labels").map(String::as_str),
            Some("12:-loom:blocked,-loom:issue")
        );
        fs::remove_file(f.root().join("fail-split-read-after-release")).unwrap();
        let (retry, attrs) = f.call_traced(bin, NOTIFY, &[]);
        assert_eq!(f.get("labels"), r#"["loom:triage"]"#, "{retry:?}");
        assert!(f.get("comments").contains("children are all closed (#13)"));
        assert!(!attrs.contains_key("loom.output.labels"), "recovery did not edit labels");
        vec![first, retry]
    });
}

/// #17729: putting the label back is part of the delivery. A restore that
/// fails, or a notice rejected after it, keeps the receipt, and the next
/// matching trigger finishes both.
#[test]
fn notification_retries_the_queue_label_it_could_not_put_back() {
    for (failure, restored) in [("fail-edit", false), ("reject-comment", true)] {
        compare(|f, bin| {
            f.set("body", PARK);
            f.set("labels", r#"["loom:blocked","loom:triage","loom:issue"]"#);
            f.set("split-child-state", "CLOSED");
            f.set("reopen-child-after-release", "");
            fs::create_dir(f.root().join("after-release")).unwrap();
            f.set(&format!("after-release/{failure}"), "");
            let first = f.call(bin, NOTIFY, &[]);
            let stderr = String::from_utf8_lossy(&first.stderr);
            assert!(stderr.contains("retained for retry"), "{failure}: {first:?}");
            assert!(f.get("comments").is_empty(), "{failure}: no notice without the label");
            assert_eq!(
                f.get("labels"),
                if restored {
                    r#"["loom:issue", "loom:triage"]"#
                } else {
                    r#"["loom:triage"]"#
                },
                "{failure}"
            );
            fs::remove_file(f.root().join(failure)).unwrap();
            let (retry, attrs) = f.call_traced(bin, NOTIFY, &[]);
            assert_eq!(f.get("labels"), r#"["loom:issue", "loom:triage"]"#, "{failure}: {retry:?}");
            let comment = f.get("comments");
            assert_eq!(comment.lines().count(), 1, "{failure}: {comment}");
            assert!(comment.contains("has been put back"), "{failure}: {comment}");
            assert_eq!(
                attrs.get("loom.output.labels").map(String::as_str),
                (!restored).then_some("12:+loom:issue"),
                "{failure}: the journal states the restore and nothing else"
            );
            vec![first, retry]
        });
    }
}

#[test]
fn notification_leaves_a_new_hold_in_place() {
    compare(|f, bin| {
        f.set("body", PARK);
        f.set("labels", r#"["loom:blocked","loom:triage"]"#);
        let held = r#"["loom:blocked", "loom:operator", "loom:triage"]"#;
        f.set("labels-during-blocker-read", held);
        let (out, attrs) = f.call_traced(bin, NOTIFY, &[]);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(f.get("labels"), held);
        assert!(f.get("comments").is_empty());
        assert!(!f.get("calls").contains("\"edit\""));
        assert!(String::from_utf8_lossy(&out.stderr).contains("unpark deferred"));
        assert!(!attrs.contains_key("loom.output.labels"), "{attrs:?}");
        vec![out]
    });
}

#[test]
fn notification_keeps_the_hold_when_triage_disappears_during_stage_edit() {
    compare(|f, bin| {
        f.set("body", PARK);
        f.set("labels", r#"["loom:blocked","loom:curated","loom:triage"]"#);
        f.set("triage-removed-during-stage-edit", "");
        let (out, attrs) = f.call_traced(bin, NOTIFY, &[]);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(f.get("labels"), r#"["loom:blocked"]"#);
        assert!(f.get("comments").is_empty());
        assert!(String::from_utf8_lossy(&out.stderr)
            .contains("labels changed while settling the stage"));
        assert!(!attrs.contains_key("loom.output.labels"), "{attrs:?}");
        vec![out]
    });
}

#[test]
fn notification_requires_a_confirmed_stage_before_claiming_success() {
    compare(|f, bin| {
        f.set("body", PARK);
        f.set("labels", r#"["loom:blocked","loom:curated","loom:triage"]"#);
        f.set("labels-after-edit", "[]");
        let (out, attrs) = f.call_traced(bin, NOTIFY, &[]);
        assert!(out.status.success(), "{out:?}");
        assert!(f.get("calls").contains("\"edit\""));
        assert!(f.get("comments").is_empty());
        assert!(!String::from_utf8_lossy(&out.stdout).contains("unparked"));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("unpark result could not be confirmed")
        );
        assert!(!attrs.contains_key("loom.output.labels"), "{attrs:?}");
        vec![out]
    });
}

#[test]
fn notification_retries_an_unconfirmed_release_for_the_matching_trigger() {
    compare(|f, bin| {
        f.set("body", PARK);
        f.set("labels", r#"["loom:blocked","loom:triage"]"#);
        f.set("fail-read-after-release", "");
        let (first, attrs) = f.call_traced(bin, NOTIFY, &[]);
        assert!(first.status.success(), "{first:?}");
        assert_eq!(f.get("labels"), r#"["loom:triage"]"#);
        assert!(f.get("comments").is_empty());
        assert!(!attrs.contains_key("loom.output.labels"));
        fs::remove_file(f.root().join("fail-read-after-release")).unwrap();

        f.set("calls", "");
        let other = f.call(bin, &["notify-cleared-blockers", "--closed", "8"], &[]);
        let preview = f.call(bin, &["notify-cleared-blockers", "--resweep", "--dry-run"], &[]);
        assert!(f.get("comments").is_empty());
        assert!(String::from_utf8_lossy(&preview.stdout).contains("would notify issue #12"));
        assert!(!String::from_utf8_lossy(&preview.stdout).contains("would unpark"));

        let (retry, attrs) = f.call_traced(bin, NOTIFY, &[]);
        assert!(
            String::from_utf8_lossy(&retry.stdout).contains("unparked to loom:triage"),
            "{retry:?}"
        );
        let notice = f.get("comments");
        assert_eq!(notice.lines().count(), 1);
        assert!(
            notice.contains("returned to Curator") && notice.contains("loom:blocker-cleared:#10")
        );
        assert!(!attrs.contains_key("loom.output.labels"), "recovery did not edit labels");
        let again = f.call(bin, NOTIFY, &[]);
        assert_eq!(f.get("comments"), notice);
        assert!(!f.get("calls").contains("\"edit\""));
        vec![first, other, preview, retry, again]
    });
}

#[test]
fn notification_resweep_waits_for_the_expected_stage_after_an_unreadable_release() {
    compare(|f, bin| {
        f.set("body", PARK);
        f.set("labels", r#"["loom:blocked","loom:triage","loom:curated"]"#);
        f.set("labels-after-edit", "[]");
        f.set("fail-read-after-release", "");
        let (first, attrs) = f.call_traced(bin, NOTIFY, &[]);
        assert_eq!(f.get("labels"), "[]");
        assert!(f.get("comments").is_empty());
        assert!(!attrs.contains_key("loom.output.labels"));
        fs::remove_file(f.root().join("fail-read-after-release")).unwrap();
        let resweep = &["notify-cleared-blockers", "--resweep"];
        let mismatch = f.call(bin, resweep, &[]);
        assert!(String::from_utf8_lossy(&mismatch.stderr).contains("labels differ from the edit"));
        assert!(f.get("comments").is_empty());
        f.set("labels", r#"["loom:triage"]"#);
        let confirmed = f.call(bin, resweep, &[]);
        assert!(String::from_utf8_lossy(&confirmed.stdout).contains("notified issue #12"));
        let again = f.call(bin, resweep, &[]);
        let notice = f.get("comments");
        assert_eq!(notice.lines().count(), 1);
        assert!(notice.contains("returned to Curator") && !notice.contains("unconfirmed"));
        vec![first, mismatch, confirmed, again]
    });
}

/// #17728: once the issue has moved past the stage a pending notice was to
/// announce — here Curator finished the pass — the next matching trigger
/// retires the receipt and says why instead of replaying the mismatch. A dry
/// run, an unreadable thread or issue and a mismatch with no forward progress
/// each keep it, and the retiring run posts nothing and edits no labels.
#[test]
fn notification_retires_a_pending_notice_once_the_issue_moves_past_its_stage() {
    compare(|f, bin| {
        f.set("body", PARK);
        f.set("labels", r#"["loom:blocked","loom:triage"]"#);
        f.set("reject-comment", "");
        let first = f.call(bin, NOTIFY, &[]);
        assert!(
            String::from_utf8_lossy(&first.stderr).contains("retained for retry"),
            "{first:?}"
        );
        assert_eq!(f.get("labels"), r#"["loom:triage"]"#);
        fs::remove_file(f.root().join("reject-comment")).unwrap();

        // Curation is mid-pass: both stage labels, no finished stage yet.
        f.set("labels", r#"["loom:curated","loom:triage"]"#);
        let mid_pass = f.call(bin, NOTIFY, &[]);
        assert!(
            String::from_utf8_lossy(&mid_pass.stderr).contains("labels differ from the edit"),
            "{mid_pass:?}"
        );

        // An unreadable comment thread or issue is not evidence either: the
        // thread says whether the notice landed, and the issue how the stage
        // stands.
        f.set("labels", r#"["loom:curated"]"#);
        f.set("fail-notice-comments", "");
        let blind = f.call(bin, NOTIFY, &[]);
        assert!(
            String::from_utf8_lossy(&blind.stderr)
                .contains("could not verify the pending unpark notice"),
            "{blind:?}"
        );
        fs::remove_file(f.root().join("fail-notice-comments")).unwrap();
        f.set("fail-read-after-release", "");
        let unreadable = f.call(bin, NOTIFY, &[]);
        assert!(
            String::from_utf8_lossy(&unreadable.stderr).contains("could not be confirmed"),
            "{unreadable:?}"
        );
        fs::remove_file(f.root().join("fail-read-after-release")).unwrap();

        let dry = f.call(bin, &["notify-cleared-blockers", "--resweep", "--dry-run"], &[]);
        let stderr = String::from_utf8_lossy(&dry.stderr);
        assert!(stderr.contains("superseded") && stderr.contains("loom:curated"), "{dry:?}");
        assert!(!String::from_utf8_lossy(&dry.stdout).contains("would notify"), "{dry:?}");

        f.set("calls", "");
        let retired = f.call(bin, NOTIFY, &[]);
        let stderr = String::from_utf8_lossy(&retired.stderr);
        assert!(
            stderr.contains("superseded")
                && stderr.contains("moved from loom:triage to loom:curated"),
            "{retired:?}"
        );
        let calls = f.get("calls");
        assert!(!calls.contains("\"edit\"") && !calls.contains("\"comment\""), "{calls}");
        assert!(f.get("comments").is_empty());

        // The receipt is gone: a further trigger has nothing to replay.
        let again = f.call(bin, NOTIFY, &[]);
        assert!(again.stderr.is_empty(), "{again:?}");
        assert!(!String::from_utf8_lossy(&again.stdout).contains("#12"), "{again:?}");
        vec![first, mid_pass, blind, unreadable, dry, retired, again]
    });
}

#[test]
fn notification_recovers_from_failed_or_unacknowledged_writes() {
    for failure in ["reject-comment", "lose-comment-reply", "lose-release-reply"] {
        compare(|f, bin| {
            f.set("body", PARK);
            f.set("labels", r#"["loom:blocked","loom:curated"]"#);
            f.set(failure, "");
            let first = f.call(bin, NOTIFY, &[]);
            assert!(String::from_utf8_lossy(&first.stderr).contains("retained for retry"));
            assert_eq!(f.get("labels"), r#"["loom:curated"]"#);
            assert_eq!(
                f.get("comments").lines().count(),
                usize::from(failure == "lose-comment-reply")
            );
            fs::remove_file(f.root().join(failure)).unwrap();
            let recovered = f.call(bin, &["notify-cleared-blockers", "--resweep"], &[]);
            let again = f.call(bin, NOTIFY, &[]);
            let notice = f.get("comments");
            assert_eq!(notice.lines().count(), 1);
            assert!(notice.contains("`loom:curated` restored"));
            vec![first, recovered, again]
        });
    }
}

#[test]
fn notification_keeps_the_hold_if_it_cannot_save_the_notice() {
    compare(|f, bin| {
        f.set("body", PARK);
        f.set("labels", r#"["loom:blocked","loom:triage"]"#);
        let invalid_dir = f.root().join("body"); // already a regular file
        let out = f.call(bin, NOTIFY, &[("XDG_STATE_HOME", invalid_dir.to_str().unwrap())]);
        assert!(!out.stderr.is_empty());
        assert_eq!(f.get("labels"), r#"["loom:blocked","loom:triage"]"#);
        assert!(f.get("comments").is_empty());
        assert!(!f.get("calls").contains("\"edit\""));
        vec![out]
    });
}

#[test]
fn notification_concurrent_retries_share_one_delivery() {
    let f = Forge::new();
    f.set("body", PARK);
    f.set("labels", r#"["loom:blocked","loom:triage"]"#);
    f.set("fail-read-after-release", "");
    let first = f.call(TOOLS, NOTIFY, &[]);
    assert!(first.status.success() && f.get("comments").is_empty());
    fs::remove_file(f.root().join("fail-read-after-release")).unwrap();
    // A concurrent documentation edit leaves the same Curator park.
    f.set("body", &format!("Updated description.\n{PARK}"));
    std::thread::scope(|scope| {
        let a = scope.spawn(|| f.call(TOOLS, NOTIFY, &[]));
        let b = scope.spawn(|| f.call(DAEMON, &["notify-cleared-blockers", "--resweep"], &[]));
        let outputs = [a.join().unwrap(), b.join().unwrap()];
        assert!(outputs.iter().all(|o| o.status.success()));
        assert_eq!(
            outputs
                .iter()
                .filter(|o| String::from_utf8_lossy(&o.stdout).contains("notified issue #12"))
                .count(),
            1,
            "{outputs:?}"
        );
    });
    assert_eq!(f.get("comments").lines().count(), 1);
}

#[test]
fn notification_retires_a_pending_notice_when_the_park_is_replaced() {
    compare(|f, bin| {
        f.set("body", PARK);
        f.set("labels", r#"["loom:blocked","loom:triage"]"#);
        f.set("fail-read-after-release", "");
        let first = f.call(bin, NOTIFY, &[]);
        fs::remove_file(f.root().join("fail-read-after-release")).unwrap();
        f.set("body", &PARK.replace("#10", "#11"));
        let superseded = f.call(bin, NOTIFY, &[]);
        assert!(String::from_utf8_lossy(&superseded.stderr).contains("park changed"));
        f.set("body", PARK);
        let again = f.call(bin, NOTIFY, &[]);
        assert!(f.get("comments").is_empty());
        vec![first, superseded, again]
    });
}

/// #17441: the routing changed nothing about eligibility. A triage issue
/// whose Curator park still names an open blocker keeps its hold — and, on the
/// two-label shape, keeps both stage labels: the notice is the comment-only
/// advisory and no label moves.
#[test]
fn a_parked_triage_issue_with_an_open_blocker_keeps_its_hold() {
    let labels = r#"["loom:blocked","loom:curated","loom:triage"]"#;
    compare(|f, bin| {
        f.set(
            "body",
            &format!(
                "{PARK}\n<!-- loom:park Blocked by: #11 by=curator at=2026-01-01T00:00:00Z -->"
            ),
        );
        f.set("labels", labels);
        let (out, attrs) = f.call_traced(bin, NOTIFY, &[]);
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("notified issue #12"), "{stdout}");
        assert!(!stdout.contains("unpark"), "a held park is not unparked: {stdout}");
        assert_eq!(f.get("labels"), labels, "the hold and both stage labels stay");
        let comment = f.get("comments");
        assert!(comment.contains("Re-check whether the block still applies"), "{comment}");
        assert!(!comment.contains("Unparked"), "{comment}");
        assert!(
            !attrs.contains_key("loom.output.labels"),
            "no label moved: {:?}",
            attrs.get("loom.output.labels")
        );
        vec![out]
    });
}

#[test]
fn scope_and_mode_gate_precede_mutations() {
    for args in [CURATE, NOTIFY] {
        for permission in ["denied", "unknown"] {
            let f = Forge::new();
            f.set("labels", r#"["loom:blocked"]"#);
            f.set("body", &format!("{PARK}\n<!-- loom:points=5 -->"));
            let out = f.call(TOOLS, args, &[("PERMISSION", permission)]);
            assert!(!out.stderr.is_empty(), "{out:?}");
            assert!(f.get("comments").is_empty());
            assert_eq!(f.get("labels"), r#"["loom:blocked"]"#);
            let calls = f.get("calls");
            for write in ["\"POST\"", "\"DELETE\"", "\"comment\"", "\"edit\""] {
                assert!(!calls.contains(write), "{calls}");
            }
        }
        let f = Forge::new();
        let gitea = f.call(TOOLS, args, &[("LOOM_FORGE_TYPE", "gitea")]);
        assert_eq!(gitea.status.code(), Some(3), "{gitea:?}");
        let fleet = f.call(
            TOOLS,
            args,
            &[
                ("LOOM_MODE", "fleet"),
                ("LOOM_GH_GATEWAY_DIR", f.root().to_str().unwrap()),
            ],
        );
        // #14465: fleet writes are no longer refused outright — they route to
        // the scoped curation broker. A gateway that cannot be adopted still
        // stops the run before any forge call: no usable fleet read route.
        assert!(String::from_utf8_lossy(&fleet.stderr).contains("no usable fleet read route"));
        assert!(!f.root().join("calls").exists());
        f.set("body", &format!("{PARK}\n<!-- loom:points=5 -->"));
        f.set("labels", r#"["loom:blocked"]"#);
        let local = f.call(
            TOOLS,
            args,
            &[
                ("LOOM_GH_GATEWAY_DIR", "/missing/fleet"),
                ("LOOM_GH_READER_ROOT", "/missing/reader"),
            ],
        );
        assert!(local.status.success(), "{local:?}");
        assert!(String::from_utf8_lossy(&local.stderr).contains("ignoring inherited"));
        assert!(f.get("labels").contains("loom:curated"), "{local:?}");
    }
}

#[test]
fn implicit_notification_cannot_follow_a_different_gh_repo() {
    let f = Forge::new();
    f.set("body", PARK);
    f.set("labels", r#"["loom:blocked"]"#);
    let out = f.call(TOOLS, NOTIFY, &[("GH_REPO", "other/project")]);
    assert!(out.status.success(), "{out:?}");
    let diagnostic = String::from_utf8_lossy(&out.stderr);
    assert!(
        diagnostic.contains("other/project") && diagnostic.contains("acme/role-probe"),
        "{out:?}"
    );
    assert!(f.get("comments").is_empty());
    assert_eq!(f.get("labels"), r#"["loom:blocked"]"#);
}

#[test]
fn local_override_conflicting_with_fleet_config_refuses_workflow_writes() {
    let f = Forge::new();
    fs::create_dir(f.root().join(".loom-local")).unwrap();
    f.set(".loom-local/fleet-repo.json", r#"{"mode":"fleet"}"#);
    f.set(".loom-local/local.json", r#"{"mode":"session"}"#);
    // #15254: the `loom-daemon` entry refuses the conflict exactly as the
    // tools entry does; only an unset mode differs between them.
    for bin in [TOOLS, DAEMON] {
        for argv in [CURATE, NOTIFY] {
            let out = f.call(bin, argv, &[]);
            assert!(!out.status.success(), "{bin}: {out:?}");
            assert!(String::from_utf8_lossy(&out.stderr).contains("conflicting"), "{out:?}");
            assert!(!f.root().join("calls").exists());
        }
    }
}

/// #15260: the workflow gate resolves the route once per invocation, so the
/// `LOOM_MODE`-vs-config disagreement note is printed once, not once per call
/// — from either binary (#15254).
#[test]
fn notify_cleared_blockers_reports_mode_disagreement_once() {
    for bin in [TOOLS, DAEMON] {
        for dry_run in [false, true] {
            let f = Forge::new();
            fs::create_dir(f.root().join(".loom-local")).unwrap();
            f.set(".loom-local/local.json", r#"{"mode":"local-daemon"}"#);
            let mut argv = NOTIFY.to_vec();
            if dry_run {
                argv.push("--dry-run");
            }
            let out = f.call(bin, &argv, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                stderr.matches("LOOM_MODE wins").count(),
                1,
                "{bin} dry_run={dry_run}: {out:?}"
            );
        }
    }
}
