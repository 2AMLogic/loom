//! Tests for `extract-refs` (epic #7810, PR 4).

use super::*;

fn comment(login: &str, body: &str) -> Comment {
    Comment {
        author: Author {
            login: login.to_string(),
        },
        body: body.to_string(),
        ..Comment::default()
    }
}

fn input(body: &str, comments: Vec<Comment>) -> Input {
    Input {
        body: body.to_string(),
        comments,
        ..Input::default()
    }
}

fn refs(body: &str, comments: Vec<Comment>) -> String {
    extract(&input(body, comments), DEFAULT_BOT_LOGIN)
}

// ---------------------------------------------------------------------------
// The vocabulary
// ---------------------------------------------------------------------------

#[test]
fn each_declared_phrase_yields_its_reference() {
    for phrase in [
        "Blocked by #7",
        "Depends on #7",
        "Requires #7",
        "**Epic** #7",
    ] {
        assert_eq!(refs(phrase, vec![]), "7", "{phrase}");
    }
}

#[test]
fn markup_between_the_phrase_and_the_reference_is_tolerated() {
    assert_eq!(refs("**Blocked by:** #7", vec![]), "7");
    assert_eq!(refs("_Depends on_ #7", vec![]), "7");
}

#[test]
fn a_bare_mention_with_no_phrase_is_not_a_reference() {
    // A prose `#7` is not a declaration. Counting it would park issues on
    // every number anyone happened to cite.
    assert_eq!(refs("see #7 for context", vec![]), "");
    assert_eq!(refs("`owner/repo#7`", vec![]), "");
}

#[test]
fn retracted_park_markers_are_not_prose_in_bodies_or_comments() {
    let marker = "<!-- loom:park Blocked by: #1049 by=guide -->";
    let audit = "Park withdrawn: #1049 — by=guide reason=\"retired\"";
    let withdrawn = format!("`{marker}`\n\n{audit}");
    assert_eq!(refs(&withdrawn, vec![]), "");
    // Existing prose extraction accepts an indented dependency.
    let body = format!("    Depends on #1051\n\n{withdrawn}");
    let human = comment("a-human", &format!("{withdrawn}\nRequires #1052"));
    assert_eq!(refs(&body, vec![human]), "1051 1052");

    // An audit in another document cannot withdraw this citation.
    assert_eq!(refs(&format!("`{marker}`"), vec![comment("a-human", audit)]), "1049");
}

#[test]
fn only_a_later_withdrawal_of_the_same_blocker_masks_a_quoted_marker() {
    let marker = "<!-- loom:park Blocked by: #1049 by=curator -->";
    let audit = "Park withdrawn: #1049 — by=guide reason=\"retired\"";
    for body in [
        format!("`{marker}`"),
        format!("{marker}\n\n{audit}"),
        format!("`{marker}`\n\n{audit}\n\n```\n{marker}"),
        format!("`{marker}`\n\nPark withdrawn: other/repo#1049"),
        format!("`{marker}`\n\nPark withdrawn: #1050 — reason=\"see #1049\""),
        format!("`<!-- loom:park Blocked by: #1049, #1051 -->`\n\n{audit}"),
    ] {
        assert_eq!(refs(&body, vec![]), "1049", "{body}");
    }
}

/// A quoted audit line is an example. The exception is a fence that the
/// withdrawn marker's own delimiter opened.
#[test]
fn an_audit_line_inside_code_withdraws_nothing() {
    let marker = "<!-- loom:park Blocked by: #1049 by=curator -->";
    let audit = "Park withdrawn: #1049 — by=guide reason=\"retired\"";
    let quoted = format!("Waiting on `{marker}`.");
    let stray = format!("Needs the ` flag\n{marker}\nsee `foo`");
    for park in [&quoted, &stray] {
        for example in [
            format!("```text\n{audit}\n```"),
            format!("~~~\n{audit}"),
            format!("    {audit}"),
            format!("- item\n  ```\n  {audit}\n  ```"),
            format!("Example: `output\n{audit}\n`"),
        ] {
            assert_eq!(refs(&format!("{park}\n\n{example}"), vec![]), "1049", "{example}");
        }
        assert_eq!(refs(&format!("{park}\n\n{audit}"), vec![]), "", "{park}");
    }

    let wrapped = "```<!-- loom:park Blocked by: #1050 by=curator\n     \
                   reason=\"a ` and ``code spans``\" -->```";
    let withdrawn = format!("{wrapped}\n\n{}", audit.replace("1049", "1050"));
    assert_eq!(refs(&withdrawn, vec![]), "");
    // That delimiter must not turn a later example inside out either.
    let body = format!("{quoted}\n\n{withdrawn}\n\n```\n{audit}\n```");
    assert_eq!(refs(&body, vec![]), "1049");
}

