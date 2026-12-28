use super::*;

const HEAD: &str = "abc1234";

fn file(name: &str, status: &str, content: Option<&str>) -> ChangedFile {
    ChangedFile {
        filename: name.into(),
        previous_filename: None,
        status: status.into(),
        head_content: content.map(str::to_string),
    }
}

fn held(files: &[ChangedFile]) -> bool {
    matches!(scan(files, &Config::default()), Verdict::Hold(_))
}

/// Minimal reconstructions of the 2026-10-20 shadow-run fixtures. The PRs'
/// contents live in private chip repos and are not copied here; each fixture
/// carries the ratification-by-merge wording its spec used, in the path layout
/// the repo used.
const FIXTURES: [(&str, &str, &str); 8] = [
    (
        "sky130-dsp-fft#6",
        "spec/decisions/0001-generator.md",
        "Status: Proposed\n\nThis record is **ratified on merge**.",
    ),
    (
        "sg13g2-noc#6",
        "spec/spec.md",
        "Ratified by the operator's approval of the PR that lands it.",
    ),
    (
        "sky130-droop-detector#8",
        "decisions/0003-threshold.md",
        "Merging this PR ratifies the threshold.",
    ),
    (
        "sky130-lvds-tx#9",
        "docs/decisions/0002-swing.md",
        "Ratified only on human merge approval.",
    ),
    (
        "sg13g2-dll#8",
        "spec/README.md",
        "Status: Ratified. Ratification happens on the operator's merge.",
    ),
    ("gf180-antifuse#61", "spec/antifuse.md", "ratified on\nmerge"),
    (
        "gf180-antifuse#92",
        "notes/adc-decision-record.md",
        "Merging this PR is the ratification.",
    ),
    ("gf180-sram#228", "spec/sram.md", "Ratified by the Operator."),
];

#[test]
fn every_2026_10_20_fixture_is_held() {
    for (pr, path, body) in FIXTURES {
        let v = scan(&[file(path, "added", Some(body))], &Config::default());
        assert_eq!(v, Verdict::Hold(vec![path.to_string()]), "{pr}");
    }
}

#[test]
fn a_pr_that_only_cites_a_spec_is_not_held() {
    // Touches no spec/decision file at all.
    let rtl = file("rtl/fft.v", "modified", Some("// see spec/spec.md: ratified on merge"));
    assert!(!held(&[rtl]));
    // Touches a spec file that carries no ratification clause.
    let plain = file("spec/spec.md", "modified", Some("The FFT is 256 points. Status: Proposed"));
    assert_eq!(scan(&[plain], &Config::default()), Verdict::Clear);
}

#[test]
fn a_ratification_request_file_is_held_like_a_spec_file() {
    let req = "ratification/requests/x.md";
    assert!(held(&[file(req, "added", Some("Ratified on merge."))]));
    // Path alone does not hold: the phrase test still applies.
    assert!(!held(&[file(req, "added", Some("Please review this request."))]));
    // Renamed out of ratification/**: still matched by its previous name.
    let mut moved = file("docs/overview.md", "renamed", Some("Ratified on merge."));
    moved.previous_filename = Some(req.into());
    assert!(held(&[moved]));
}

#[test]
fn edge_cases_follow_the_head_not_the_diff() {
    let declares = "Ratified on merge.";
    // Deleted: nothing at the head to ratify.
    assert!(!held(&[file("spec/spec.md", "removed", None)]));
    // A PR that removes the clause: head lacks the phrase.
    assert!(!held(&[file(
        "spec/spec.md",
        "modified",
        Some("Ratification is pending.")
    )]));
    // Renamed out of spec/**: still matched by its previous name, read at the new path.
    let mut moved = file("docs/overview.md", "renamed", Some(declares));
    moved.previous_filename = Some("spec/spec.md".into());
    assert!(held(&[moved]));
    // Renamed in from elsewhere: matched by the new name.
    assert!(held(&[file("spec/spec.md", "renamed", Some(declares))]));
    // Fail closed: a candidate that cannot be read is never Clear.
    assert_eq!(
        scan(&[file("spec/spec.md", "modified", None)], &Config::default()),
        Verdict::Unreadable(vec!["spec/spec.md".into()])
    );
    // A fenced example still holds: a false hold costs one comment.
    assert!(held(&[file(
        "spec/spec.md",
        "modified",
        Some("```\nratified on merge\n```")
    )]));
}

#[test]
fn a_bare_status_line_needs_a_ratification_clause() {
    let cfg = Config::default();
    assert!(!declares_ratification("Status: Proposed\n\nBody.", &cfg));
    assert!(!declares_ratification("Status: Ratified", &cfg));
    assert!(declares_ratification(
        "Status: Proposed\nThe operator ratifies this by approving the PR.",
        &cfg
    ));
}

#[test]
fn the_merge_of_this_pr_can_be_the_subject_of_the_declaration() {
    for clause in [
        "The merge of this PR ratifies the record with the operator's consent.",
        "Merging the PR that carries this record ratifies it with the operator's consent.",
        "The merge of the pull request that carries it will ratify the decision.",
        "After both checks, merging the change ratifies this record with the operator’s consent.",
        "This PR ratifies the decision with the consent of the operator.",
        "On merge, this PR ratifies the record with the operator's sign-off.",
        "On merge, this PR ratifies the record with the operator's consent.",
        "On merge, this PR ratifies the record.",
        "This PR ratifies the decision with the operator’s sign-off.",
        "The merge of this pull request\nratifies the record.",
        "This PR’s merge will ratify the record.",
    ] {
        let body = format!("Status: Proposed\n\n{clause}");
        let verdict = scan(&[file(DR_PATH, "modified", Some(&body))], &Config::default());
        assert_eq!(verdict, Verdict::Hold(vec![DR_PATH.into()]), "{body}");
        assert_eq!(decide(&verdict, &[], HEAD, Keys::NONE), Action::Hold);
    }
    for clause in [
        "The merge of a later PR ratifies the record.",
        "The merge of this PR documents who ratified the record last year.",
        "On merge, this PR records the operator's sign-off from last year.",
        "The merge of a later PR ratifies the record with the operator's sign-off.",
        "Merging the PR that carries this record documents who ratified it last year.",
        "The merge of a later PR ratifies the record with the operator's consent.",
        "The board ratifies the annual plan with the operator's consent.",
    ] {
        assert!(!declares_ratification(
            &format!("Status: Proposed\n\n{clause}"),
            &Config::default()
        ));
    }
}

#[test]
fn ratifying_acts_belong_to_the_pr_they_name() {
    let later = "The remaining rows are ratified when that later PR is merged";
    let current = "on merge, this PR ratifies the record with the operator's sign-off";
    for (wording, act) in [
        (later.to_string(), Action::None),
        ("The remaining rows are ratified when it is merged".to_string(), Action::None),
        (format!("{later}, but {current}"), Action::Hold),
        (format!("{current}, while {later}"), Action::Hold),
        (format!("{later}. {current}"), Action::Hold),
        (format!("{later} unless the operator approves the record earlier"), Action::Hold),
        (format!("{later}, while this PR updates the appendix"), Action::None),
    ] {
        let body = format!("Status: Partially Ratified.\n\n{DR_DEFERRAL}. {wording}.");
        for width in [40, 72, 120] {
            let body = soft_wrapped(&body, width);
            let verdict = scan(&[file(PARTIAL_DR, "modified", Some(&body))], &Config::default());
            assert_eq!(decide(&verdict, &[], HEAD, Keys::NONE), act, "{body}");
        }
    }
}

