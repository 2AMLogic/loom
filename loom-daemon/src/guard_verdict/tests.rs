#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;

fn ident() -> Identity {
    Identity {
        role: Some("builder".into()),
        runtime: Some("claude".into()),
        repo: Some("2AMLogic/loom".into()),
        sweep_id: Some("step-builder-17177-1".into()),
    }
}

#[test]
fn plain_tags_are_kept_verbatim() {
    for tag in [
        "rm-protected-path",
        "stash-scope:main-checkout",
        "force-op:all",
        "primary-checkout-mutation:checkout",
        "worktree-write-confinement-unresolved-var",
    ] {
        assert_eq!(rule_id(tag), tag);
    }
}

#[test]
fn pattern_and_command_derived_suffixes_are_hashed() {
    // A regex pattern from ALWAYS_BLOCK_PATTERNS: no leading word survives.
    let r = rule_id(r"catastrophic:\brm\s+-rf\s+/");
    assert!(r.starts_with("catastrophic:h"), "{r}");
    assert_eq!(r.len(), "catastrophic:h".len() + 12);
    // Stable across calls (the whole point of a rule id).
    assert_eq!(r, rule_id(r"catastrophic:\brm\s+-rf\s+/"));
    // Command-derived text keeps its leading word, never the rest.
    let p = rule_id("ask:printenv GITHUB_TOKEN");
    assert!(p.starts_with("ask:printenv:h"), "{p}");
    assert!(!p.contains("GITHUB_TOKEN"));
    let c = rule_id("ask:cat .ssh/id_ed25519");
    assert!(c.starts_with("ask:cat:h"), "{c}");
    assert!(!c.contains("id_ed25519") && !c.contains(".ssh"));
    // Different suffixes, different ids.
    assert_ne!(rule_id("ask:printenv A"), rule_id("ask:printenv B"));
}

#[test]
fn odd_tags_fold_to_closed_values() {
    assert_eq!(rule_id(""), "untagged");
    assert_eq!(rule_id("  "), "untagged");
    assert_eq!(rule_id("rm -rf /"), "invalid");
    assert_eq!(rule_id(&"x".repeat(200)), "invalid");
}

#[test]
fn categories_cover_every_tag_family_in_the_guard() {
    let cases = [
        ("deny", "untagged"),
        ("ask", "untagged"),
        ("", "untagged"),
        (r"catastrophic:\bdd\b", "catastrophic"),
        ("ask:systemctl stop", "ask"),
        ("force-op:protected", "force-op"),
        ("stash-scope:unknown-cwd", "stash-scope"),
        ("primary-checkout-mutation:switch", "primary-checkout-mutation"),
        ("cloud-cli:aws s3 rm", "cloud"),
        ("cloud-delete-ask", "cloud"),
        ("reversible-gh:gh issue close", "reversible-gh"),
        ("sql-ddl", "sql"),
        ("sql-delete-no-where", "sql"),
        ("lifecycle", "lifecycle"),
        ("git-read-tree", "git-read-tree"),
        ("masker-failed", "masker-failed"),
        ("worktree-write-confinement", "write-confinement"),
        ("worktree-write-confinement-peer", "write-confinement"),
        ("rm-scope-outside-repo", "rm-scope"),
        ("rm-scope-unresolved-var", "rm-scope"),
        ("rm-protected-path", "rm-scope"),
        ("cargo-clean-scope-outside-repo", "cargo-clean"),
        ("gh-edit-body-literal-at-var", "gh-body-literal"),
        ("gh-api-rawfield-body-literal-at", "gh-body-literal"),
        ("something-new", "other"),
    ];
    for (tag, want) in cases {
        assert_eq!(category(tag), want, "{tag}");
    }
}