#[test]
fn masking_a_quoted_record_keeps_the_citations_around_it() {
    let quoted = "`<!-- loom:park Blocked by: #1 reason=\"see `Blocked by #2`\" -->`";
    let audit = "Park withdrawn: #1 — by=guide reason=\"retired\"";
    assert_eq!(
        refs(&format!("Requires #3 {quoted} Requires #4\nDepends on #5\n\n{audit}"), vec![]),
        "3 4 5"
    );
    // A quoted bare sentinel has no end of its own. It must not reach into the
    // live record after it, or the prose between them.
    let live = "<!-- loom:park Blocked by: #7 reason=\"Requires #8\" -->";
    let audit = "Park withdrawn: #6 — by=guide reason=\"retired\"";
    assert_eq!(
        refs(&format!("`<!-- loom:park ` Requires #6\n\n{live}\n\n{audit}"), vec![]),
        "6 7 8"
    );
    assert_eq!(refs(&format!("`<!-- loom:park ` Requires #6 ` -->`\n\n{audit}"), vec![]), "6");
}

#[test]
fn references_are_sorted_numerically_and_deduplicated() {
    // `sort -un` — numeric here, unlike the lexicographic line sorts that feed
    // a hash. 9 precedes 10.
    assert_eq!(refs("Blocked by #10\nDepends on #9\nRequires #9", vec![]), "9 10");
}

#[test]
fn no_references_yields_an_empty_string() {
    assert_eq!(refs("nothing here", vec![]), "");
}

// ---------------------------------------------------------------------------
// #4507: the self-perpetuating loop
// ---------------------------------------------------------------------------

#[test]
fn the_automation_identitys_own_comment_never_contributes() {
    // THE bug: the bot's prior report quotes the matched phrase back into the
    // thread, so a naive body+comments scan re-matches its own report forever.
    assert_eq!(
        refs(
            "Fixed, no dependency now.",
            vec![comment(
                DEFAULT_BOT_LOGIN,
                "Premise possibly stale: Blocked by #7"
            )]
        ),
        ""
    );
}

#[test]
fn the_login_match_tolerates_both_spellings_the_forge_uses() {
    // `gh issue view --json comments` reports a bare login; other paths report
    // `app/<login>` or `<login>[bot]`. Matching one spelling lets the loop back
    // in through the other.
    for spelling in [
        "loom-fleet-dispatch",
        "app/loom-fleet-dispatch",
        "loom-fleet-dispatch[bot]",
        "app/Loom-Fleet-Dispatch[bot]",
        "LOOM-FLEET-DISPATCH",
    ] {
        assert_eq!(refs("clean body", vec![comment(spelling, "Blocked by #7")]), "", "{spelling}");
    }
}

#[test]
fn a_comment_carrying_an_own_marker_is_excluded_whoever_wrote_it() {
    // Belt and suspenders on top of the author check: the marker identifies
    // the mechanism regardless of which login the forge attributes it to.
    for marker in [
        "<!-- curator:dep-recheck:abc -->",
        "<!-- curator:operator-premise-recheck:abc -->",
    ] {
        assert_eq!(
            refs("clean body", vec![comment("a-human", &format!("Blocked by #7\n{marker}"))]),
            "",
            "{marker}"
        );
    }
}

#[test]
fn a_genuine_human_comment_still_contributes() {
    // The loop fix must not also deafen the mechanism to new information —
    // that would be a silent regression in the safe-looking direction.
    assert_eq!(
        refs("clean body", vec![comment("a-human", "Actually this is Blocked by #7 now")]),
        "7"
    );
}

#[test]
fn the_body_is_always_scanned_even_when_every_comment_is_excluded() {
    assert_eq!(refs("Blocked by #7", vec![comment(DEFAULT_BOT_LOGIN, "Depends on #9")]), "7");
}

#[test]
fn a_custom_bot_login_is_honoured() {
    let i = input("clean", vec![comment("other-bot", "Blocked by #7")]);
    assert_eq!(extract(&i, "other-bot"), "");
    assert_eq!(extract(&i, DEFAULT_BOT_LOGIN), "7");
}