#[test]
fn a_later_pr_preserves_an_independent_current_requirement() {
    for wording in [
        "Ratification happens on the operator's merge of this change",
        "Ratification happens on the operator's merge of this change and a later PR updates the index",
        "Ratification happens on the operator's merge of this change and a later PR merges the index",
        "The remaining rows are ratified when a later PR is merged and this PR ratifies the introduction with the operator's consent",
        "Ratification requires both keys on this PR and a later PR merges the index",
        "A later PR merges the index and this PR needs both keys for ratification",
    ] {
        let body = format!("Status: Proposed. {wording}.");
        for width in [40, 120] {
            let body = soft_wrapped(&body, width);
            let verdict = scan_complete(
                &[file(DR_PATH, "modified", Some(&body))],
                &Config::default(),
            );
            assert_eq!(verdict, Verdict::Hold(vec![DR_PATH.into()]), "{body}");
            assert_eq!(decide(&verdict, &[], HEAD, Keys::NONE), Action::Hold);
        }
    }
}

#[test]
fn recording_a_later_merge_preserves_the_ratification_deferral() {
    for wording in [
        "The remaining rows are ratified when the later PR is merged.",
        "This PR records that the remaining rows are ratified when the later PR is merged.",
        "This PR records that the remaining rows are ratified once the later PR has been merged.",
        "This PR records that the merge of the later PR ratifies the remaining rows with the operator's consent.",
        "This PR records that ratification of the remaining rows depends on approval of the later PR.",
        "This PR records that ratification is deferred to a later PR for operator approval.",
        "This PR records that both keys must ratify the remaining rows before the later PR is merged.",
    ] {
        for deferral in [String::new(), format!("{DR_DEFERRAL}. ")] {
            let body = format!("Status: Partially Ratified. {deferral}{wording}");
            for width in [40, 120] {
                let body = soft_wrapped(&body, width);
                let verdict = scan_complete(
                    &[file(DR_PATH, "modified", Some(&body))],
                    &Config::default(),
                );
                assert_eq!(verdict, Verdict::Clear, "{body}");
                assert_eq!(decide(&verdict, &[], HEAD, Keys::NONE), Action::None);
            }
        }
    }
}

#[test]
fn reviewer_requirements_belong_to_the_pr_they_name() {
    // An ATX heading can supply the paragraph's ratification context.
    assert!(declares_ratification(
        "Status: Proposed\n\n## Ratification\nThis PR requires both keys.",
        &Config::default()
    ));
    for (policy, holds) in [
        ("Both independent reviews are required before that later PR merges.", false),
        ("Both keys must ratify the decision before the separate PR is merged.", false),
        ("Both independent reviews are required before it merges.", false),
        ("Both independent reviews are required before this PR merges.", true),
        ("Before that later PR merges it needs both keys, but ratification happens on the operator's merge.", true),
    ] {
        let body = format!("Status: PARTIALLY RATIFIED.\n\n{DR_DEFERRAL}. {policy}");
        let expected = if holds {
            Verdict::Hold(vec![DR_PATH.into()])
        } else {
            Verdict::Clear
        };
        for width in [40, 72, 120] {
            let body = soft_wrapped(&body, width);
            assert_eq!(
                scan(&[file(DR_PATH, "added", Some(&body))], &Config::default()),
                expected,
                "{body}"
            );
        }
    }
}

const DR_PATH: &str = "spec/decision-records/DR-015-input-stage-screen.md";
const DR_DENIAL: &str = "It is not ratified, and merging the PR that carries it does NOT ratify it or complete T1 item 5";
const DR_DEFERRAL: &str =
    "Ratification is a separate, operator-approved PR that flips this Status line";
const MERGE_DECLARATION: &str = "Ratification happens on the operator's merge";

fn dr_paragraph() -> String {
    format!("**Status**: **proposed**. {DR_DENIAL}. {DR_DEFERRAL}.")
}

#[test]
fn a_record_explicitly_deferring_ratification_clears() {
    let paragraph = dr_paragraph();
    for body in [
        paragraph.clone(),
        // The original status paragraph has an issue citation before the denial.
        paragraph.replace(". It is", ". Drafted for issue #359. It is"),
        // Markdown soft wraps in the source paragraph.
        paragraph
            .replace("is not", "is\n  not")
            .replace("or complete", "or\n  complete")
            .replace("that flips", "that\n  flips"),
        "Status: Proposed. not ratified by merging this PR.".into(),
        "Status: Proposed. does not ratify on merge.".into(),
        format!("Status: Proposed. Does not ratify on merge. {DR_DEFERRAL}."),
    ] {
        assert_eq!(
            scan(&[file(DR_PATH, "modified", Some(&body))], &Config::default()),
            Verdict::Clear,
            "{body}"
        );
    }
}

#[test]
fn a_denial_cannot_clear_an_independent_or_ambiguous_declaration() {
    for separator in ["; ", ", but ", ". "] {
        for (first, second) in [
            (DR_DENIAL, MERGE_DECLARATION),
            (MERGE_DECLARATION, DR_DENIAL),
        ] {
            let body = format!("Status: Proposed. {first}{separator}{second}.");
            assert_eq!(
                scan(&[file(DR_PATH, "modified", Some(&body))], &Config::default()),
                Verdict::Hold(vec![DR_PATH.into()]),
                "{body}"
            );
        }
    }
    for body in [
        "The operator ratifies this by approving the PR, not by commenting.",
        "Not ratified by merging this PR unless the operator agrees.",
        "Ratification is pending; the operator will merge.",
    ] {
        assert!(
            declares_ratification(&format!("Status: Proposed. {body}"), &Config::default()),
            "{body}"
        );
    }
}

#[test]
fn ambiguous_periods_keep_conditions_attached_to_the_denial() {
    for wording in [
        "This PR does not ratify on merge... unless the operator approves it.".to_owned(),
        format!("{DR_DENIAL}.1 without operator approval."),
        "Only if the operator rejects it... this PR does not ratify on merge.".to_owned(),
        "This PR does not ratify on merge . . . unless the operator approves it.".to_owned(),
        "Without sign-off from Acme Inc. this PR does not ratify on merge.".to_owned(),
        "Without sign-off from Acme Inc this PR does not ratify on merge.".to_owned(),
        "Without sign-off from Acme p.l.c.\n  This PR does not ratify on merge.".to_owned(),
        "Pending approval from the legal dept. This PR does not ratify on merge".to_owned(),
    ] {
        let body = format!("Status: Proposed. {wording}");
        assert_eq!(
            scan(&[file(DR_PATH, "modified", Some(&body))], &Config::default()),
            Verdict::Hold(vec![DR_PATH.into()]),
            "{body}"
        );
    }
}

