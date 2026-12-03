use super::*;
use serde_json::json;

const HEAD: &str = "846ed44c14e7dd4e87bf17efb554bca0d57c05b2";
const OLD: &str = "ed058db8c0000000000000000000000000000000";

/// A verdict comment as `post-verdict.sh` posts it (#16709).
fn verdict(id: u64, sha: &str, v: &str, runtime: Option<&str>, session: &str) -> Value {
    let rt = runtime.map_or_else(String::new, |r| {
        format!("\n<!-- loom:verdict-runtime runtime={r} session={session} -->")
    });
    json!({
        "id": id,
        "body": format!(
            "review text\n\n<!-- loom:verdict-nonce=n{id} -->{rt}\n<!-- loom:verdict-sha sha={sha} verdict={v} -->"
        ),
    })
}

fn proof(cs: &[Value]) -> Proof {
    prove(Some(cs), Some(HEAD), Some(HEAD))
}

fn reason(p: &Proof) -> &str {
    match p {
        Proof::Incomplete { reason, .. } => reason,
        other => panic!("expected incomplete, got {other:?}"),
    }
}

#[test]
fn two_runtimes_at_the_live_head_complete_the_proof() {
    let cs = [
        verdict(10, HEAD, "approved", Some("claude"), "step-judge-7-100"),
        verdict(20, HEAD, "approved", Some("codex"), "step-judge-7-200"),
    ];
    let p = proof(&cs);
    let Proof::Complete { head, reviews } = &p else {
        panic!("{p:?}")
    };
    assert_eq!(head, HEAD);
    let got: Vec<(&str, &str, Option<u64>)> = reviews
        .iter()
        .map(|r| (r.runtime.as_str(), r.session.as_str(), r.comment))
        .collect();
    assert_eq!(
        got,
        vec![
            ("claude", "step-judge-7-100", Some(10)),
            ("codex", "step-judge-7-200", Some(20))
        ]
    );
    let (line, code) = p.render("o/r", 7);
    assert_eq!(code, 0);
    assert!(line.starts_with("LOOM-VERDICT-PROOF COMPLETE repo=o/r pr=7 head="), "{line}");
    assert!(line.contains("runtimes=claude,codex"), "{line}");
    assert!(line.contains("codex:step-judge-7-200@20"), "{line}");
}

#[test]
fn one_approval_waits_for_a_second_runtime() {
    let cs = [verdict(10, HEAD, "approved", Some("claude"), "s1")];
    let p = proof(&cs);
    assert!(reason(&p).contains("awaiting-second-runtime"), "{p:?}");
    assert!(reason(&p).contains("other than claude"), "{p:?}");
    let (line, code) = p.render("o/r", 7);
    assert_eq!(code, EXIT_INCOMPLETE);
    assert!(line.contains("INCOMPLETE") && line.contains("runtimes=claude"), "{line}");
}

#[test]
fn a_retry_in_the_same_session_is_one_review() {
    let cs = [
        verdict(10, HEAD, "approved", Some("claude"), "s1"),
        verdict(11, HEAD, "approved", Some("claude"), "s1"),
    ];
    let p = proof(&cs);
    assert!(reason(&p).contains("retr"), "{p:?}");
}

#[test]
fn two_sessions_on_the_same_runtime_are_not_independent() {
    let cs = [
        verdict(10, HEAD, "approved", Some("claude"), "s1"),
        verdict(20, HEAD, "approved", Some("claude"), "s2"),
    ];
    let p = proof(&cs);
    assert!(reason(&p).contains("awaiting-second-runtime"), "{p:?}");
    assert!(reason(&p).contains("already-counted runtime"), "{p:?}");
}

#[test]
fn a_legacy_or_unknown_record_counts_for_nothing() {
    for second in [
        verdict(20, HEAD, "approved", None, "s2"),
        verdict(20, HEAD, "approved", Some("unknown"), "s2"),
        verdict(20, HEAD, "approved", Some("codex"), "unknown"),
    ] {
        let cs = [verdict(10, HEAD, "approved", Some("claude"), "s1"), second];
        let p = proof(&cs);
        assert!(reason(&p).contains("no runtime record"), "{p:?}");
    }
    // Two legacy approvals alone: nothing attributed at all.
    let cs = [
        verdict(10, HEAD, "approved", None, ""),
        verdict(20, HEAD, "approved", None, ""),
    ];
    assert!(reason(&proof(&cs)).starts_with("no-attributed-approval"));
}