#[test]
fn an_author_field_absent_entirely_does_not_match_the_bot() {
    // `gh` omits the author on some comment shapes. An empty login must not
    // compare equal to the bot's, or an ordinary comment is silently dropped.
    let i: Input =
        serde_json::from_str(r#"{"body":"b","comments":[{"body":"Blocked by #7"}]}"#).unwrap();
    assert_eq!(extract(&i, DEFAULT_BOT_LOGIN), "7");
}

#[test]
fn a_body_only_document_decodes() {
    let i: Input = serde_json::from_str(r#"{"body":"Blocked by #7"}"#).unwrap();
    assert_eq!(extract(&i, DEFAULT_BOT_LOGIN), "7");
}

// ---------------------------------------------------------------------------
// #17442: a `loom:epic-phase` child's `**Epic** #N` is its parent, not a blocker
// ---------------------------------------------------------------------------

fn epic_phase(body: &str, comments: Vec<Comment>) -> Input {
    let mut i = input(body, comments);
    i.labels = vec![EPIC_PHASE_LABEL.to_string()];
    i
}

#[test]
fn an_epic_phase_issue_s_parent_link_is_not_a_reference() {
    // iapyx#8's shape: the body opens with the `**Epic**` line naming the
    // parent epic, which stays open until every phase closes. Only the park
    // record's blocker is extracted.
    let body = "**Epic**: #7 — Conformance and differential infrastructure\n\n\
                Part of epic #7. Phase 1, no blocking dependencies.\n\n\
                <!-- loom:park Blocked by: #5 by=builder reason=\"needs #5\" -->";
    assert_eq!(extract(&epic_phase(body, vec![]), DEFAULT_BOT_LOGIN), "5");
    // The label governs the whole artifact text, comments included.
    let i = epic_phase("Part of a phase.", vec![comment("a-human", "**Epic** #7\nBlocked by #9")]);
    assert_eq!(extract(&i, DEFAULT_BOT_LOGIN), "9");
}

#[test]
fn every_other_phrase_is_still_a_reference_on_an_epic_phase_issue() {
    let mut i = epic_phase("**Epic**: #7", vec![]);
    i.body
        .push_str("\nBlocked by #10\nDepends on #11\nRequires #12");
    assert_eq!(extract(&i, DEFAULT_BOT_LOGIN), "10 11 12");
}

#[test]
fn a_number_cited_both_as_parent_and_as_blocker_is_kept() {
    // The drop is per match, so the same `#7` still counts where a real
    // dependency phrase introduces it.
    let i = epic_phase("**Epic**: #7\nBlocked by #7", vec![]);
    assert_eq!(extract(&i, DEFAULT_BOT_LOGIN), "7");
}

#[test]
fn the_parent_link_phrase_is_spelled_exactly_as_dependency_phrases_spell_it() {
    // `extract_with` tells a parent link apart by the text its alternation
    // matched, so the phrase compared against must be the one matched.
    let re = Regex::new(&format!("({DEPENDENCY_PHRASES})")).unwrap();
    assert_eq!(
        re.captures(PARENT_LINK_PHRASE)
            .unwrap()
            .get(1)
            .unwrap()
            .as_str(),
        PARENT_LINK_PHRASE
    );
}

#[test]
fn the_parent_link_still_counts_without_the_phase_label() {
    // Unchanged for every other issue (#17442 AC 4): the label is the signal.
    let body = "**Epic**: #7\n<!-- loom:park Blocked by: #5 by=builder -->";
    assert_eq!(refs(body, vec![]), "5 7");
    let mut other = input(body, vec![]);
    other.labels = vec!["loom:epic".to_string(), "loom:blocked".to_string()];
    assert_eq!(extract(&other, DEFAULT_BOT_LOGIN), "5 7", "an exact label match");
}

#[test]
fn labels_are_optional_in_the_stdin_document() {
    let bare: Input = serde_json::from_str(r#"{"body":"**Epic** #7"}"#).unwrap();
    assert_eq!(extract(&bare, DEFAULT_BOT_LOGIN), "7");
    let labelled: Input =
        serde_json::from_str(r#"{"body":"**Epic** #7","labels":["loom:epic-phase"]}"#).unwrap();
    assert_eq!(extract(&labelled, DEFAULT_BOT_LOGIN), "");
}

// ---------------------------------------------------------------------------
// #8011: undisclosed divergences from the pre-port shell
// ---------------------------------------------------------------------------

#[test]
fn a_phrase_and_its_reference_may_be_split_across_a_newline() {
    // The pre-port shell's `grep -oE` was line-oriented and could never see
    // this; kept intentionally (fail-safe direction — see `phrase_re`'s doc).
    assert_eq!(refs("Blocked by\n#42", vec![]), "42");
}

#[test]
fn bot_login_normalises_symmetrically_on_both_sides() {
    // The shell only normalised the comment AUTHOR's app/[bot] shape, not the
    // supplied --bot-login itself, so passing the "app/"-prefixed spelling
    // would never have matched a bare-login author. Both sides go through
    // `normalise_login` here, so it does (arguably a fix, see its doc).
    let i = input("clean body", vec![comment("loom-fleet-dispatch", "Depends on #93")]);
    // Without the flag (default bot login, already bare) the comment is
    // excluded, as it always was.
    assert_eq!(extract(&i, DEFAULT_BOT_LOGIN), "");
    // With the "app/"-prefixed spelling of the SAME identity, it is now also
    // excluded — the shell's asymmetric normalisation would have missed this.
    assert_eq!(extract(&i, "app/loom-fleet-dispatch"), "");
}