#[test]
fn a_list_item_keeps_the_condition_introducing_the_list() {
    for marker in ["1.", "-", "  12.", ">1.", "- 1.", "1. 2.", "1) 2."] {
        for declaration in ["This PR does not ratify on merge", DR_DEFERRAL] {
            let body = format!(
                "Status: Proposed.\n\nIf the board withholds consent:\n\n{marker} {declaration}."
            );
            assert_eq!(
                scan(&[file(DR_PATH, "modified", Some(&body))], &Config::default()),
                Verdict::Hold(vec![DR_PATH.into()]),
                "{body}"
            );
        }
    }
}

#[test]
fn explicit_phrases_still_hold_a_deferred_record() {
    let cfg = Config {
        phrases: vec!["sign-off is merge".into()],
        ..Config::default()
    };
    for phrase in ["ratified on merge", "sign-off is merge"] {
        let body = format!("{}\n{phrase}", dr_paragraph());
        assert_eq!(
            scan(&[file(DR_PATH, "modified", Some(&body))], &cfg),
            Verdict::Hold(vec![DR_PATH.into()]),
            "{phrase}"
        );
    }
}

#[test]
fn only_the_candidate_with_the_positive_declaration_holds() {
    let positive = "spec/README.md";
    let files = [
        file(DR_PATH, "added", Some(&dr_paragraph())),
        file(positive, "modified", Some(&format!("Status: Proposed. {MERGE_DECLARATION}."))),
    ];
    assert_eq!(scan(&files, &Config::default()), Verdict::Hold(vec![positive.into()]));
}

#[test]
fn config_extends_paths_and_phrases_but_cannot_remove_built_ins() {
    let cfg = Config {
        paths: vec!["chips/*/design.md".into()],
        phrases: vec![r"sign-off\s+is\s+merge".into()],
    };
    // An explicit path alone does not hold: the phrase test still applies.
    let on_path = file("chips/fft/design.md", "added", Some("An ordinary design."));
    assert_eq!(scan(&[on_path], &cfg), Verdict::Clear);
    let declaring = file("chips/fft/design.md", "added", Some("Sign-off is merge."));
    assert!(matches!(scan(&[declaring], &cfg), Verdict::Hold(_)));
    // Built-ins stay, whatever the config says (additive only).
    assert!(declares_ratification("ratified on merge", &cfg));
    // An invalid extra regex degrades to a literal, never to a panic or a pass.
    let bad = Config {
        paths: vec![],
        phrases: vec!["(unclosed".into()],
    };
    assert!(declares_ratification("see (unclosed here", &bad));
    assert!(declares_ratification("ratified on merge", &bad));
    // From the effective config document.
    let doc = serde_json::json!({"champion": {"ratificationPaths": ["a/*.md"], "ratificationPhrases": ["x"]}});
    assert_eq!(
        Config::from_effective(&doc),
        Config {
            paths: vec!["a/*.md".into()],
            phrases: vec!["x".into()]
        }
    );
}

/// #15430: a proposed record that makes the two reviewer keys and the flip to
/// `Ratified` prerequisites of its own PR's merge, in no built-in phrase.
/// Minimal reconstructions of the wording fleet decision records use; their
/// contents live in private repos and are not copied.
const KEYS_BEFORE_MERGE: &str = "Status: proposed.\n\n## Ratification\n\nRatification of this record takes both independent reviewer keys (`ratification/ee-key/`, `ratification/market-key/`) on the PR that carries it, plus the flip of its status line to `RATIFIED` — both in that same PR, before merge.";
/// The same policy, stated merge first and with Markdown emphasis.
const KEYS_UNTIL_MERGED: &str = "**Status:** Proposed\n\nThis PR must not be merged until both reviewer keys are posted and the status line above reads **Ratified**: the two independent reviews are what ratify it.";
/// `KEYS_BEFORE_MERGE` with emphasis in place of its code ticks.
const KEYS_BEFORE_MERGE_EMPHASIZED: &str = "**Status:** proposed.\n\n## Ratification\n\n**Ratification** of this record takes **both independent reviewer keys** (`ratification/ee-key/`, `ratification/market-key/`) on the PR that carries it, plus the flip of its status line to **RATIFIED** — both in that same PR, **before merge**.";