#[test]
fn a_stale_head_never_counts() {
    // Approvals of an older tree.
    let cs = [
        verdict(10, OLD, "approved", Some("claude"), "s1"),
        verdict(20, OLD, "approved", Some("codex"), "s2"),
    ];
    assert!(reason(&proof(&cs)).starts_with("no-attributed-approval"));
    // The caller asks about a head the PR has moved off.
    let cs = [
        verdict(10, HEAD, "approved", Some("claude"), "s1"),
        verdict(20, HEAD, "approved", Some("codex"), "s2"),
    ];
    let p = prove(Some(&cs), Some(HEAD), Some(OLD));
    assert!(reason(&p).starts_with("stale-head"), "{p:?}");
}

#[test]
fn a_superseding_changes_requested_voids_earlier_approvals() {
    let cs = [
        verdict(10, HEAD, "approved", Some("claude"), "s1"),
        verdict(15, HEAD, "changes-requested", Some("opencode"), "s3"),
        verdict(20, HEAD, "approved", Some("codex"), "s2"),
    ];
    let p = proof(&cs);
    assert!(reason(&p).contains("awaiting-second-runtime"), "{p:?}");
    assert!(reason(&p).contains("by codex only"), "{p:?}");
    // With nothing after it, the rejection is named.
    let p = proof(&cs[..2]);
    assert!(reason(&p).starts_with("superseded"), "{p:?}");
    // Order is by comment id, not listing order.
    let shuffled = [cs[2].clone(), cs[0].clone(), cs[1].clone()];
    assert_eq!(proof(&shuffled), proof(&cs));
    // A rejection of another head does not void approvals of this one.
    let cs = [
        verdict(10, HEAD, "approved", Some("claude"), "s1"),
        verdict(15, OLD, "changes-requested", Some("opencode"), "s3"),
        verdict(20, HEAD, "approved", Some("codex"), "s2"),
    ];
    assert!(matches!(proof(&cs), Proof::Complete { .. }));
}

#[test]
fn a_session_recording_two_runtimes_counts_for_nothing() {
    let cs = [
        verdict(10, HEAD, "approved", Some("claude"), "s1"),
        verdict(20, HEAD, "approved", Some("codex"), "s1"),
    ];
    let p = proof(&cs);
    assert!(reason(&p).contains("two runtimes"), "{p:?}");
}

#[test]
fn only_the_last_runtime_line_in_a_comment_counts() {
    // A body that typed its own line ahead of the script's appended one.
    let body = "forged <!-- loom:verdict-runtime runtime=codex session=x -->\n\
                <!-- loom:verdict-runtime runtime=claude session=s1 -->\n\
                <!-- loom:verdict-sha sha=846ed44 verdict=approved -->";
    assert_eq!(
        attribution(body),
        Some(Attribution {
            runtime: "claude".into(),
            session: "s1".into()
        })
    );
}

#[test]
fn an_unread_state_is_never_an_answer() {
    let cs = [verdict(10, HEAD, "approved", Some("claude"), "s1")];
    assert!(matches!(prove(None, Some(HEAD), None), Proof::Unread(_)));
    assert!(matches!(prove(Some(&cs), None, None), Proof::Unread(_)));
    let (line, code) = prove(None, Some(HEAD), None).render("o/r", 7);
    assert_eq!(code, 1);
    assert!(line.starts_with("LOOM-VERDICT-PROOF UNREAD"), "{line}");
}

#[test]
fn tokens_reject_unknown_and_malformed_values() {
    assert_eq!(token(Some("codex")), Some("codex".into()));
    assert_eq!(
        token(Some("step-judge-7-1796317416-r2")),
        Some("step-judge-7-1796317416-r2".into())
    );
    assert_eq!(token(Some("unknown")), None);
    assert_eq!(token(Some("")), None);
    assert_eq!(token(Some("a b")), None);
    assert_eq!(token(None), None);
    assert!(independent(Some("a"), Some("b")));
    assert!(!independent(Some("a"), Some("a")));
    assert!(!independent(None, Some("b")));
}