#[test]
fn span_carries_ids_and_a_hash_never_the_command() {
    let parent = TraceContext::derived("test", &["parent"]);
    let command = b"rm -rf /home/someone/secret-dir && echo s3cr3t-token";
    let span = verdict_span(
        Verdict::Deny,
        "rm-scope-outside-repo",
        command,
        &ident(),
        Utc::now(),
        Some(&parent),
    );
    assert_eq!(span.name.as_str(), "guard.verdict");
    assert_eq!(span.parent_span_id.as_ref(), Some(&parent.span_id));
    assert_eq!(span.context.trace_id, parent.trace_id);
    assert!(span.validate().is_ok());
    let bounded = span.clone().bounded();
    let get = |k: &str| bounded.attributes.get(k).map(String::as_str);
    assert_eq!(get(ATTR_VERDICT), Some("deny"));
    assert_eq!(get(ATTR_CATEGORY), Some("rm-scope"));
    assert_eq!(get(ATTR_RULE), Some("rm-scope-outside-repo"));
    assert_eq!(get(ATTR_COMMAND_SHA), Some(command_sha(command).as_str()));
    assert_eq!(get("loom.role"), Some("builder"));
    assert_eq!(get("loom.runtime"), Some("claude"));
    assert_eq!(get("loom.repo"), Some("2AMLogic/loom"));
    assert_eq!(get("loom.sweep_id"), Some("step-builder-17177-1"));
    for value in span.attributes.values() {
        assert!(!value.contains("secret-dir"), "a path leaked: {value}");
        assert!(!value.contains("s3cr3t"), "the command leaked: {value}");
    }
}

#[test]
fn every_guard_attribute_survives_export_bounding() {
    // `bounded_attributes` drops any key not in its allowlist or the ops list.
    for key in [ATTR_VERDICT, ATTR_CATEGORY, ATTR_RULE, ATTR_COMMAND_SHA] {
        assert!(crate::telemetry::ops::OPS_SPAN_ATTRIBUTE_KEYS.contains(&key), "{key}");
    }
}

#[test]
fn malformed_identity_values_are_dropped() {
    let bad = Identity {
        role: Some("builder; rm -rf /".into()),
        runtime: Some(String::new()),
        repo: Some("owner/repo with space".into()),
        sweep_id: Some("x".repeat(300)),
    };
    let span = verdict_span(Verdict::Ask, "ask", b"x", &bad, Utc::now(), None);
    assert!(span.parent_span_id.is_none());
    for k in ["loom.role", "loom.runtime", "loom.repo", "loom.sweep_id"] {
        assert!(!span.attributes.contains_key(k), "{k}");
    }
    assert_eq!(span.attributes.get(ATTR_VERDICT).map(String::as_str), Some("ask"));
    assert_eq!(span.attributes.get(ATTR_CATEGORY).map(String::as_str), Some("untagged"));
}

#[test]
fn command_sha_is_a_stable_twelve_hex_prefix() {
    let a = command_sha(b"git push --force origin main");
    assert_eq!(a.len(), 12);
    assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(a, command_sha(b"git push --force origin main"));
    assert_ne!(a, command_sha(b"git push --force origin feature"));
}

#[test]
fn journal_appends_one_completed_span() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("trace/context.jsonl");
    let parent = TraceContext::derived("test", &["journal"]);
    assert!(journal(
        Verdict::Deny,
        "force-op:all",
        b"git reset --hard",
        &ident(),
        &parent,
        &file
    ));
    let spans = crate::telemetry::trace::journal::Journal::for_context(&file)
        .completed()
        .unwrap();
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].name.as_str(), "guard.verdict");
    assert_eq!(spans[0].parent_span_id.as_ref(), Some(&parent.span_id));
}

#[test]
fn journal_failure_is_silent() {
    let tmp = tempfile::tempdir().unwrap();
    // A regular file where the journal's directory would be.
    let blocker = tmp.path().join("blocker");
    std::fs::write(&blocker, b"").unwrap();
    let parent = TraceContext::derived("test", &["fail"]);
    let file = blocker.join("trace/context.jsonl");
    assert!(!journal(Verdict::Ask, "ask", b"x", &ident(), &parent, &file));
}