/// Soft-wrap every paragraph of `text` to `width` columns, changing no words.
fn soft_wrapped(text: &str, width: usize) -> String {
    text.split("\n\n")
        .map(|paragraph| {
            let mut lines = vec![String::new()];
            for word in paragraph.split(' ') {
                let line = lines.last_mut().expect("starts with one line");
                if !line.is_empty() && line.len() + 1 + word.len() > width {
                    lines.push(String::new());
                }
                let line = lines.last_mut().expect("pushed above");
                if !line.is_empty() {
                    line.push(' ');
                }
                line.push_str(word);
            }
            lines.join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[test]
fn a_record_requiring_the_reviewer_keys_before_its_merge_is_held() {
    let path = "spec/decision-records/DR-0009.md";
    let cfg = Config::default();
    for body in [
        KEYS_BEFORE_MERGE,
        KEYS_BEFORE_MERGE_EMPHASIZED,
        KEYS_UNTIL_MERGED,
    ] {
        let verdict = scan(&[file(path, "added", Some(body))], &cfg);
        assert_eq!(verdict, Verdict::Hold(vec![path.to_string()]), "{body}");
        assert_eq!(decide(&verdict, &[], HEAD, Keys::NONE), Action::Hold, "{body}");
    }
}

/// The policy reads the same however an editor soft-wraps it. The line-bound
/// clause check held or cleared these same words with the wrap width.
#[test]
fn soft_wrapping_does_not_change_the_verdict() {
    let path = "spec/decision-records/DR-0009.md";
    let cfg = Config::default();
    for policy in [
        KEYS_BEFORE_MERGE,
        KEYS_BEFORE_MERGE_EMPHASIZED,
        KEYS_UNTIL_MERGED,
    ] {
        for width in [100usize, 80, 72, 60, 40] {
            let body = soft_wrapped(policy, width);
            let verdict = scan(&[file(path, "added", Some(&body))], &cfg);
            assert_eq!(verdict, Verdict::Hold(vec![path.to_string()]), "{body}");
            assert_eq!(decide(&verdict, &[], HEAD, Keys::NONE), Action::Hold, "{body}");
        }
    }
}

#[test]
fn a_bare_status_or_an_ordinary_review_request_stays_clear() {
    let cfg = Config::default();
    for body in [
        "Status: Proposed",
        // An ordinary request for two code reviews.
        "**Status:** Proposed\n\nThis change needs two code reviews before it can be merged.",
        // `two reviews` on its own is not the reviewer pair.
        "Status: Proposed\n\nRatification is a separate step. This record needs two reviews before it can be merged.",
        // The pair, with no ratification word beside it.
        "Status: Proposed\n\nThis proposal needs two independent reviews before it is merged.",
    ] {
        let verdict = scan(&[file("spec/decision-records/DR-0009.md", "added", Some(body))], &cfg);
        assert_eq!(verdict, Verdict::Clear, "{body}");
        assert_eq!(decide(&verdict, &[], HEAD, Keys::NONE), Action::None, "{body}");
    }
}

/// #17492: an operator ruling can ratify part of a record and leave the rest
/// proposed, so its status line reads `PARTIALLY RATIFIED`. The detector knew
/// only `Proposed` and `Ratified`, so a record whose own head-and-merge is the
/// ratification act scanned `Clear`, Champion cleared and the lane keyed no
/// head of the PR while the gate waited on both keys. Minimal reconstructions
/// of that record's wording; the files live in a private repo and are not
/// copied.
const PARTIAL_DR: &str = "spec/decision-records/DR-0001-target-spec.md";
const PARTIAL_RECORD: &str = "- **Status**: PARTIALLY RATIFIED — row 1 (supply) and the global\n  conditions of the target spec are ratified; rows 2–8 stay **proposed**\n  (operator ruling on PR #7, 2026-12-16: partial ratification). Set in this\n  pull request's head before review was requested, per `CLAUDE.md`. The ratification act is the EE and market\n  review recorded on that head, the operator's ratification, and the merge\n  commit; this line states the status that merges with them.";
const PARTIAL_SPEC: &str = "spec/target-spec.md";
const PARTIAL_TARGET: &str = "- **Status**: PARTIALLY RATIFIED — by\n  [DR-0001](decision-records/DR-0001-target-spec.md), on the pull request\n  that carries both files (operator ruling, PR #7, 2026-12-16). **Ratified:**\n  row 1 (supply), the global conditions (§1). **Proposed, not ratified:**\n  rows 2–8 (area); their numbers are targets under review until block-level\n  evidence exists and a later decision record ratifies them.";

#[test]
fn a_partially_ratified_record_whose_merge_ratifies_is_held() {
    let cfg = Config::default();
    // The decision record: its own head's reviews and its merge are the act.
    let verdict = scan(&[file(PARTIAL_DR, "modified", Some(PARTIAL_RECORD))], &cfg);
    assert_eq!(verdict, Verdict::Hold(vec![PARTIAL_DR.to_string()]));
    assert_eq!(decide(&verdict, &[], HEAD, Keys::NONE), Action::Hold);
    // Negative control: without the declaring sentence the record only
    // credits an operator ruling and holds nothing.
    let without = PARTIAL_RECORD
        .split(" The ratification act")
        .next()
        .unwrap();
    assert_eq!(scan(&[file(PARTIAL_DR, "modified", Some(without))], &cfg), Verdict::Clear);
    // The policy reads the same however an editor soft-wraps it.
    for width in [100usize, 80, 72, 60, 40] {
        let body = soft_wrapped(PARTIAL_RECORD, width);
        let verdict = scan(&[file(PARTIAL_DR, "modified", Some(&body))], &cfg);
        assert_eq!(verdict, Verdict::Hold(vec![PARTIAL_DR.to_string()]), "{body}");
    }
    // The spec's status bullet names the record and the ruling and no act of
    // its own PR: alone it holds nothing.
    let spec = scan(&[file(PARTIAL_SPEC, "modified", Some(PARTIAL_TARGET))], &cfg);
    assert_eq!(spec, Verdict::Clear);
    // The PR's whole change list, as the lane and Champion read it: the
    // record holds it, the README's row-status line does not.
    let readme =
        "Status: row 1 and the verification conditions are ratified; rows 2–8 are proposed.";
    let files = [
        file("spec/README.md", "modified", Some(readme)),
        file(PARTIAL_DR, "modified", Some(PARTIAL_RECORD)),
        file(PARTIAL_SPEC, "modified", Some(PARTIAL_TARGET)),
    ];
    assert_eq!(scan(&files, &cfg), Verdict::Hold(vec![PARTIAL_DR.to_string()]));
}

/// A partial status is a status, not a declaration: by itself it creates no
/// review obligation, and neither does a record that defers the rest of its
/// ratification to another PR.
#[test]
fn a_partial_status_alone_or_with_a_deferral_stays_clear() {
    let cfg = Config::default();
    for body in [
        "**Status**: PARTIALLY RATIFIED",
        "**Status**: PARTIALLY RATIFIED — row 1 is ratified; rows 2–8 stay **proposed**.",
        &format!("**Status**: PARTIALLY RATIFIED. {DR_DEFERRAL}"),
        &format!("**Status**: PARTIALLY RATIFIED. {DR_DEFERRAL}."),
        &format!("**Status**: PARTIALLY RATIFIED\n\n{DR_DEFERRAL}."),
        &format!("**Status**: PARTIALLY RATIFIED\r\n  \t\r\n{DR_DEFERRAL}."),
        "**Status**: PARTIALLY RATIFIED. Not ratified by merging this PR.",
        "**Status**: PARTIALLY RATIFIED. Does not ratify on merge.",
        "Status: row 1 RATIFIED; rows 2–8 PROPOSED (see Status above).",
    ] {
        let verdict = scan(&[file(PARTIAL_DR, "modified", Some(body))], &cfg);
        assert_eq!(verdict, Verdict::Clear, "{body}");
        assert_eq!(decide(&verdict, &[], HEAD, Keys::NONE), Action::None, "{body}");
    }
}

/// #17500 review: a condition above a deferral keeps its scope across a blank
/// line, and two metadata bullets are two clauses in either layout.
#[test]
fn a_conditional_heading_scopes_the_deferral_and_bullets_stay_apart() {
    let cfg = Config::default();
    let held = |body: &str| {
        scan(&[file(PARTIAL_DR, "modified", Some(body))], &cfg)
            == Verdict::Hold(vec![PARTIAL_DR.to_string()])
    };
    let deferral = "Ratification is a separate, operator-approved PR that flips this status line.";
    for lead in [
        "### If the board withholds consent",
        "### If the board withholds consent:",
        "If the board\nwithholds consent",
        "If the board\r\n  withholds consent:",
        "### If the board withholds consent.",
        "### If Acme Inc. withholds consent:",
        "If Acme Inc. withholds consent:",
        "If Acme Inc.\nwithholds consent:",
        "If Acme Incorporated withholds consent:",
        "If version 1.2 fails review:",
    ] {
        let body = format!("**Status**: Proposed.\n\n{lead}\n\n{deferral}");
        assert!(held(&body), "{body}");
    }
    for neutral in [
        "## Ratification",
        "**Owner**: Alice",
        "If needed, contact us.\nOwner: Alice",
        "If needed, contact us. Owner: Alice",
        "- If the board withholds consent\n- Owner: Alice",
    ] {
        let body = format!("**Status**: PARTIALLY RATIFIED\n\n{neutral}\n\n{deferral}");
        assert_eq!(
            scan(&[file(PARTIAL_DR, "modified", Some(&body))], &cfg),
            Verdict::Clear,
            "{body}"
        );
    }
    for sep in ["\n", "\n\n"] {
        for marker in ["-", "*"] {
            let body =
                format!("{marker} **Status**: PARTIALLY RATIFIED{sep}{marker} **Operator**: Alice");
            assert!(!held(&body), "{body:?}");
        }
    }
}

#[test]
fn a_conditional_section_ends_at_a_sibling_or_parent_heading() {
    let prefix = "Status: Proposed.\n\n### If the board withholds consent\n\n**Owner**: Alice";
    for (next, expected) in [
        ("", true),
        ("#### Review process\n\n", true),
        ("### Review process\n\n", false),
        ("## Review process\n\n", false),
    ] {
        let body = format!("{prefix}\n\n{next}{DR_DEFERRAL}.");
        assert_eq!(declares_ratification(&body, &Config::default()), expected, "{body}");
    }
}

#[test]
fn unordered_list_markers_preserve_the_meaning_of_a_deferral() {
    for bullet in ["-", "+", "*"] {
        let separate_items = format!("{bullet} Ratified\n{bullet} on merge.");
        assert!(!declares_ratification(&separate_items, &Config::default()), "{separate_items}");
    }
    for status in ["Proposed", "Partially Ratified"] {
        for bullet in ["-", "+", "*"] {
            for (heading, expected) in [("## Decision", false), ("## If consent is withheld", true)]
            {
                let body = format!(
                    "**Status**: {status}.\n\n{heading}\n\n{bullet} **Owner**: Alice\n{bullet} {DR_DEFERRAL}."
                );
                assert_eq!(declares_ratification(&body, &Config::default()), expected, "{body}");
            }
        }
    }
}

#[test]
fn a_hard_break_keeps_metadata_fields_separate() {
    for separator in ["  \n", "\\\n", "  \r\n", "\n\n"] {
        for policy in [DR_DEFERRAL, MERGE_DECLARATION] {
            let body = format!(
                "**Status**: PARTIALLY RATIFIED{separator}**Operator**: Alice\n\n{policy}."
            );
            let verdict = scan(&[file(PARTIAL_DR, "modified", Some(&body))], &Config::default());
            assert_eq!(
                verdict,
                if policy == DR_DEFERRAL {
                    Verdict::Clear
                } else {
                    Verdict::Hold(vec![PARTIAL_DR.into()])
                },
                "{body:?}"
            );
        }
    }
}

/// The partial status carries the same requirements any other status does:
/// the reviewer pair of the record's own PR, or a merge clause, holds it.
#[test]
fn a_partial_status_keeps_the_clause_and_key_requirements() {
    let cfg = Config::default();
    for body in [
        // The reviewer pair of the record's own PR (#15430).
        "**Status**: PARTIALLY RATIFIED\n\nRatification of rows 2–8 takes both independent reviewer keys on the PR that carries it, before merge.",
        // A merge clause, hyphenated status.
        "**Status**: Partially-Ratified\n\nRatification happens on the operator's merge",
        &format!("**Status**: PARTIALLY RATIFIED\n\n{DR_DEFERRAL}.\n\n{MERGE_DECLARATION}."),
        // A deferral does not clear an independent declaration.
        "**Status**: PARTIALLY RATIFIED. Ratification is a separate, operator-approved PR that flips this status line. Ratification happens on the operator's merge.",
    ] {
        let verdict = scan(&[file(PARTIAL_DR, "modified", Some(body))], &cfg);
        assert_eq!(verdict, Verdict::Hold(vec![PARTIAL_DR.into()]), "{body}");
        assert_eq!(decide(&verdict, &[], HEAD, Keys::NONE), Action::Hold, "{body}");
    }
}

/// #15456: the reviewer-pair phrase matrix, each through `scan` on a candidate
/// decision record. The sentence carries no merge, approval or operator
/// wording, so only the reviewer-pair path can hold it.
const PAIR_PATH: &str = "spec/decision-records/DR-0010.md";

fn pair_record(phrase: &str) -> String {
    format!("Status: Proposed\n\nRatification requires {phrase} on this PR.")
}

fn scan_pair(body: &str) -> Verdict {
    scan(&[file(PAIR_PATH, "added", Some(body))], &Config::default())
}

#[test]
fn the_reviewer_pair_spellings_that_hold() {
    for phrase in [
        // The plural controls.
        "both keys",
        "both independent reviewer keys",
        "two independent reviews",
        "two key reviews",
        "independent reviewers",
        // The key spellings the detector used to miss.
        "two keys",
        "both ratification keys",
        "both signing keys",
        "two ratification keys",
        "both of the keys",
        "the EE and market keys",
        // The singular match, kept: the false hold costs one operator comment.
        "an independent review",
    ] {
        let verdict = scan_pair(&pair_record(phrase));
        assert_eq!(verdict, Verdict::Hold(vec![PAIR_PATH.to_string()]), "{phrase}");
        assert_eq!(decide(&verdict, &[], HEAD, Keys::NONE), Action::Hold, "{phrase}");
    }
}

#[test]
fn an_ordinary_review_request_is_not_the_reviewer_pair() {
    for phrase in ["two reviews", "two code reviews"] {
        let verdict = scan_pair(&pair_record(phrase));
        assert_eq!(verdict, Verdict::Clear, "{phrase}");
        assert_eq!(decide(&verdict, &[], HEAD, Keys::NONE), Action::None, "{phrase}");
    }
}

/// A soft wrap inside the phrase is still the phrase; a blank paragraph
/// between the requirement and `this PR` is not one requirement.
#[test]
fn a_soft_wrap_inside_the_phrase_holds_and_a_paragraph_break_clears() {
    for body in [
        "Status: Proposed\n\nRatification requires two\nkeys on this PR.",
        "Status: Proposed\n\nRatification requires both\nratification keys on this PR.",
        "Status: Proposed\n\nRatification requires both of\nthe keys on this PR.",
        "Status: Proposed\n\nRatification requires the EE and\nmarket keys on this PR.",
    ] {
        let verdict = scan_pair(body);
        assert_eq!(verdict, Verdict::Hold(vec![PAIR_PATH.to_string()]), "{body}");
    }
    for body in [
        "Status: Proposed\n\nRatification requires two ratification keys.\n\nThis PR is the one.",
        "Status: Proposed\n\nRatification requires the EE and market keys.\n\nThis PR is the one.",
    ] {
        let verdict = scan_pair(body);
        assert_eq!(verdict, Verdict::Clear, "{body}");
    }
}

fn hold_note(head: &str) -> Comment {
    Comment::new(
        "fleet[bot]",
        &format!("{HOLD_MARKER}\n<!-- champion:hold-state head={head} -->\nmerging ratifies; the operator approves"),
    )
}

const RELEASE: &str = "clear the hold \u{2014} I read the spec and approve it";

#[test]
fn a_trusted_persons_comment_releases_the_hold() {
    let c = [hold_note(HEAD), Comment::new("rjwalters", RELEASE)];
    assert!(release_due(&c));
    assert_eq!(
        decide(&Verdict::Hold(vec!["spec/a.md".into()]), &c, HEAD, Keys::NONE),
        Action::Release
    );
    // Leading courtesy and mention are tolerated.
    assert!(is_release_instruction("@champion please clear the hold \u{2014} ok"));
}

#[test]
fn a_bot_or_champion_comment_does_not_release_it() {
    let verdict = Verdict::Hold(vec!["spec/a.md".into()]);
    for who in [
        Comment::new("fleet[bot]", RELEASE),
        Comment::new("Loom-Bot[BOT]", RELEASE),
    ] {
        let c = [hold_note(HEAD), who];
        assert!(!release_due(&c));
        assert_eq!(decide(&verdict, &c, HEAD, Keys::NONE), Action::Stands);
    }
    // Champion's own markers are never a person's release, whoever posts them.
    let own = Comment::new("rjwalters", &format!("<!-- champion:note -->\n{RELEASE}"));
    assert!(!release_due(&[hold_note(HEAD), own]));
    // A release that predates the hold does not carry over.
    assert!(!release_due(&[Comment::new("rjwalters", RELEASE), hold_note(HEAD)]));
}

#[test]
fn only_an_explicit_hold_clear_releases() {
    for no in [
        "do not clear the hold yet",
        "merge anyway",
        "ok to merge",
        "can we clear the hold?",
        "looks good to me",
        "please do not clear the hold",
    ] {
        assert!(!is_release_instruction(no), "{no}");
    }
    for yes in [
        "clear the hold \u{2014} approved",
        "Clear the hold.",
        "lift this hold: fine",
        "override the hold",
    ] {
        assert!(is_release_instruction(yes), "{yes}");
    }
}

#[test]
fn a_hand_removed_label_is_not_a_release() {
    // `decide` takes no label input: with the notice standing and no person's
    // comment, whatever the label state, the answer is "stands" (the tick
    // re-asserts `loom:blocked`).
    let verdict = Verdict::Hold(vec!["spec/a.md".into()]);
    assert_eq!(decide(&verdict, &[hold_note(HEAD)], HEAD, Keys::NONE), Action::Stands);
}

#[test]
fn the_state_machine_walks_hold_release_rearm_clear() {
    let verdict = Verdict::Hold(vec!["spec/a.md".into()]);
    // Fresh.
    assert_eq!(decide(&verdict, &[], HEAD, Keys::NONE), Action::Hold);
    // A quote of the marker is prose, not state.
    let quote = Comment::new("x", &format!("see {HOLD_MARKER}"));
    assert_eq!(decide(&verdict, &[quote], HEAD, Keys::NONE), Action::Hold);
    // Released at this head: nothing more, and the merge may proceed.
    let released = Comment::new(
        "fleet[bot]",
        &format!("{RELEASED_MARKER}\n<!-- champion:hold-state head={HEAD} -->"),
    );
    let c = [
        hold_note(HEAD),
        Comment::new("rjwalters", RELEASE),
        released.clone(),
    ];
    assert_eq!(
        episode(&c),
        Episode::Released {
            head: Some(HEAD.into())
        }
    );
    assert_eq!(decide(&verdict, &c, HEAD, Keys::NONE), Action::None);
    // A push after the release that still declares it re-arms.
    assert_eq!(decide(&verdict, &c, "def5678", Keys::NONE), Action::Hold);
    // The head stopped declaring it: close the episode, once.
    assert_eq!(decide(&Verdict::Clear, &[hold_note(HEAD)], HEAD, Keys::NONE), Action::Clear);
    let cleared = Comment::new("fleet[bot]", CLEARED_MARKER);
    assert_eq!(
        decide(&Verdict::Clear, &[hold_note(HEAD), cleared], HEAD, Keys::NONE),
        Action::None
    );
    assert_eq!(decide(&Verdict::Clear, &[], HEAD, Keys::NONE), Action::None);
}

/// #14833: `stands` is same-head only. A Doctor push that still declares
/// ratification moves the head; the next tick must re-arm with a fresh notice
/// recording the new head, or the newest `champion:hold-state` record stays at
/// the old head and an audited `merge-pr.sh --release-hold` refuses the
/// release forever.
#[test]
fn a_hold_at_an_older_head_re_arms_with_a_fresh_notice() {
    let verdict = Verdict::Hold(vec!["spec/a.md".into()]);
    let moved = "def5678def5678def5678def5678def5678";
    let c = [hold_note(HEAD)];
    assert_eq!(decide(&verdict, &c, HEAD, Keys::NONE), Action::Stands);
    assert_eq!(decide(&verdict, &c, moved, Keys::NONE), Action::Hold);
    // A legacy notice with no recorded head cannot prove the head either:
    // re-arm once so the fresh notice records it.
    let legacy = Comment::new("fleet[bot]", HOLD_MARKER);
    assert_eq!(decide(&verdict, &[legacy], HEAD, Keys::NONE), Action::Hold);
    // Once the re-arm's notice lands at the new head, a repeat tick is quiet
    // — exactly one notice per held head.
    let c2 = [hold_note(HEAD), hold_note(moved)];
    assert_eq!(decide(&verdict, &c2, moved, Keys::NONE), Action::Stands);
}

#[test]
fn an_unreadable_candidate_never_merges_and_never_drops_a_hold() {
    let unreadable = Verdict::Unreadable(vec!["spec/a.md".into()]);
    // Unreachable from the CLI (#13932 fails closed first); if one arrives
    // anyway it opens or keeps a hold, never a silent pass.
    assert_eq!(decide(&unreadable, &[], HEAD, Keys::NONE), Action::Hold);
    assert_eq!(decide(&unreadable, &[hold_note(HEAD)], HEAD, Keys::NONE), Action::Stands);
}

/// #13932: a candidate whose head content could not be read is named by
/// [`unreadable_candidates`] even when another file already holds — the verb
/// exits 3 on a non-empty list instead of printing a truncated `files=`
/// evidence line at rc=0. The old behaviour held on the readable hit and
/// silently dropped the unreadable path.
#[test]
fn an_unreadable_candidate_is_named_even_when_another_file_holds() {
    let cfg = Config::default();
    let hit = file("spec/spec.md", "modified", Some("Ratified on merge."));
    let unreadable = file("docs/decisions/0002.md", "added", None);
    // The old behaviour: hold on the readable hit, unreadable dropped.
    assert_eq!(
        scan(&[hit.clone(), unreadable.clone()], &cfg),
        Verdict::Hold(vec!["spec/spec.md".into()])
    );
    // The verb's fail-closed check: the unreadable candidate is named.
    assert_eq!(
        unreadable_candidates(&[hit, unreadable], &cfg),
        ["docs/decisions/0002.md".to_string()]
    );
    // A renamed file matched by its old name is still read (at the new path)
    // and still fail-closed when that read fails.
    let mut renamed = file("docs/overview.md", "renamed", None);
    renamed.previous_filename = Some("spec/spec.md".into());
    assert_eq!(unreadable_candidates(&[renamed], &cfg), ["docs/overview.md".to_string()]);
}

/// Every candidate readable → the fail-closed check stays empty and the
/// verdict is unchanged; a removed file is never read, a non-candidate is
/// never read, and zero candidates is simply `clear`.
#[test]
fn readable_removed_and_non_candidates_leave_the_unreadable_list_empty() {
    let cfg = Config::default();
    let hit = file("spec/spec.md", "modified", Some("Ratified on merge."));
    let plain = file("spec/other.md", "modified", Some("Nothing to hold on."));
    let removed = file("spec/gone.md", "removed", None);
    let non_candidate = file("rtl/fft.v", "modified", None);
    let files = [hit, plain, removed, non_candidate];
    assert_eq!(scan(&files, &cfg), Verdict::Hold(vec!["spec/spec.md".into()]));
    assert!(unreadable_candidates(&files, &cfg).is_empty());
    assert_eq!(scan(&[], &cfg), Verdict::Clear);
    assert!(unreadable_candidates(&[], &cfg).is_empty());
}

/// #16711: both trusted keys approving the current head ratify without a
/// person's release, for a never-held PR and an already-held one alike.
#[test]
fn two_approving_keys_at_this_head_release_without_the_operator() {
    let verdict = Verdict::Hold(vec!["spec/a.md".into()]);
    // A new PR: no hold is ever posted; the keys' release is recorded.
    assert_eq!(decide(&verdict, &[], HEAD, Keys::PASS), Action::Keys);
    // An already-held PR at this head, and one held at an older head.
    assert_eq!(decide(&verdict, &[hold_note(HEAD)], HEAD, Keys::PASS), Action::Keys);
    assert_eq!(decide(&verdict, &[hold_note("def5678")], HEAD, Keys::PASS), Action::Keys);
    // The next tick stays quiet while the effective keys still approve.
    let keys_note = Comment::new(
        "fleet[bot]",
        &format!(
            "{RELEASED_MARKER}\n<!-- champion:hold-state head={HEAD} -->\n{KEYS_LINE} head={HEAD} -->"
        ),
    );
    let c = [hold_note(HEAD), keys_note];
    assert_eq!(
        episode(&c),
        Episode::KeysReleased {
            head: Some(HEAD.into())
        }
    );
    assert_eq!(decide(&verdict, &c, HEAD, Keys::PASS), Action::None);
    assert!(crate::champion_hold::standing_hold(&[c[0].body.clone(), c[1].body.clone()]).is_none());
    // Overlapping holds: the keys release only the ratification hold. A
    // standing merge-risk or critical-file hold (e.g. a permission increase)
    // still holds the PR on its own.
    for other in [
        crate::champion_hold::MERGE_RISK_HOLD_MARKER,
        crate::champion_hold::CRITICAL_FILE_HOLD_MARKER,
    ] {
        let thread = [other.to_string(), c[0].body.clone(), c[1].body.clone()];
        assert!(crate::champion_hold::standing_hold(&thread).is_some(), "{other}");
    }
    // A person's pending release is still recorded as theirs.
    let c = [hold_note(HEAD), Comment::new("rjwalters", RELEASE)];
    assert_eq!(decide(&verdict, &c, HEAD, Keys::PASS), Action::Release);
    assert_eq!(Action::Keys.as_str(), "keys");
}

/// #16711: keys that do not pass at this head — a changed head (the keys
/// name the old one), a missing, negative or untrusted key — change nothing:
/// the hold opens or stands exactly as before. The verb computes `keys_pass`
/// from trusted markers at the current head only, so each of those reaches
/// `decide` as `false`.
#[test]
fn keys_that_do_not_pass_at_this_head_still_hold() {
    let verdict = Verdict::Hold(vec!["spec/a.md".into()]);
    assert_eq!(decide(&verdict, &[], HEAD, Keys::NONE), Action::Hold);
    assert_eq!(decide(&verdict, &[hold_note(HEAD)], HEAD, Keys::NONE), Action::Stands);
    // Released by the keys at an older head, pushed since: re-arm.
    let keys_note = Comment::new(
        "fleet[bot]",
        &format!("{RELEASED_MARKER}\n<!-- champion:hold-state head={HEAD} -->\n{KEYS_LINE} head={HEAD} -->"),
    );
    assert_eq!(
        decide(&verdict, &[hold_note(HEAD), keys_note], "def5678", Keys::NONE),
        Action::Hold
    );
    // An unreadable candidate never passes on keys.
    let unreadable = Verdict::Unreadable(vec!["spec/a.md".into()]);
    assert_eq!(decide(&unreadable, &[], HEAD, Keys::PASS), Action::Hold);
    // A clear verdict is unaffected by keys.
    assert_eq!(decide(&Verdict::Clear, &[], HEAD, Keys::PASS), Action::None);
    assert_eq!(decide(&Verdict::Clear, &[hold_note(HEAD)], HEAD, Keys::PASS), Action::Clear);
}

fn routed_note(head: &str) -> Comment {
    Comment::new(
        "fleet[bot]",
        &format!("{RELEASED_MARKER}\n<!-- champion:hold-state head={head} -->\n{DOCTOR_LINE} head={head} -->"),
    )
}

/// #16715: the ee key's `request-changes` at this head routes the PR to
/// Doctor — from a never-held PR, from a released one, and from one already
/// held at this very head (the late review: the hold notice went out while
/// the ee key was pending). A person's pending release and a clear verdict
/// still win, exactly as over the keys' release.
#[test]
fn an_ee_request_changes_at_this_head_goes_to_doctor() {
    let verdict = Verdict::Hold(vec!["spec/a.md".into()]);
    let doctor = Keys {
        pass: false,
        request_changes: true,
    };
    assert_eq!(decide(&verdict, &[], HEAD, doctor), Action::Doctor);
    assert_eq!(decide(&verdict, &[hold_note(HEAD)], HEAD, doctor), Action::Doctor);
    assert_eq!(decide(&verdict, &[hold_note("def5678")], HEAD, doctor), Action::Doctor);
    assert_eq!(
        decide(&verdict, &[Comment::new("fleet[bot]", RELEASED_MARKER)], HEAD, doctor),
        Action::Doctor
    );
    // A person's release is still recorded as theirs.
    let c = [hold_note(HEAD), Comment::new("rjwalters", RELEASE)];
    assert_eq!(decide(&verdict, &c, HEAD, doctor), Action::Release);
    // A head that no longer declares it is cleared; the rejection is moot.
    assert_eq!(decide(&Verdict::Clear, &[], HEAD, doctor), Action::None);
    assert_eq!(decide(&Verdict::Clear, &[hold_note(HEAD)], HEAD, doctor), Action::Clear);
    assert_eq!(Action::Doctor.as_str(), "doctor");
}

#[test]
fn a_pending_handoff_retries_or_returns_to_an_ordinary_hold() {
    let mut pending = hold_note(HEAD);
    pending
        .body
        .push_str("\n<!-- champion:ratification-doctor-pending -->");
    let verdict = Verdict::Hold(vec!["spec/a.md".into()]);
    let comments = &[pending];
    assert_eq!(
        decide(
            &verdict,
            comments,
            HEAD,
            Keys {
                pass: false,
                request_changes: true
            }
        ),
        Action::Doctor
    );
    assert_eq!(decide(&verdict, comments, HEAD, Keys::NONE), Action::Hold);
}

/// #16715: the routing notice is a released marker carrying the doctor line.
/// At the head it records, a repeat tick is quiet and stops the pass — never
/// `None`, which would let the other criteria merge a head the ee key
/// rejected; a moved head re-arms with a fresh hold for the keys to review.
/// `standing_hold` ends the ratification episode on it, so with a merge-risk
/// hold standing that is the hold that remains.
#[test]
fn a_routed_head_stays_doctors_and_a_moved_head_re_arms() {
    let verdict = Verdict::Hold(vec!["spec/a.md".into()]);
    fn one(c: &Comment) -> &[Comment] {
        std::slice::from_ref(c)
    }
    let routed = routed_note(HEAD);
    assert_eq!(
        episode(one(&routed)),
        Episode::Routed {
            head: Some(HEAD.into()),
        }
    );
    assert_eq!(decide(&verdict, one(&routed), HEAD, Keys::NONE), Action::Routed);
    // The keys at the moved head name the old one: a fresh hold, no routing.
    assert_eq!(decide(&verdict, one(&routed), "def5678", Keys::NONE), Action::Hold);
    let thread = [
        crate::champion_hold::MERGE_RISK_HOLD_MARKER.to_string(),
        hold_note(HEAD).body,
        routed.body,
    ];
    assert_eq!(
        crate::champion_hold::standing_hold(&thread),
        Some(crate::champion_hold::HoldKind::MergeRisk)
    );
    // Without the doctor line the same notice is a plain release, and a
    // notice that merely quotes the line in prose is too (#5371).
    let released = Comment::new(
        "fleet[bot]",
        &format!("{RELEASED_MARKER}\n<!-- champion:hold-state head={HEAD} -->"),
    );
    assert_eq!(decide(&verdict, one(&released), HEAD, Keys::NONE), Action::None);
    assert_eq!(
        episode(one(&released)),
        Episode::Released {
            head: Some(HEAD.into())
        }
    );
    let quoted = Comment::new(
        "fleet[bot]",
        &format!(
            "{RELEASED_MARKER}\n<!-- champion:hold-state head={HEAD} -->\nSee `{DOCTOR_LINE} head={HEAD} -->` above."
        ),
    );
    assert_eq!(
        episode(one(&quoted)),
        Episode::Released {
            head: Some(HEAD.into())
        }
    );
    assert_eq!(decide(&verdict, one(&quoted), HEAD, Keys::NONE), Action::None);
    assert_eq!(Action::Routed.as_str(), "routed");
}

/// #16715: the author set is 2am's "WHO COUNTS AS AN AUTHOR", login for
/// login, and the design references it reads from a PR body are the closing
/// ones only.
#[test]
fn the_author_set_is_who_counts_as_an_author() {
    assert_eq!(norm_login(" @Example-Org-Builder[bot] "), "example-org-builder[bot]");
    assert_eq!(norm_login(""), "");
    let body = "Closes #12 and fixes other/repo#34; Ratification of #56.\nPart of #99 is not a design ref.\n\nDesign-Authors: @Frank, gina;HANK\nDesign-Author: idle";
    assert_eq!(design_refs(body), vec![(None, 12), (Some("other/repo".into()), 34), (None, 56)]);
    assert_eq!(design_authors(body), ["frank", "gina", "hank", "idle"]);
    let commits = [
        Commit {
            author: Some("Alice[bot]".into()),
            committer: Some("web-flow".into()),
            message: "feat: x\n\nCo-authored-by: Bob <bob@users.noreply.github.com>\n\
                      Co-authored-by: Carol <123456+carol@users.noreply.github.com>\n\
                      Co-authored-by: Dave <dave@example.com>"
                .into(),
        },
        Commit::default(),
    ];
    let set = author_set("@PR-Author", body, &commits, &["issue-author".into(), "null".into()]);
    let expected: BTreeSet<String> = [
        "pr-author",
        "frank",
        "gina",
        "hank",
        "idle",
        "alice[bot]",
        "web-flow",
        "bob",
        "carol",
        "issue-author",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    assert_eq!(set, expected);
}

/// #16715: the routing gate is the release decision's two checks, in 2am's
/// order. The lane's own markers name a role per key, so they are never an
/// author of the PR and never one session; a hand-applied key is both at
/// once only when its reviewer says so.
#[test]
fn the_routing_gate_mirrors_the_release_decision_checks() {
    use crate::role_runner::ratification_lane::{Key, MarkerForm, MarkerFormat, MarkerLink};
    let at = chrono::DateTime::parse_from_rfc3339("2026-12-03T12:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let link = |reviewer: &str| MarkerLink {
        comment_id: 1,
        created_at: at,
        url: "https://example/pull/7#issuecomment-1".into(),
        format: MarkerFormat::RatifyKey,
        form: MarkerForm::Comment,
        verdict: Some("request-changes".into()),
        reviewer: Some(reviewer.into()),
        ee_classification: crate::role_runner::ratification_lane::EeClassification::Unflagged,
        row_list: false,
    };
    let status = |ee: Option<MarkerLink>, market: Option<MarkerLink>| LaneStatus {
        head_sha: HEAD.into(),
        ee: KeyStatus {
            key: Key::Ee,
            effective: ee,
            superseded: Vec::new(),
        },
        market: KeyStatus {
            key: Key::Market,
            effective: market,
            superseded: Vec::new(),
        },
    };
    let (alice, nobody): (BTreeSet<String>, BTreeSet<String>) =
        (["alice"].into_iter().map(str::to_string).collect(), BTreeSet::new());
    // The lane's markers: a role per key.
    let lane = status(Some(link("ratification-ee")), Some(link("ratification-market")));
    assert_eq!(routing_gate(&lane, &alice), None);
    // The ee verdict alone decides the routing; a missing market key adds no gate.
    assert_eq!(routing_gate(&status(Some(link("ratification-ee")), None), &alice), None);
    // A reviewer in the author set withholds it — either key (2am#388), login case and `@` aside.
    assert_eq!(
        routing_gate(&status(Some(link("Alice")), Some(link("ratification-market"))), &alice),
        Some(Gate::SelfAuthor)
    );
    assert_eq!(
        routing_gate(&status(Some(link("ratification-ee")), Some(link("@ALICE"))), &alice),
        Some(Gate::SelfAuthor)
    );
    // Both keys from one session withholds it (2am#378), when neither is an author.
    assert_eq!(
        routing_gate(&status(Some(link("session-x")), Some(link("Session-X"))), &nobody),
        Some(Gate::SameSession)
    );
    // Self-author is checked first, as in `release`.
    assert_eq!(
        routing_gate(&status(Some(link("alice")), Some(link("alice"))), &alice),
        Some(Gate::SelfAuthor)
    );
    assert_eq!(Gate::SelfAuthor.as_str(), "self-author");
    assert_eq!(Gate::SameSession.as_str(), "same-session");
}

#[test]
fn a_conditional_lead_survives_abbreviations_and_without() {
    let cfg = Config::default();
    let tail = "Ratification is a separate, operator-approved PR that flips this status line.";
    for lead in [
        "If Dr. Smith withholds consent:",
        "If Dr. Smith withholds consent",
        "Without sign-off from the board:",
    ] {
        let body = format!("**Status**: Proposed\n\n{lead}\n\n{tail}");
        let v = scan(&[file("docs/decision.md", "modified", Some(&body))], &cfg);
        assert_eq!(v, Verdict::Hold(vec!["docs/decision.md".to_string()]), "{body}");
    }
}
