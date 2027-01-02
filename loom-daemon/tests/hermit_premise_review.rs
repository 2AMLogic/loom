//! #18151. Replay the inputs and reviewer findings at promotion and before
//! curation. Only the forge is stubbed. Deliberateness, consumers and class
//! membership remain reviewer judgements, as in premise-gate.md rule 1.

#![cfg(unix)]

use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

const POLICY: &str = "hermit.reversalNeedsOperator";
const ROUTED: &str = "<!-- loom:premise-check exists=yes deliberate=yes reversal=yes verdict=operator-decision -->\n\
    premise-evidence: src/cache.rs:1 — kept for later\npremise-protected: none";
const REVIEW: &str = "HERMIT-REVIEW=required";

fn clear() -> String {
    ROUTED.replace("verdict=operator-decision", "verdict=clear")
}

fn author(association: &str, body: &str) -> Value {
    json!({"user":{"login":"reviewer","type":"User"}, "author_association":association, "body":body})
}

struct Fixture {
    dir: tempfile::TempDir,
    issue: Value,
    comments: Vec<Value>,
    history: Value,
    claim: &'static str,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join(".loom")).unwrap();
        fs::write(root.join(".loom/config.json"), "{}").unwrap();
        fs::write(
            root.join("defaults.json"),
            r#"{"hermit":{"reversalNeedsOperator":"protected-only"}}"#,
        )
        .unwrap();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src/cache.rs"), "// kept for later\nfn warm() {}\n").unwrap();
        let gh = root.join("gh");
        fs::write(
            &gh,
            r#"#!/bin/sh
case "$*" in
    "issue view 7 "*) cat issue.json ;;
    "api repos/acme/widgets/issues/7/comments"*) cat comments.json ;;
    "api repos/acme/widgets/issues/7") cat issue.json ;;
    "api graphql "*userContentEdits*) cat history.json ;;
    *) exit 1 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(gh, fs::Permissions::from_mode(0o755)).unwrap();
        let mut issue = author("MEMBER", ROUTED);
        issue["title"] = json!("Remove unused cache warmer");
        issue["state"] = json!("OPEN");
        issue["labels"] = json!([{"name":"loom:hermit"}]);
        Self {
            dir,
            issue,
            comments: vec![],
            history: json!({"data":{"repository":{"issue":{"userContentEdits":{"nodes":[]}}}}}),
            claim: "",
        }
    }

    fn run(&self, args: &[&str], code: i32) -> String {
        let root = self.dir.path();
        fs::write(root.join("issue.json"), self.issue.to_string()).unwrap();
        fs::write(root.join("comments.json"), json!(self.comments).to_string()).unwrap();
        fs::write(root.join("history.json"), self.history.to_string()).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_loom-daemon"))
            .current_dir(root)
            .env_clear()
            .env("HOME", root)
            .env("PATH", "/usr/bin:/bin")
            .env("LOOM_GH_BIN", root.join("gh"))
            .env("LOOM_SWEEP_CLAIM_OWNED", self.claim)
            .env("LOOM_CONFIG_DEFAULTS_FILE", root.join("defaults.json"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn gate(&self, code: i32, review: bool) -> String {
        let out = self.run(
            &[
                "premise-check",
                "--issue",
                "7",
                "--repo",
                "acme/widgets",
                "--repo-root",
                ".",
                "--no-cache",
                "--no-scan",
            ],
            code,
        );
        assert_eq!(out.lines().any(|line| line == REVIEW), review, "{out}");
        out
    }
}

#[test]
fn machine_defaults_cover_filing_promotion_and_pre_curation() {
    for labels in [
        json!([{"name":"loom:hermit"}]),
        json!([{"name":"loom:hermit"},{"name":"loom:triage"}]),
    ] {
        let mut f = Fixture::new();
        f.issue["labels"] = labels;
        let lookup: Value = serde_json::from_str(&f.run(&["config", "get", POLICY], 0)).unwrap();
        assert_eq!(lookup["tier"], "defaults");
        assert_eq!(lookup["value"], "protected-only");
        f.issue["body"] = json!(clear());
        f.gate(0, false);

        f.issue["body"] = json!(ROUTED);
        let before = f.gate(11, true);
        assert!(before
            .contains("SUMMARY=exists=yes deliberate=yes reversal=yes verdict=operator-decision"));
        // A review invitation cannot promote, even with a pasted correction.
        f.comments.push(author("NONE", &clear()));
        f.gate(11, true);
        let correction = format!(
            "Reviewed src/cache.rs on main under protected-only (defaults). The only source \
             file defines a private helper, with no callers, configuration, test discovery, \
             exports, protected records or product choices.\n{}",
            clear()
        );
        f.comments.push(author("MEMBER", &correction));
        let after = f.gate(0, false);
        assert!(after.contains("SUMMARY=exists=yes deliberate=yes reversal=yes verdict=clear"));
        assert_eq!(f.gate(0, false), after); // another pass requests no correction
        assert_eq!(f.issue["body"], ROUTED);
    }
}

#[test]
fn pre_curation_accepts_only_the_sweeps_own_claim() {
    let mut f = Fixture::new();
    f.issue["labels"] =
        json!([{"name":"loom:hermit"},{"name":"loom:triage"},{"name":"loom:building"}]);
    f.gate(11, false);
    f.claim = "8";
    f.gate(11, false);
    f.claim = "7";
    f.gate(11, true);
    f.issue["labels"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name":"loom:operator"}));
    f.gate(11, false);
}

#[test]
fn a_false_none_requires_independent_review_and_stays_routed() {
    // The same trusted filing, but main exports the symbol in a published
    // package. The review invitation alone must leave the gate closed.
    let mut f = Fixture::new();
    let root = f.dir.path();
    fs::write(root.join("src/cache.rs"), "// kept for later\npub fn warm() {}\n").unwrap();
    fs::write(root.join("src/lib.rs"), "mod cache;\npub use cache::warm;\n").unwrap();
    f.gate(11, true);
    let finding = format!(
        "src/lib.rs:2 exports warm in the published widgets crate.\n{}",
        ROUTED.replace("none", "public API of a published package")
    );
    f.comments.push(author("MEMBER", &finding));
    f.gate(11, false);
    f.comments.push(author("NONE", &clear()));
    f.gate(11, false);
}

#[test]
fn adverse_or_incomplete_findings_are_never_clearance() {
    for (path, contents, finding) in [
        ("src/main.rs", "include!(\"cache.rs\"); fn main() { warm() }", "Direct call"),
        ("runner.toml", "callback = \"warm\"", "Configured callback"),
        ("runner.md", "Discover src/cache.rs by convention.", "Discovered module"),
        ("registry.md", "Registry unavailable.", "Could not verify the registry"),
        ("ROADMAP.md", "Choose whether to keep the cache.", "Independent product choice"),
    ] {
        let mut f = Fixture::new();
        fs::write(f.dir.path().join(path), contents).unwrap();
        f.gate(11, true);
        // The reviewer cannot confirm the prior attestation. Retain the
        // operator verdict, documenting the reason instead of repeating none.
        let routed = ROUTED.replace("premise-protected: none", "");
        f.comments
            .push(author("MEMBER", &format!("{path}: {finding}\n{routed}")));
        assert!(f.gate(11, false).contains("VERDICT=operator-decision"));
    }
    let mut f = Fixture::new();
    for class in [
        "attested tier evidence",
        "append-only simulation measurements",
        "vendoring provenance",
        "published public API",
        "IaC moved block",
        "product direction",
    ] {
        f.comments
            .push(author("MEMBER", &ROUTED.replace("none", class)));
        f.gate(11, false);
    }
}

#[test]
fn no_review_on_policy_failure_or_non_hermit() {
    let mut f = Fixture::new();
    f.issue["labels"] = json!([{"name":"loom:architect"}]);
    f.gate(11, false);
    f.issue["labels"] = json!([{"name":"loom:hermit"}]);
    let repo = f.dir.path().join(".loom/config.json");
    for value in ["always", "sometimes"] {
        fs::write(&repo, json!({"hermit":{"reversalNeedsOperator":value}}).to_string()).unwrap();
        let lookup: Value = serde_json::from_str(&f.run(&["config", "get", POLICY], 0)).unwrap();
        assert_eq!(lookup["value"], value);
        f.gate(11, false);
    }
    fs::write(&repo, "malformed").unwrap();
    f.run(&["config", "get", POLICY], 1);
    f.gate(11, false);
    fs::write(&repo, "{}").unwrap();
    fs::write(f.dir.path().join("defaults.json"), "{}").unwrap();
    f.run(&["config", "get", POLICY], 1);
    f.gate(11, false);
}

#[test]
fn shipped_roles_use_the_live_commands() {
    let defaults = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../defaults");
    for path in [
        "roles/hermit.md",
        "roles/minimal/hermit.md",
        ".agents/skills/loom-hermit/SKILL.md",
    ] {
        let text = fs::read_to_string(defaults.join(path)).unwrap();
        assert!(text.contains(&format!("loom-daemon config get {POLICY}")), "{path}");
        assert!(!text.contains("only when the repo sets"), "{path}");
    }
    for path in [
        "roles/minimal/champion.md",
        "roles/minimal/curator.md",
        ".claude/commands/loom/champion-issue-promo.md",
        ".claude/commands/loom/curator-activities.md",
        ".claude/commands/loom/sweep-wave-lifecycle.md",
    ] {
        let text = fs::read_to_string(defaults.join(path)).unwrap();
        assert!(text.contains(REVIEW) && text.contains("premise-gate.md"), "{path}");
        assert!(
            text.lines()
                .any(|l| l.contains("premise-check.sh --issue") && l.contains("--no-cache")),
            "{path}"
        );
    }
}

#[test]
fn only_a_consistent_current_trusted_record_invites_review() {
    let mut f = Fixture::new();
    f.issue["author_association"] = json!("NONE");
    f.gate(10, false);
    f.comments.push(author("MEMBER", ROUTED));
    f.gate(11, true);
    for (record, code) in [
        (ROUTED.replace("src/cache.rs", "missing.rs"), 12),
        (ROUTED.replace("exists=yes", "exists=unclear"), 11),
        (ROUTED.replace("premise-protected: none", ""), 11),
        (format!("{ROUTED}\npremise-protected: public API"), 11),
        (format!("{}\npremise-protected: public API", clear()), 12),
    ] {
        f.comments.push(author("MEMBER", &record));
        f.gate(code, false);
    }
}

#[test]
fn holds_decisions_and_unreadable_history_never_invite_a_correction() {
    let mut f = Fixture::new();
    f.issue["state"] = json!("CLOSED");
    f.gate(11, false);
    f.issue["state"] = json!("OPEN");
    for hold in [
        "loom:operator",
        "loom:frozen",
        "loom:blocked",
        "loom:decision-malformed",
    ] {
        f.issue["labels"] = json!([{"name":"loom:hermit"}, {"name":hold}]);
        f.gate(11, false);
    }
    f.issue["labels"] = json!([{"name":"loom:hermit"}]);
    f.comments
        .push(author("OWNER", "<!-- loom:operator-resolution malformed -->"));
    f.gate(11, false);
    f.comments.clear();
    let decision = json!({
        "question": "Reverse it?", "context": "The warmer was kept for later.",
        "options": [
            {"id": "keep", "label": "Keep", "why": "Preserves the interface"},
            {"id": "drop", "label": "Remove", "why": "Reduces maintenance"}
        ],
        "recommended":"keep"
    });
    f.issue["body"] = json!(format!("{ROUTED}\n```decision\n{decision}\n```"));
    assert!(f.gate(11, false).contains("RESOLUTION=pending"));
    let block = "```decision\ninvalid\n```";
    f.issue["body"] = json!(format!("{ROUTED}\n{block}"));
    f.gate(11, false);
    f.issue["body"] = json!(ROUTED);
    for edits in [
        json!([{"diff":block,"editedAt":"2026-12-01"}]),
        json!([null]),
        Value::Null,
    ] {
        f.history["data"]["repository"]["issue"]["userContentEdits"]["nodes"] = edits;
        f.gate(11, false);
    }
}
