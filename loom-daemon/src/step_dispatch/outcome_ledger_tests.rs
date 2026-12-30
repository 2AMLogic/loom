//! #11900: the step-outcome ledger. One test per outcome class's effect,
//! plus the outcome line, the post-state classifier and the repeat cap.

use super::*;
use chrono::TimeZone;

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 14, 12, 0, 0).unwrap()
}

fn mins(m: i64) -> chrono::Duration {
    chrono::Duration::minutes(m)
}

fn out(class: OutcomeClass, reason: &str) -> StepOutcome {
    StepOutcome::new(class, reason)
}

const SLOW: Duration = Duration::from_secs(600);

// ---------------------------------------------------------------- the line

#[test]
fn the_last_outcome_line_for_this_role_and_target_wins() {
    let output = "\
LOOM_STEP_OUTCOME role=judge target=5 class=noop reason=ci_pending
noise
LOOM_STEP_OUTCOME role=judge target=6 class=verdict reason=approved
LOOM_STEP_OUTCOME role=builder target=5 class=verdict reason=pr_opened
  LOOM_STEP_OUTCOME role=judge target=5 class=refused reason=claimed
";
    assert_eq!(
        parse_outcome_line(output, StepRole::Judge, 5),
        Some(out(OutcomeClass::Refused, "claimed"))
    );
    assert_eq!(
        parse_outcome_line(output, StepRole::Builder, 5),
        Some(out(OutcomeClass::Verdict, "pr_opened"))
    );
    assert_eq!(parse_outcome_line(output, StepRole::Curator, 5), None);
    assert_eq!(
        parse_outcome_line(
            "LOOM_STEP_OUTCOME role=curator target=9 class=noop",
            StepRole::Curator,
            9
        ),
        Some(out(OutcomeClass::Noop, UNCLASSIFIED)),
        "a line without a reason is unclassified"
    );
    assert_eq!(
        parse_outcome_line(
            "LOOM_STEP_OUTCOME role=curator target=9 class=done reason=x",
            StepRole::Curator,
            9
        ),
        None,
        "an unknown class is not an outcome"
    );
}

#[test]
fn champion_lines_are_read_per_mode_and_folded_onto_the_classes() {
    let pr = "CHAMPION-STEP mode=pr item=30 outcome=head-moved";
    assert_eq!(
        parse_outcome_line(pr, StepRole::ChampionMerge, 30),
        Some(out(OutcomeClass::Refused, "head_moved"))
    );
    assert_eq!(parse_outcome_line(pr, StepRole::ChampionPromote, 30), None, "wrong mode");
    assert_eq!(parse_outcome_line(pr, StepRole::ChampionMerge, 31), None, "wrong item");
    let issue = "CHAMPION-STEP mode=issue item=8 outcome=blocked";
    assert_eq!(
        parse_outcome_line(issue, StepRole::ChampionPromote, 8),
        Some(out(OutcomeClass::Noop, "blocked"))
    );

    let table = [
        (true, "merged", OutcomeClass::Verdict),
        (true, "rejected", OutcomeClass::Verdict),
        (true, "held", OutcomeClass::Noop),
        (true, "requeued", OutcomeClass::Noop),
        (true, "head-moved", OutcomeClass::Refused),
        (true, "not-eligible", OutcomeClass::Refused),
        (true, "failed", OutcomeClass::Failed),
        // A `--pr` triage (#12499): each moves the PR to a stage or a hold.
        (true, "triaged", OutcomeClass::Verdict),
        (true, "triage-blocked", OutcomeClass::Verdict),
        (true, "triage-operator", OutcomeClass::Verdict),
        (false, "promoted", OutcomeClass::Verdict),
        (false, "revise", OutcomeClass::Verdict),
        (false, "operator", OutcomeClass::Verdict),
        (false, "closed", OutcomeClass::Verdict),
        (false, "blocked", OutcomeClass::Noop),
        (false, "not-eligible", OutcomeClass::Refused),
    ];
    for (on_pr, word, class) in table {
        assert_eq!(champion_outcome(on_pr, word).unwrap().class, class, "{word}");
    }
    assert_eq!(champion_outcome(false, "merged"), None, "not an --issue outcome");
    assert_eq!(champion_outcome(true, "deferred"), None, "never invented");
    assert_eq!(champion_outcome(false, "triaged"), None, "a PR triage is --pr only");
}

/// #14168: the shared framing-tolerant tokenizer — a JSON text event wraps
/// both line shapes, the prefix sits mid-line, and the wrapper's framing
/// (`"}`, a literal `\n` escape) glues onto the last value without riding
/// in it, identically to `step_spawn::capture`'s parser.
#[test]
fn a_json_wrapped_outcome_line_parses_like_a_bare_one() {
    let step_line = concat!(
        r#"{"type":"result","text":"LOOM_STEP_OUTCOME role=judge target=5 "#,
        r#"class=noop reason=ci-pending\n"}"#,
    );
    assert_eq!(
        parse_outcome_line(step_line, StepRole::Judge, 5),
        Some(out(OutcomeClass::Noop, "ci_pending"))
    );
    let champion_line = r#"{"text":"CHAMPION-STEP mode=pr item=30 outcome=head-moved"}"#;
    assert_eq!(
        parse_outcome_line(champion_line, StepRole::ChampionMerge, 30),
        Some(out(OutcomeClass::Refused, "head_moved"))
    );
}

#[test]
fn wrapped_champion_lines_extract_last_occurrence_and_head_without_prose_bleed() {
    let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let codex_backtick = format!("`CHAMPION-STEP mode=pr item=7 outcome=held head={head}`");
    let codex_json = format!(
        r#"{{"type":"item.completed","item":{{"id":"item_1","type":"agent_message","text":"Held PR #7 after checking CHAMPION-STEP (reason=wrong).\n\nCHAMPION-STEP mode=pr item=7 outcome=held head={head}"}}}}"#
    );
    let claude_json = format!(
        r#"{{"type":"assistant","message":{{"role":"assistant","stop_reason":"end_turn","content":[{{"type":"text","text":"Held PR #7 after checking CHAMPION-STEP (reason=wrong).\n\n`CHAMPION-STEP mode=pr item=7 outcome=held head={head}`\n"}}]}}}}"#
    );
    for (name, line) in [
        ("codex-backtick", codex_backtick.as_str()),
        ("codex-json", codex_json.as_str()),
        ("claude-json", claude_json.as_str()),
    ] {
        let (parsed, reason) = parse_champion_line(line, StepRole::ChampionMerge, 7).expect(name);
        assert_eq!(parsed.class, OutcomeClass::Noop, "{name}");
        assert_eq!(parsed.reason, "held", "{name}");
        assert_eq!(parsed.evaluated_head.as_deref(), Some(head), "{name}");
        assert_eq!(reason, None, "{name}");
    }
    let with_trailing_json_field = r#"{"type":"assistant","message":{"stop_reason":"end_turn","content":[{"type":"text","text":"Done.\n\nCHAMPION-STEP mode=pr item=7 outcome=requeued"}]},"note":"see reason=stale"}"#;
    let (parsed, reason) =
        parse_champion_line(with_trailing_json_field, StepRole::ChampionMerge, 7).unwrap();
    assert_eq!(parsed.reason, "requeued");
    assert_eq!(parsed.class, OutcomeClass::Noop);
    assert_eq!(parsed.champion_gate.as_deref(), Some("unspecified"));
    assert_eq!(reason, None);
}

#[test]
fn champion_reads_the_last_json_reply_and_ignores_tool_output() {
    let earlier = r#"{"type":"item.completed","item":{"type":"agent_message","text":"CHAMPION-STEP mode=pr item=7 outcome=held"}}"#;
    let tool = r#"{"type":"item.completed","item":{"type":"command_execution","aggregated_output":"CHAMPION-STEP mode=pr item=7 outcome=merged"}}"#;
    let final_reply =
        r#"{"type":"item.completed","item":{"type":"agent_message","text":"This run stopped."}}"#;
    let output = format!("{earlier}\n{tool}\n{final_reply}\n");
    assert_eq!(parse_champion_line(&output, StepRole::ChampionMerge, 7), None);
    assert_eq!(parse_champion_line(tool, StepRole::ChampionMerge, 7), None);
}

#[test]
fn champion_reply_survives_launcher_trailers_tool_output_and_single_result() {
    let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let held = format!("CHAMPION-STEP mode=pr item=7 outcome=held head={head}");
    let reply =
        format!(r#"{{"type":"item.completed","item":{{"type":"agent_message","text":"{held}"}}}}"#);
    let usage = "# LOOM_EGRESS_USAGE launch=x provider=claude account=none request_bytes=1 response_bytes=2 bad_marked=false bad_marked_at=0";
    let alias = r#"model alias "gemini-x" resolved to "gemini-x-001""#;
    for trailer in [usage, alias] {
        let output = format!("{reply}\n{trailer}\n");
        let (parsed, _) = parse_champion_line(&output, StepRole::ChampionMerge, 7).unwrap();
        assert_eq!(parsed.reason, "held", "{trailer}");
        assert_eq!(parsed.evaluated_head.as_deref(), Some(head), "{trailer}");
    }
    // An interrupted plain-text Codex run must not adopt a tool's output.
    let transcript = format!(
        "codex\nlooking\nexec\n/bin/bash -lc 'cat log' in /w\n succeeded in 1ms:\n{held}\n"
    );
    assert_eq!(parse_champion_line(&transcript, StepRole::ChampionMerge, 7), None);
    let finished = format!("{transcript}codex\n{held}\ntokens used\n1,234\n");
    assert!(parse_champion_line(&finished, StepRole::ChampionMerge, 7).is_some());
    // The single-result Claude JSON mode carries the only copy of the reply.
    let result = format!(
        r#"{{"type":"result","subtype":"success","is_error":false,"result":"Done.\n\n{held}"}}"#
    );
    let (parsed, _) = parse_champion_line(&result, StepRole::ChampionMerge, 7).unwrap();
    assert_eq!(parsed.reason, "held");
    let errored = result.replace(r#""is_error":false"#, r#""is_error":true"#);
    assert_eq!(parse_champion_line(&errored, StepRole::ChampionMerge, 7), None);
}

#[test]
fn legacy_codex_transcripts_distinguish_command_json_and_interleaved_token_counts() {
    let held = "CHAMPION-STEP mode=pr item=7 outcome=held";
    let quoted =
        serde_json::json!({"type":"item.completed","item":{"type":"agent_message","text":held}});
    let interrupted = format!("exec\ncat old-log\n succeeded in 1ms:\n{quoted}");
    let parse = |log: &str| parse_outcome_line(log, StepRole::ChampionMerge, 7);
    assert_eq!(parse(&interrupted), None);
    let reply = format!("{interrupted}\ncodex\ntokens used\nChecked.\n{held}\n2,502\n");
    assert_eq!(parse(&reply), Some(out(OutcomeClass::Noop, "held")));
    assert_eq!(parse(&format!("{reply}42\n")), None, "a later numeric reply is terminal");
}

#[test]
fn compatibility_text_requires_completion_in_the_same_dispatch() {
    let held = "CHAMPION-STEP mode=pr item=7 outcome=held";
    let start = "# LOOM_CLI_START runtime=codex transport=direct output_format=text";
    let success = "# LOOM_TERMINAL_RESULT v=2 provider=codex account=unknown category=SUCCESS exit_code=0 model=none";
    let header = "==== loom-daemon dispatch: t sweep_id=current item=7 ====\n";
    let later = "==== loom-daemon dispatch: t sweep_id=later item=7 ====\n";
    for (launch, trailer, expected) in [
        (start.to_owned(), success.to_owned(), Some(held)),
        (start.to_owned(), success.replace("exit_code=0", "exit_code=143"), None),
        (start.to_owned(), String::new(), None),
        (
            format!("{start} completion_id=current"),
            format!("{later}# LOOM_CODEX_TEXT_END current\n"),
            None,
        ),
        (
            format!("{start} completion_id=current"),
            format!("# LOOM_CODEX_TEXT_END old\n{success}"),
            None,
        ),
    ] {
        let text = format!("{header}{launch}\ncodex\n{held}\n{trailer}");
        assert_eq!(champion_dispatch_line(&text, "current").as_deref(), expected, "{text}");
    }
}

#[test]
fn an_incomplete_codex_stdout_capture_has_no_terminal_reply() {
    let held = "CHAMPION-STEP mode=pr item=7 outcome=held";
    let start = "# LOOM_CLI_START runtime=codex stdout_capture=current";
    let previous = format!("# LOOM_CODEX_STDOUT old\n{held}\n# LOOM_CODEX_STDOUT old");
    for log in [
        format!("{start}\n{previous}\n"),
        format!("{start}\n{previous}\n# LOOM_CODEX_STDOUT current\n{held}\n"),
    ] {
        assert_eq!(parse_outcome_line(&log, StepRole::ChampionMerge, 7), None);
    }
}

#[test]
fn codex_capture_cannot_borrow_a_repeated_opening_fence_from_a_later_dispatch() {
    let current = concat!(
        "==== loom-daemon dispatch: t sweep_id=current item=7 ====\n",
        "# LOOM_CLI_START runtime=codex stdout_capture=current\n",
        "\n# LOOM_CODEX_STDOUT_BEGIN current\n",
        "CHAMPION-STEP mode=pr item=7 outcome=held\n",
    );
    let later = concat!(
        "\n==== loom-daemon dispatch: t sweep_id=later item=7 ====\n",
        "# LOOM_CLI_START runtime=codex stdout_capture=later\n",
        "# LOOM_CODEX_STDOUT_BEGIN current\n",
        "CHAMPION-STEP mode=pr item=7 outcome=held\n",
        "\n# LOOM_CODEX_STDOUT_BEGIN later\n",
        "CHAMPION-STEP mode=pr item=7 outcome=merged\n",
        "\n# LOOM_CODEX_STDOUT_END later\n",
    );
    let text = format!("{current}{later}");
    assert_eq!(champion_dispatch_marker(&text, "current"), None);
    assert_eq!(
        champion_dispatch_marker(&text, "later").as_deref(),
        Some("CHAMPION-STEP mode=pr item=7 outcome=merged")
    );
}

#[test]
fn a_streamed_reply_requires_its_closing_fence_on_the_next_line() {
    let incomplete = concat!(
        "==== loom-daemon dispatch: t sweep_id=current item=7 ====\n",
        "# LOOM_CLI_START runtime=codex stdout_capture=current capture_lines=1\n",
        "\n# LOOM_CODEX_STDOUT_BEGIN current\n",
        "CHAMPION-STEP mode=pr item=7 outcome=held\n",
    );
    let quoted_legacy = incomplete.replace("LOOM_CODEX_STDOUT_BEGIN", "LOOM_CODEX_STDOUT")
        + "# LOOM_CODEX_STDOUT current\n";
    assert_eq!(champion_dispatch_marker(&quoted_legacy, "current"), None);
    let quoted_close = concat!(
        "==== loom-daemon dispatch: t sweep_id=later item=7 ====\n",
        "This earlier run reported:\nCHAMPION-STEP mode=pr item=7 outcome=merged\n",
        "# LOOM_CODEX_STDOUT_END current\n",
    );
    assert_eq!(
        champion_dispatch_marker(&format!("{incomplete}{quoted_close}"), "current"),
        None
    );
}

// ---------------------------------------------------------- the post-state

#[test]
fn the_forge_post_state_decides_and_the_line_only_chooses() {
    let verdict = out(OutcomeClass::Verdict, "approved");
    let noop = out(OutcomeClass::Noop, "ci_pending");
    let moved = PostState {
        moved: true,
        ..PostState::default()
    };
    let held = PostState {
        claim_held: true,
        ..PostState::default()
    };
    let closed = PostState {
        closed: true,
        ..PostState::default()
    };
    let unchanged = PostState::default();

    assert_eq!(classify(Some(&verdict), Some(moved)), verdict);
    assert_eq!(
        classify(Some(&verdict), Some(unchanged)),
        out(OutcomeClass::Failed, UNCLASSIFIED),
        "a verdict the forge does not show is failed"
    );
    assert_eq!(classify(Some(&noop), Some(unchanged)), noop);
    assert_eq!(classify(None, Some(unchanged)), out(OutcomeClass::Failed, UNCLASSIFIED));
    assert_eq!(
        classify(Some(&verdict), Some(held)).class,
        OutcomeClass::Failed,
        "claim left held"
    );
    assert_eq!(classify(None, Some(closed)), out(OutcomeClass::Verdict, "closed"));
    assert_eq!(classify(None, Some(moved)), out(OutcomeClass::Verdict, UNCLASSIFIED));
    assert_eq!(
        classify(Some(&noop), None),
        out(OutcomeClass::Failed, PROBE_FAILED),
        "a failed forge read never trusts the line"
    );
    assert_eq!(classify(Some(&verdict), None).class, OutcomeClass::Failed);
}

/// #12541: a Champion `not-eligible` wrote nothing, so a PR that already
/// carries a label Champion moves PRs to (a stale draw on a PR in review)
/// stays a state refusal, which arms the repeat-refusal cooldown, instead of
/// a verdict that reset the pair and armed nothing.
#[test]
fn a_champion_not_eligible_is_never_upgraded_by_the_post_state() {
    let line = champion_outcome(true, "not-eligible").unwrap();
    assert_eq!(line, out(OutcomeClass::Refused, "not_eligible"));
    let moved = PostState {
        moved: true,
        ..PostState::default()
    };
    assert_eq!(classify(Some(&line), Some(moved)), line);
    assert_eq!(classify(Some(&line), Some(PostState::default())), line);
    let closed = PostState {
        closed: true,
        ..PostState::default()
    };
    assert_eq!(
        classify(Some(&line), Some(closed)).class,
        OutcomeClass::Verdict,
        "a closed item is still landed"
    );
    // A triage that did move its PR is still a verdict.
    let triaged = champion_outcome(true, "triaged").unwrap();
    assert_eq!(classify(Some(&triaged), Some(moved)).class, OutcomeClass::Verdict);
}

// -------------------------------------------------------- class → effect

#[test]
fn each_class_maps_to_one_effect() {
    let cfg = LedgerConfig::default();
    let fast = Duration::from_secs(30);
    let cases = [
        (StepRole::Builder, out(OutcomeClass::Verdict, "closed"), SLOW, Effect::Landed),
        (StepRole::Curator, out(OutcomeClass::Verdict, "closed"), SLOW, Effect::Landed),
        (StepRole::Judge, out(OutcomeClass::Verdict, "closed"), SLOW, Effect::Advance),
        (StepRole::Judge, out(OutcomeClass::Verdict, "approved"), SLOW, Effect::Advance),
        (
            StepRole::Builder,
            out(OutcomeClass::Noop, "no_changes_needed"),
            SLOW,
            Effect::Cooldown(cfg.noop_cooldown),
        ),
        (
            StepRole::Curator,
            out(OutcomeClass::Refused, "pool_gate"),
            SLOW,
            Effect::Cooldown(cfg.refusal_cooldown),
        ),
        (
            StepRole::Judge,
            out(OutcomeClass::Refused, "claimed"),
            SLOW,
            Effect::Cooldown(cfg.refusal_cooldown),
        ),
        // #15972: a Judge step refused at spawn for CI still running at its
        // head takes the `ci_pending` no-op's cooldown.
        (
            StepRole::Judge,
            out(OutcomeClass::Refused, "ci_pending"),
            SLOW,
            Effect::Cooldown(cfg.refusal_cooldown),
        ),
        (StepRole::Judge, out(OutcomeClass::Refused, "claim_lost"), SLOW, Effect::Redraw),
        // #13966 / #16599: a launch the provider refused — exhausted, or
        // rate-limited past recovery — is uncharged however long it ran, and
        // is never a state refusal (which would feed the refusal streak).
        (
            StepRole::Builder,
            out(OutcomeClass::Refused, PROVIDER_EXHAUSTED),
            fast,
            Effect::Uncharged,
        ),
        (
            StepRole::Builder,
            out(OutcomeClass::Refused, RATE_LIMITED),
            fast,
            Effect::Uncharged,
        ),
        (
            StepRole::Builder,
            out(OutcomeClass::Refused, RATE_LIMITED),
            SLOW,
            Effect::Uncharged,
        ),
        (
            StepRole::Builder,
            out(OutcomeClass::Refused, "open_pr"),
            SLOW,
            Effect::Reclassify,
        ),
        (
            StepRole::Builder,
            out(OutcomeClass::Failed, "crashed"),
            fast,
            Effect::FastFailLadder,
        ),
        (StepRole::Builder, out(OutcomeClass::Failed, "crashed"), SLOW, Effect::Failed),
        (
            StepRole::ChampionMerge,
            out(OutcomeClass::Noop, "held"),
            SLOW,
            Effect::ForgeLadder,
        ),
        (
            StepRole::ChampionMerge,
            out(OutcomeClass::Verdict, "held"),
            SLOW,
            Effect::ForgeLadder,
        ),
        (
            StepRole::ChampionPromote,
            out(OutcomeClass::Noop, "blocked"),
            SLOW,
            Effect::ForgeLadder,
        ),
        (
            StepRole::ChampionMerge,
            out(OutcomeClass::Noop, "requeued"),
            SLOW,
            Effect::Cooldown(cfg.noop_cooldown),
        ),
        (
            StepRole::ChampionMerge,
            out(OutcomeClass::Verdict, "merged"),
            SLOW,
            Effect::Advance,
        ),
        (
            StepRole::Judge,
            out(OutcomeClass::Failed, "crashed"),
            fast,
            Effect::FastFailWindow,
        ),
        (
            StepRole::ChampionMerge,
            out(OutcomeClass::Failed, "failed"),
            fast,
            Effect::FastFailWindow,
        ),
        // #11969: only Builder charges the issue ladder.
        (
            StepRole::Curator,
            out(OutcomeClass::Failed, "crashed"),
            fast,
            Effect::FastFailWindow,
        ),
        (
            StepRole::ChampionPromote,
            out(OutcomeClass::Failed, "crashed"),
            fast,
            Effect::FastFailWindow,
        ),
        (StepRole::Curator, out(OutcomeClass::Failed, "crashed"), SLOW, Effect::Failed),
    ];
    for (step, outcome, ran_for, want) in cases {
        assert_eq!(effect_of(step, &outcome, ran_for, &cfg), want, "{step} {outcome:?}");
    }
}

// ------------------------------------------------------------- the ledger

#[test]
fn landed_reclassifies_and_blocks_the_builder_step_for_24h() {
    let mut l = OutcomeLedger::default();
    let now = t0();
    l.record(7, StepRole::Curator, &out(OutcomeClass::Noop, "nothing_to_add"), SLOW, now);
    assert!(l.cooling_until(7, StepRole::Curator, now).is_some());

    let rec =
        l.record(7, StepRole::Curator, &out(OutcomeClass::Verdict, "closed"), SLOW, now + mins(1));
    assert_eq!(rec.effect, Effect::Landed);
    assert_eq!(rec.lifted, vec![StepRole::Curator], "the verdict lifts the noop cooldown");
    let until = l
        .cooling_until(7, StepRole::Builder, now + mins(1))
        .unwrap();
    assert_eq!(until, now + mins(1) + chrono::Duration::hours(24));
    assert!(l.snapshot(now + chrono::Duration::hours(23)).is_cooling(
        7,
        StepRole::Builder,
        now + chrono::Duration::hours(23)
    ));
    assert!(!l
        .snapshot(now)
        .is_cooling(7, StepRole::Curator, now + mins(2)));
}

#[test]
fn a_verdict_clears_the_items_history_and_cooldowns() {
    let mut l = OutcomeLedger::default();
    let now = t0();
    l.record(4, StepRole::Judge, &out(OutcomeClass::Noop, "ci_pending"), SLOW, now);
    l.record(4, StepRole::Judge, &out(OutcomeClass::Failed, "crashed"), SLOW, now);
    l.record(5, StepRole::Judge, &out(OutcomeClass::Noop, "ci_pending"), SLOW, now);
    let rec = l.record(4, StepRole::Doctor, &out(OutcomeClass::Verdict, "pr_opened"), SLOW, now);
    assert_eq!(rec.effect, Effect::Advance);
    assert_eq!(rec.lifted, vec![StepRole::Judge]);
    assert!(l.cooling_until(4, StepRole::Judge, now).is_none());
    assert!(l.cooling_until(5, StepRole::Judge, now).is_some(), "another item is untouched");
}

/// #12042: a Judge step that stood down for pending CI cools down for the
/// short refusal window, not the no-op hour, so a PR whose CI concludes in
/// minutes gets its Judge back in minutes.
/// #13500: the Judge spells the reason `ci-pending` on its line; the parser
/// folds it to `ci_pending`, so it is an external wait (the short window,
/// not a run) however the role spells it.
#[test]
fn a_hyphenated_ci_pending_line_parses_to_the_external_wait_token() {
    let parsed = parse_outcome_line(
        "LOOM_STEP_OUTCOME role=judge target=5 class=noop reason=ci-pending",
        StepRole::Judge,
        5,
    )
    .unwrap();
    assert_eq!(parsed, out(OutcomeClass::Noop, "ci_pending"));
    assert!(!counts_as_run(&parsed));
    assert!(EXTERNAL_WAIT_NOOPS.contains(&parsed.reason.as_str()));
}

#[test]
fn a_ci_pending_noop_takes_the_short_window() {
    let cfg = LedgerConfig::default();
    let noop = out(OutcomeClass::Noop, "ci_pending");
    assert_eq!(
        effect_of(StepRole::Judge, &noop, SLOW, &cfg),
        Effect::Cooldown(cfg.refusal_cooldown)
    );
    assert!(cfg.refusal_cooldown < cfg.noop_cooldown);
    let mut l = OutcomeLedger::default();
    let now = t0();
    let rec = l.record(9, StepRole::Judge, &noop, SLOW, now);
    assert_eq!(rec.cooling_until, Some(now + mins(10)));
    assert!(!l
        .snapshot(now)
        .is_cooling(9, StepRole::Judge, now + mins(11)));
    // Every other no-op keeps the hour.
    let rec =
        l.record(9, StepRole::Builder, &out(OutcomeClass::Noop, "no_changes_needed"), SLOW, now);
    assert_eq!(rec.cooling_until, Some(now + chrono::Duration::hours(1)));
}

/// #16588: a Champion merge stop that names `reason=broker_unavailable` — on
/// either stop word — parses to that typed token: a no-write stop (kept with
/// no post-state to read), an external wait (the short window, never a
/// repeat-cap run, never the no-op hour), and a spawn refused for it cools
/// the pair the same way. Any other `reason=` on the same word is untouched.
#[test]
fn a_broker_unavailable_stop_is_typed_uncharged_and_short_cooled() {
    let cfg = LedgerConfig::default();
    let typed = out(OutcomeClass::Noop, BROKER_UNAVAILABLE);
    for word in ["requeued", "skipped"] {
        let line = format!("CHAMPION-STEP mode=pr item=7 outcome={word} reason=broker_unavailable");
        let parsed = parse_outcome_line(&line, StepRole::ChampionMerge, 7).unwrap();
        assert_eq!(parsed, typed, "{word}");
        assert_eq!(classify(Some(&parsed), None), typed, "{word}");
        assert_eq!(classify(Some(&parsed), Some(PostState::default())), typed, "{word}");
    }
    let other = parse_outcome_line(
        "CHAMPION-STEP mode=pr item=7 outcome=requeued reason=merge_rc7",
        StepRole::ChampionMerge,
        7,
    )
    .unwrap();
    assert_eq!(other.class, OutcomeClass::Noop);
    assert_eq!(other.reason, "requeued");
    assert_eq!(other.champion_gate.as_deref(), Some("merge_rc7"));
    assert_eq!(
        effect_of(StepRole::ChampionMerge, &typed, SLOW, &cfg),
        Effect::Cooldown(cfg.refusal_cooldown)
    );
    assert!(!counts_as_run(&typed));
    let spawn_refused = out(OutcomeClass::Refused, BROKER_UNAVAILABLE);
    assert_eq!(
        effect_of(StepRole::ChampionMerge, &spawn_refused, Duration::ZERO, &cfg),
        Effect::Cooldown(cfg.refusal_cooldown)
    );
    assert_eq!(
        crate::step_dispatch::step_end::ledger_reason(BROKER_UNAVAILABLE),
        Some(BROKER_UNAVAILABLE)
    );
}

/// #17691: a merge step stopped by a base conflict waits for Doctor: the short
/// window, and no run toward the repeat cap.
#[test]
fn a_base_conflict_is_an_uncharged_short_wait() {
    let cfg = LedgerConfig::default();
    let conflict = out(OutcomeClass::Noop, BASE_CONFLICT);
    assert_eq!(classify(Some(&conflict), Some(PostState::default())), conflict);
    assert_eq!(
        effect_of(StepRole::ChampionMerge, &conflict, SLOW, &cfg),
        Effect::Cooldown(cfg.refusal_cooldown)
    );
    assert!(!counts_as_run(&conflict));
}

/// #16710: a protected merge met in a private seat is the same placement
/// miss: typed on either stop word, uncharged, cooled for the short window
/// only, and cooled the same way when the spawn itself was refused. A first
/// encounter also leaves the hold that carries the placement, so the moved
/// post-state advances the item to its next step at once.
#[test]
fn a_host_checkout_required_stop_is_typed_uncharged_and_short_cooled() {
    let cfg = LedgerConfig::default();
    let typed = out(OutcomeClass::Noop, HOST_CHECKOUT_REQUIRED);
    for word in ["requeued", "skipped"] {
        let line =
            format!("CHAMPION-STEP mode=pr item=7 outcome={word} reason=host_checkout_required");
        let parsed = parse_outcome_line(&line, StepRole::ChampionMerge, 7).unwrap();
        assert_eq!(parsed, typed, "{word}");
        assert_eq!(classify(Some(&parsed), None), typed, "{word}");
        assert_eq!(classify(Some(&parsed), Some(PostState::default())), typed, "{word}");
        let held = PostState {
            moved: true,
            ..PostState::default()
        };
        let first = classify(Some(&parsed), Some(held));
        assert_eq!(first.class, OutcomeClass::Verdict, "{word}");
        assert_eq!(effect_of(StepRole::ChampionMerge, &first, SLOW, &cfg), Effect::Advance);
    }
    // A stop that merged or held is that outcome, whatever reason it names.
    let held = parse_outcome_line(
        "CHAMPION-STEP mode=pr item=7 outcome=held reason=host_checkout_required",
        StepRole::ChampionMerge,
        7,
    )
    .unwrap();
    assert_eq!(held.reason, "held");
    for class in [OutcomeClass::Noop, OutcomeClass::Refused] {
        assert_eq!(
            effect_of(StepRole::ChampionMerge, &out(class, HOST_CHECKOUT_REQUIRED), SLOW, &cfg),
            Effect::Cooldown(cfg.refusal_cooldown)
        );
    }
    assert!(!counts_as_run(&typed));
    assert_eq!(
        crate::step_dispatch::step_end::ledger_reason(HOST_CHECKOUT_REQUIRED),
        Some(HOST_CHECKOUT_REQUIRED)
    );
    assert_eq!(
        crate::step_dispatch::tick::disposition_of(HOST_CHECKOUT_REQUIRED),
        crate::step_dispatch::tick::disposition_of(BROKER_UNAVAILABLE)
    );
}

#[test]
fn noop_cools_the_item_step_for_the_noop_window() {
    let mut l = OutcomeLedger::default();
    let now = t0();
    let rec =
        l.record(9, StepRole::Builder, &out(OutcomeClass::Noop, "no_changes_needed"), SLOW, now);
    assert_eq!(rec.cooling_until, Some(now + chrono::Duration::hours(1)));
    assert!(l.cooling_until(9, StepRole::Judge, now).is_none(), "per (item, step)");
    assert_eq!(l.cooling_cause(9, StepRole::Builder, now), Some(CooldownCause::Noop));
}

/// A `pool_gate` or `claimed` refusal is in the draw's query the moment it
/// is recorded, so the very next tick does not redraw the step; so is a
/// Judge step's `ci_pending` spawn refusal (#15972); a state refusal arms
/// nothing.
#[test]
fn a_pool_or_claim_refusal_cools_before_the_next_tick_and_a_state_refusal_does_not() {
    let mut l = OutcomeLedger::default();
    let now = t0();
    for (item, reason) in [(1, "pool_gate"), (2, "claimed"), (4, "ci_pending")] {
        let rec = l.record(item, StepRole::Curator, &out(OutcomeClass::Refused, reason), SLOW, now);
        assert_eq!(rec.effect, Effect::Cooldown(DEFAULT_REFUSAL_COOLDOWN));
        let next_tick = now + chrono::Duration::seconds(30);
        assert!(
            l.snapshot(next_tick)
                .is_cooling(item, StepRole::Curator, next_tick),
            "{reason}"
        );
        assert_eq!(l.cooling_cause(item, StepRole::Curator, now), Some(CooldownCause::Refused));
        let after = now + mins(11);
        assert!(!l.snapshot(now).is_cooling(item, StepRole::Curator, after), "short");
    }
    let rec = l.record(3, StepRole::Builder, &out(OutcomeClass::Refused, "open_pr"), SLOW, now);
    assert_eq!(rec.effect, Effect::Reclassify);
    assert_eq!(rec.cooling_until, None);
}

#[test]
fn claim_lost_redraws_and_is_counted_but_is_not_a_run() {
    let mut l = OutcomeLedger::default();
    let now = t0();
    for k in 0..5 {
        let rec =
            l.record(6, StepRole::Judge, &out(OutcomeClass::Refused, "claim_lost"), SLOW, now);
        assert_eq!(rec.effect, Effect::Redraw);
        assert_ne!(
            l.cooling_cause(6, StepRole::Judge, now),
            Some(CooldownCause::RepeatCap),
            "lost claim {k} is not a run"
        );
    }
    assert_eq!(l.counters().claim_lost, 5);
    assert_eq!(l.counters().by_class[&OutcomeClass::Refused], 5);
    assert_eq!(l.counters().repeat_capped, 0);
}

/// #11969: one lost claim is a race and only redraws; a second in a row arms
/// the refusal cooldown (10 min, doubling, 24 h cap); a verdict or any other
/// outcome on the pair resets the streak.
#[test]
fn a_second_consecutive_claim_lost_arms_the_refusal_cooldown() {
    let mut l = OutcomeLedger::default();
    let now = t0();
    let lost = out(OutcomeClass::Refused, "claim_lost");
    let step = StepRole::Doctor;

    let first = l.record(80, step, &lost, SLOW, now);
    assert_eq!((first.effect, first.cooling_until), (Effect::Redraw, None), "a race is free");
    let mut lengths = Vec::new();
    for k in 1..12 {
        let at = now + chrono::Duration::days(k);
        let rec = l.record(80, step, &lost, SLOW, at);
        assert_eq!(rec.effect, Effect::Redraw, "still a redraw");
        lengths.push((rec.cooling_until.expect("cooling") - at).num_seconds());
    }
    assert_eq!(&lengths[..3], &[600, 1200, 2400], "10 min, doubling");
    assert_eq!(*lengths.last().unwrap(), 24 * 3600, "capped at 24 h");
    assert_eq!(
        l.cooling_cause(80, step, now + chrono::Duration::days(11)),
        Some(CooldownCause::Refused)
    );

    // Per (item, step): another step's lost claim is its own streak.
    assert_eq!(
        l.record(80, StepRole::Judge, &lost, SLOW, now)
            .cooling_until,
        None
    );

    // Another outcome in between resets it.
    l.record(81, step, &lost, SLOW, now);
    l.record(81, step, &out(OutcomeClass::Refused, "not_eligible"), SLOW, now);
    assert_eq!(l.record(81, step, &lost, SLOW, now).cooling_until, None);
    l.record(82, step, &lost, SLOW, now);
    l.record(82, step, &out(OutcomeClass::Failed, "crashed"), SLOW, now);
    assert_eq!(l.record(82, step, &lost, SLOW, now).cooling_until, None);

    // So does a verdict.
    l.record(83, step, &lost, SLOW, now);
    l.record(83, step, &out(OutcomeClass::Verdict, "fixed"), SLOW, now);
    assert_eq!(l.record(83, step, &lost, SLOW, now).cooling_until, None);
}

#[test]
fn a_fast_failure_goes_to_the_ladder_and_a_slow_one_is_only_counted() {
    let mut l = OutcomeLedger::default();
    let now = t0();
    let fast = l.record(
        2,
        StepRole::Builder,
        &out(OutcomeClass::Failed, "crashed"),
        Duration::from_secs(45),
        now,
    );
    assert_eq!(fast.effect, Effect::FastFailLadder);
    assert_eq!(fast.cooling_until, None, "the registry mirrors the ladder's window");
    let slow = l.record(3, StepRole::Builder, &out(OutcomeClass::Failed, "crashed"), SLOW, now);
    assert_eq!(slow.effect, Effect::Failed);
    assert_eq!(slow.cooling_until, None);
}

#[test]
fn champion_held_or_blocked_goes_to_the_forge_ladder() {
    let mut l = OutcomeLedger::default();
    let rec = l.record(30, StepRole::ChampionMerge, &out(OutcomeClass::Noop, "held"), SLOW, t0());
    assert_eq!(rec.effect, Effect::ForgeLadder);
}

/// #12513: the ladder's 1 h, 1 h, 1 h rungs put three held verdicts inside
/// 24 h; the repeat cap must not turn the third into a day.
#[test]
fn champion_held_runs_are_spaced_by_the_ladder_not_the_repeat_cap() {
    let mut l = OutcomeLedger::default();
    for h in 0..6 {
        let now = t0() + chrono::Duration::hours(h);
        let rec =
            l.record(30, StepRole::ChampionMerge, &out(OutcomeClass::Noop, "held"), SLOW, now);
        assert!(!rec.repeat_capped, "hour {h}");
        assert_eq!(rec.cooling_until, None, "hour {h}: the registry mirrors the ladder");
    }
}

/// Acceptance: no `(item, step)` runs more than 3 times in 24 h without a
/// state change. A daemon that redraws whenever the query allows, for two
/// days, with every run failing slowly.
#[test]
fn no_item_step_runs_more_than_three_times_in_24h_without_a_state_change() {
    let mut l = OutcomeLedger::default();
    let start = t0();
    let mut runs = Vec::new();
    for minute in (0..48 * 60).step_by(5) {
        let now = start + mins(minute);
        if l.snapshot(now).is_cooling(11, StepRole::Judge, now) {
            continue;
        }
        runs.push(now);
        l.record(11, StepRole::Judge, &out(OutcomeClass::Failed, "crashed"), SLOW, now);
    }
    assert!(runs.len() >= 4, "it does run again after the window: {}", runs.len());
    for (i, at) in runs.iter().enumerate() {
        let in_window = runs[i..]
            .iter()
            .take_while(|r| **r - *at < chrono::Duration::hours(24))
            .count();
        assert!(in_window <= 3, "{in_window} runs within 24 h of {at}");
    }
    assert!(l.counters().repeat_capped >= 1);
}

#[test]
fn the_repeat_cap_counts_noops_too_and_arms_until_the_oldest_leaves() {
    let mut l = OutcomeLedger::default();
    let now = t0();
    let noop = out(OutcomeClass::Noop, "already_judged");
    l.record(5, StepRole::Judge, &noop, SLOW, now);
    l.record(5, StepRole::Judge, &noop, SLOW, now + mins(61));
    let rec = l.record(5, StepRole::Judge, &noop, SLOW, now + mins(122));
    assert!(rec.repeat_capped);
    assert_eq!(rec.cooling_until, Some(now + chrono::Duration::hours(24)));
    assert_eq!(
        l.cooling_cause(5, StepRole::Judge, now + mins(122)),
        Some(CooldownCause::RepeatCap)
    );
}

/// #12251: the repeat cap survives a restart. A new ledger restored from the
/// old one's durable part caps on the third run exactly as the old one would
/// have; before #12251 a roll emptied the history and the cap never armed on
/// a fleet that rolls every few hours.
#[test]
fn the_repeat_cap_holds_across_a_restart() {
    let now = t0();
    let failed = out(OutcomeClass::Failed, "crashed");
    let mut before = OutcomeLedger::default();
    before.record(5, StepRole::Builder, &failed, SLOW, now);
    before.record(5, StepRole::Builder, &failed, SLOW, now + mins(30));
    let durable = before.persisted(now + mins(30));
    let json = serde_json::to_string(&durable).unwrap();

    let mut after = OutcomeLedger::default();
    let back: Vec<PersistedPair> = serde_json::from_str(&json).unwrap();
    after.restore(back, now + mins(60));
    let rec = after.record(5, StepRole::Builder, &failed, SLOW, now + mins(60));
    assert!(rec.repeat_capped, "the third run in 24 h caps, restart or not");
    assert_eq!(rec.cooling_until, Some(now + chrono::Duration::hours(24)));

    // Without the restore, the same run is the first one.
    let mut forgot = OutcomeLedger::default();
    assert!(
        !forgot
            .record(5, StepRole::Builder, &failed, SLOW, now + mins(60))
            .repeat_capped
    );
}

/// #12251: a window in force comes back with its cause; lapsed runs and
/// windows are not persisted and not restored.
#[test]
fn a_restored_ledger_keeps_live_windows_and_drops_lapsed_ones() {
    let now = t0();
    let mut l = OutcomeLedger::default();
    l.arm(7, StepRole::Builder, now + mins(90), CooldownCause::Landed, now);
    l.arm(8, StepRole::Judge, now + mins(5), CooldownCause::Noop, now);
    let durable = l.persisted(now + mins(10));
    assert_eq!(durable.len(), 1, "{durable:?}");
    assert_eq!(durable[0].cause, Some(CooldownCause::Landed));

    let mut after = OutcomeLedger::default();
    after.restore(durable.clone(), now + mins(10));
    assert_eq!(after.cooling_until(7, StepRole::Builder, now + mins(10)), Some(now + mins(90)));
    assert_eq!(
        after.cooling_cause(7, StepRole::Builder, now + mins(10)),
        Some(CooldownCause::Landed)
    );
    let mut late = OutcomeLedger::default();
    late.restore(durable, now + mins(91));
    assert!(late.snapshot(now + mins(91)).is_empty(), "lapsed on reload");
    assert!(late.persisted(now + mins(91)).is_empty());
}

/// #12513: a Champion ladder mirror is not restored; the forge marker is read
/// instead (a pre-#12513 one as due now), so the restart that upgrades a
/// host does not keep an old-ladder 24 h mirror armed.
#[test]
fn a_restored_ledger_drops_the_forge_ladder_mirror() {
    let now = t0();
    let mut l = OutcomeLedger::default();
    l.arm(
        3,
        StepRole::ChampionMerge,
        now + chrono::Duration::days(4),
        CooldownCause::ForgeLadder,
        now,
    );
    l.arm(7, StepRole::Builder, now + mins(90), CooldownCause::Landed, now);
    // #12516: a fallback for a marker that was never written is restored.
    l.arm(
        4,
        StepRole::ChampionMerge,
        now + mins(240),
        CooldownCause::ForgeLadderFallback,
        now,
    );
    let durable = l.persisted(now + mins(1));
    assert_eq!(durable.len(), 3, "{durable:?}");

    // #12524: the wire form is a plain ladder window plus `fallback`, so a
    // daemon that predates the fallback cause still parses the file.
    let json = serde_json::to_string(&durable).unwrap();
    assert!(!json.contains("forge_ladder_fallback"), "{json}");
    assert!(json.contains(r#""fallback":true"#), "{json}");
    let durable: Vec<PersistedPair> = serde_json::from_str(&json).unwrap();

    let mut after = OutcomeLedger::default();
    after.restore(durable, now + mins(1));
    assert_eq!(after.cooling_until(3, StepRole::ChampionMerge, now + mins(1)), None);
    assert_eq!(after.cooling_until(7, StepRole::Builder, now + mins(1)), Some(now + mins(90)));
    assert_eq!(
        after.cooling_cause(4, StepRole::ChampionMerge, now + mins(1)),
        Some(CooldownCause::ForgeLadderFallback)
    );
    assert_eq!(
        after.cooling_until(4, StepRole::ChampionMerge, now + mins(1)),
        Some(now + mins(240))
    );
}

/// #16798: the mirror this host keeps of a forge rung goes with the rung. A
/// PR whose rung was written against a head it has left is drawn, so
/// [`OutcomeLedger::snapshot_at_heads`] drops that one window; the
/// write-failure fallback, another PR's mirror and every other brake on the
/// pair stay.
#[test]
fn a_lifted_pr_drops_its_ladder_mirror_and_nothing_else() {
    let now = t0();
    let mut l = OutcomeLedger::default();
    let rung = super::super::reeval_ladder::Reeval {
        step: StepRole::ChampionMerge,
        rung: 4,
        next: now + mins(240),
        observation: None,
        head: Some("aaaaaaa".into()),
    };
    l.mirror_ladder(7943, &rung, now);
    l.mirror_ladder(7362, &rung, now);
    l.arm(
        9,
        StepRole::ChampionMerge,
        now + mins(60),
        CooldownCause::ForgeLadderFallback,
        now,
    );
    l.arm(9, StepRole::Judge, now + mins(45), CooldownCause::Noop, now);
    let plain = l.snapshot(now);
    assert_eq!(plain.len(), 4);
    assert_eq!(plain.cause(7943, StepRole::ChampionMerge), Some(CooldownCause::ForgeLadder));
    assert_eq!(
        l.snapshot_at_heads(now, &HashMap::new()),
        plain,
        "nothing lifted: the plain query"
    );

    let heads = HashMap::from([
        (7943, "bbbbbbb".into()),
        (9, "bbbbbbb".into()),
        (7362, "aaaaaaa".into()),
    ]);
    let q = l.snapshot_at_heads(now, &heads);
    assert_eq!(q.len(), 3);
    assert!(
        !q.is_cooling(7943, StepRole::ChampionMerge, now),
        "the lifted PR's mirror is gone"
    );
    assert!(
        q.is_cooling(7362, StepRole::ChampionMerge, now),
        "a PR still at its rung's head keeps its mirror"
    );
    assert!(
        q.is_cooling(9, StepRole::ChampionMerge, now),
        "a marker the forge never got stands for itself (#12516)"
    );
    assert!(q.is_cooling(9, StepRole::Judge, now), "another step's brake on the PR stays");
    assert_eq!(q.cause(9, StepRole::ChampionMerge), Some(CooldownCause::ForgeLadderFallback));
    assert_eq!(q.cause(9, StepRole::Judge), Some(CooldownCause::Noop));
}

#[test]
fn a_shorter_captain_hold_survives_a_mirror_lift_and_restart() {
    let now = t0();
    let step = StepRole::ChampionMerge;
    let rung = super::super::reeval_ladder::Reeval {
        step,
        rung: 4,
        next: now + mins(240),
        observation: None,
        head: Some("aaaaaaa".into()),
    };
    let heads = HashMap::from([(7, "bbbbbbb".into())]);
    for mirror_first in [true, false] {
        let mut ledger = OutcomeLedger::default();
        if mirror_first {
            ledger.mirror_ladder(7, &rung, now);
        }
        ledger.arm(7, step, now + mins(10), CooldownCause::CaptainHold, now);
        if !mirror_first {
            ledger.mirror_ladder(7, &rung, now);
        }
        let at = now + chrono::Duration::seconds(1);
        let active = ledger.snapshot_at_heads(at, &heads);
        assert_eq!(active.cause(7, step), Some(CooldownCause::CaptainHold));
        assert_eq!(active.until(7, step), Some(now + mins(10)));
        let mut restarted = OutcomeLedger::default();
        restarted.restore(ledger.persisted(at), at);
        assert_eq!(restarted.snapshot(at), active);
        assert!(!ledger.snapshot_at_heads(now + mins(11), &heads).is_cooling(
            7,
            step,
            now + mins(11)
        ));
    }
}

/// A window added with no cause ([`StepCooldowns::insert`]) that extends or
/// equals a ledger window replaces its cause with none, so the gate is never
/// reported under a stale reason (#16798); a shorter one changes nothing. The
/// forge ladder's own windows do name their cause (#17408,
/// `gather::Gathered::cooldowns`).
#[test]
fn a_window_of_unknown_cause_replaces_the_cause_it_extends() {
    let now = t0();
    let mut l = OutcomeLedger::default();
    l.arm(7943, StepRole::ChampionMerge, now + mins(60), CooldownCause::ForgeLadder, now);
    let mut q = l.snapshot(now);
    q.insert(7943, StepRole::ChampionMerge, now + mins(60));
    assert_eq!(q.cause(7943, StepRole::ChampionMerge), None, "an equal window of unknown cause");
    q.insert(7943, StepRole::ChampionMerge, now + mins(90));
    assert_eq!(q.cause(7943, StepRole::ChampionMerge), None);
    let mut r = l.snapshot(now);
    r.insert(7943, StepRole::ChampionMerge, now + mins(30));
    assert_eq!(r.cause(7943, StepRole::ChampionMerge), Some(CooldownCause::ForgeLadder));
    assert_eq!(r.until(7943, StepRole::ChampionMerge), Some(now + mins(60)));
}

/// #17408: the gate reported is the window whose end is reported, whichever
/// of them that is, and it is the same one after a restart. The arming step
/// belongs to the captain's hold and never leaks onto another gate.
#[test]
fn the_gate_is_the_window_that_ends_last_before_and_after_a_restart() {
    let now = t0();
    let at = now + mins(1);
    let step = StepRole::ChampionMerge;
    let armed_by = Some(Step::ChampionHoldReevaluate);
    for (captain, fast_fail, want) in [
        (180, 10, (180, CooldownCause::CaptainHold, armed_by)),
        (30, 120, (120, CooldownCause::FastFail, None)),
    ] {
        let mut ledger = OutcomeLedger::default();
        ledger.arm_captain(7, step, now + mins(captain), Some(1), armed_by, now);
        ledger.arm(7, step, now + mins(fast_fail), CooldownCause::FastFail, now);
        let file = serde_json::to_string(&ledger.persisted(at)).unwrap();
        let mut restarted = OutcomeLedger::default();
        restarted.restore(serde_json::from_str(&file).unwrap(), at);
        for ledger in [&ledger, &restarted] {
            let gate = ledger.snapshot(at).gate(7, step).unwrap();
            assert_eq!(
                (gate.until, gate.source, gate.arming_step),
                (now + mins(want.0), want.1, want.2)
            );
        }
    }
}

/// #17408: a persisted window with no cause holds until its end as before,
/// and says its cause is unknown instead of claiming the repeat cap. It goes
/// back to disk the way it came, so an older daemon still reads it.
#[test]
fn a_persisted_window_without_a_cause_is_reported_as_unknown() {
    let now = t0();
    let until = now + mins(60);
    let file = serde_json::json!([{"item": 9, "step": "judge", "until": until}]);
    let mut ledger = OutcomeLedger::default();
    ledger.restore(serde_json::from_value(file).unwrap(), now);
    let windows = ledger.snapshot(now);
    let gate = windows.gate(9, StepRole::Judge).unwrap();
    assert_eq!((gate.until, gate.source), (until, CooldownCause::Unknown));
    assert_eq!(gate.source.as_str(), "unknown");
    assert!(windows.is_cooling(9, StepRole::Judge, until - mins(1)));
    assert!(!windows.is_cooling(9, StepRole::Judge, until));

    let persisted = ledger.persisted(now);
    assert_eq!((persisted[0].until, persisted[0].cause), (Some(until), None));
    assert!(serde_json::to_value(&persisted).is_ok());
}

/// #17408: a hold whose arming step this build cannot read (a newer daemon's
/// file, rolled back) is still held, and one written before the field was is
/// too. Neither names a step.
#[test]
fn a_captain_hold_with_no_readable_arming_step_still_holds() {
    let now = t0();
    let until = now + mins(60);
    for arming_step in [None, Some("a_step_from_a_newer_daemon")] {
        let mut captain = serde_json::json!({"until": until, "revision": 5});
        if let Some(step) = arming_step {
            captain["arming_step"] = step.into();
        }
        let file = serde_json::json!([{"item": 9, "step": "champion_merge", "until": until,
                                       "cause": "captain_hold", "captain": captain}]);
        let mut ledger = OutcomeLedger::default();
        ledger.restore(serde_json::from_value(file).unwrap(), now);
        let gate = ledger.snapshot(now).gate(9, StepRole::ChampionMerge);
        assert_eq!(gate, Some(Gate::new(until, CooldownCause::CaptainHold)), "{arming_step:?}");
    }
}

#[test]
fn a_local_window_is_capped_at_24h_and_extend_only() {
    let mut l = OutcomeLedger::default();
    let now = t0();
    let week = now + chrono::Duration::days(7);
    let got = l.arm(1, StepRole::Doctor, week, CooldownCause::ForgeLadder, now);
    assert_eq!(got, now + chrono::Duration::hours(24));
    assert_eq!(MAX_SHORT_COOLDOWN, Duration::from_secs(24 * 3600));
    let got = l.arm(1, StepRole::Doctor, now + mins(5), CooldownCause::Refused, now);
    assert_eq!(got, now + chrono::Duration::hours(24), "never shortened");

    l.prune(now + chrono::Duration::hours(25));
    assert!(l.snapshot(now).is_empty(), "pruned once lapsed");
}

#[test]
fn the_query_merges_extend_only() {
    let mut q = StepCooldowns::default();
    let now = t0();
    q.insert(3, StepRole::ChampionPromote, now + mins(10));
    q.insert(3, StepRole::ChampionPromote, now + mins(5));
    assert_eq!(q.until(3, StepRole::ChampionPromote), Some(now + mins(10)));
    assert!(q.is_cooling(3, StepRole::ChampionPromote, now + mins(9)));
    assert!(!q.is_cooling(3, StepRole::ChampionPromote, now + mins(10)));
    assert!(!q.is_cooling(3, StepRole::Builder, now));
}

/// Only steps that worked the item count toward the cap: refusals and a
/// CI-queue wait never arm it, however many there are. (Each has its own
/// brake: the refusal cooldown, the repeated-refusal guard, the noop window.)
#[test]
fn refusals_and_ci_waits_are_not_runs() {
    let mut l = OutcomeLedger::default();
    let now = t0();
    for (i, (class, reason)) in [
        (OutcomeClass::Refused, "pool_gate"),
        (OutcomeClass::Refused, "claimed"),
        (OutcomeClass::Refused, "open_pr"),
        (OutcomeClass::Noop, "ci_pending"),
        // #15972: the same wait, caught at the spawn.
        (OutcomeClass::Refused, "ci_pending"),
    ]
    .into_iter()
    .enumerate()
    {
        assert!(!counts_as_run(&out(class, reason)), "{reason}");
        for k in 0..5 {
            let at = now + mins(i64::try_from(i * 100 + k * 61).unwrap());
            let rec = l.record(
                20 + u32::try_from(i).unwrap(),
                StepRole::Judge,
                &out(class, reason),
                SLOW,
                at,
            );
            assert!(!rec.repeat_capped, "{reason} #{k}");
        }
    }
    assert_eq!(l.counters().repeat_capped, 0);
    // Not a run, but not free either: the repeated identical state refusal
    // (item 22, `open_pr` x5) has its own brake.
    let last = now + mins(200 + 4 * 61);
    assert_eq!(l.cooling_cause(22, StepRole::Judge, last), Some(CooldownCause::Refused));
    assert!(counts_as_run(&out(OutcomeClass::Noop, "already_judged")));
    assert!(counts_as_run(&out(OutcomeClass::Failed, "crashed")));
}

/// A PR step's fast failures double a ledger-local window, capped at 24 h.
#[test]
fn a_pr_step_fast_failure_doubles_a_local_window_capped_at_24h() {
    let mut l = OutcomeLedger::default();
    let now = t0();
    let fail = out(OutcomeClass::Failed, "crashed");
    let quick = Duration::from_secs(20);
    let mut lengths = Vec::new();
    for k in 0..14 {
        let at = now + chrono::Duration::days(k);
        let rec = l.record(40, StepRole::Doctor, &fail, quick, at);
        assert_eq!(rec.effect, Effect::FastFailWindow);
        lengths.push((rec.cooling_until.unwrap() - at).num_seconds());
    }
    assert_eq!(&lengths[..3], &[60, 120, 240], "doubling from the #4485 base");
    assert!(lengths.iter().all(|s| *s <= 24 * 3600), "{lengths:?}");
    assert_eq!(l.cooling_cause(40, StepRole::Doctor, now), Some(CooldownCause::FastFail));
    l.record(
        40,
        StepRole::Doctor,
        &out(OutcomeClass::Verdict, "pr_opened"),
        SLOW,
        now + chrono::Duration::days(15),
    );
    let at = now + chrono::Duration::days(15);
    let rec = l.record(40, StepRole::Doctor, &fail, quick, at);
    assert_eq!(
        (rec.cooling_until.unwrap() - at).num_seconds(),
        60,
        "a verdict resets the streak"
    );
}

/// Judge re-review on #11962: a lasting classifier/role disagreement must not
/// loop. The first state refusal only reclassifies; a second identical one
/// arms the refusal cooldown, doubling to 24 h; a different reason, another
/// outcome or a verdict resets the streak.
#[test]
fn a_repeated_identical_state_refusal_arms_a_doubling_cooldown() {
    let mut l = OutcomeLedger::default();
    let now = t0();
    let refuse = |reason: &str| out(OutcomeClass::Refused, reason);
    let step = StepRole::ChampionMerge;

    let first = l.record(60, step, &refuse("not_eligible"), SLOW, now);
    assert_eq!(
        (first.effect, first.cooling_until),
        (Effect::Reclassify, None),
        "a stale listing costs nothing"
    );
    let mut lengths = Vec::new();
    for k in 1..12 {
        let at = now + chrono::Duration::days(k);
        let rec = l.record(60, step, &refuse("not_eligible"), SLOW, at);
        assert_eq!(rec.effect, Effect::Reclassify);
        lengths.push((rec.cooling_until.expect("cooling") - at).num_seconds());
    }
    assert_eq!(&lengths[..3], &[600, 1200, 2400], "10 min, doubling");
    assert!(lengths.iter().all(|s| *s <= 24 * 3600), "{lengths:?}");
    assert_eq!(*lengths.last().unwrap(), 24 * 3600, "capped at 24 h");
    assert_eq!(
        l.cooling_cause(60, step, now + chrono::Duration::days(11)),
        Some(CooldownCause::Refused)
    );

    // Two different reasons in turn: never two identical in a row.
    for (k, reason) in ["open_pr", "head_moved", "open_pr", "head_moved"]
        .into_iter()
        .enumerate()
    {
        let at = now + mins(i64::try_from(k).unwrap());
        assert_eq!(l.record(61, step, &refuse(reason), SLOW, at).cooling_until, None, "{reason}");
    }

    // Another outcome in between resets the streak.
    l.record(62, step, &refuse("not_eligible"), SLOW, now);
    l.record(62, step, &refuse("claim_lost"), SLOW, now);
    assert_eq!(
        l.record(62, step, &refuse("not_eligible"), SLOW, now)
            .cooling_until,
        None
    );

    // So does a verdict.
    l.record(63, step, &refuse("not_eligible"), SLOW, now);
    l.record(63, step, &out(OutcomeClass::Verdict, "rejected"), SLOW, now);
    assert_eq!(
        l.record(63, step, &refuse("not_eligible"), SLOW, now)
            .cooling_until,
        None
    );

    // The streak survives a prune between ticks.
    l.record(64, step, &refuse("not_eligible"), SLOW, now);
    l.prune(now + mins(5));
    assert!(l
        .record(64, step, &refuse("not_eligible"), SLOW, now + mins(5))
        .cooling_until
        .is_some());
}

/// #13057: a Builder that meets a deterministic `check-claim` refusal
/// (`MERGED_PR`, `TRIAGE`) ends with `class=refused reason=merged_pr|triage`.
/// The first reclassifies; the second identical one arms the refusal
/// cooldown, so the issue is not drawn again until it lapses. A different
/// reason in between resets the streak.
#[test]
fn a_repeated_merged_pr_or_triage_builder_refusal_arms_the_cooldown() {
    let mut l = OutcomeLedger::default();
    let now = t0();
    let refuse = |reason: &str| out(OutcomeClass::Refused, reason);
    for reason in ["merged_pr", "triage"] {
        let item = if reason == "merged_pr" { 70 } else { 71 };
        let first = l.record(item, StepRole::Builder, &refuse(reason), SLOW, now);
        assert_eq!((first.effect, first.cooling_until), (Effect::Reclassify, None), "{reason}");
        let at = now + mins(1);
        let second = l.record(item, StepRole::Builder, &refuse(reason), SLOW, at);
        assert_eq!(second.effect, Effect::Reclassify, "{reason}");
        let until = second
            .cooling_until
            .expect("second identical refusal cools");
        assert_eq!((until - at).num_seconds(), 600, "{reason}");
        assert!(
            l.snapshot(at)
                .is_cooling(item, StepRole::Builder, at + mins(9)),
            "{reason}"
        );
        assert!(
            !l.snapshot(at)
                .is_cooling(item, StepRole::Builder, at + mins(11)),
            "{reason}"
        );
        assert_eq!(l.cooling_cause(item, StepRole::Builder, at), Some(CooldownCause::Refused));
    }
    // A different reason in between resets the streak.
    l.record(72, StepRole::Builder, &refuse("merged_pr"), SLOW, now);
    l.record(72, StepRole::Builder, &refuse("open_pr"), SLOW, now);
    assert_eq!(
        l.record(72, StepRole::Builder, &refuse("merged_pr"), SLOW, now)
            .cooling_until,
        None
    );
}

/// #14032: a standing admission refusal (`runtime_rejected`,
/// `model_runtime_mismatch`, `admission_refused`) reaches the ledger through
/// `step_end::ledger_reason` as `admission` and rides the state-refusal
/// streak: the first only reclassifies, a repeat arms the refusal cooldown
/// doubling to 24 h, and a different reason, another outcome or a verdict
/// resets the streak.
#[test]
fn a_repeated_admission_refusal_arms_a_doubling_cooldown() {
    let mut l = OutcomeLedger::default();
    let now = t0();
    let refuse = |reason: &str| out(OutcomeClass::Refused, reason);
    let step = StepRole::Builder;
    for spawn in [
        "runtime_rejected",
        "model_runtime_mismatch",
        "admission_refused",
    ] {
        assert_eq!(
            crate::step_dispatch::step_end::ledger_reason(spawn),
            Some("admission"),
            "{spawn}"
        );
    }
    let admission = crate::step_dispatch::step_end::ledger_reason("runtime_rejected").unwrap();

    let first = l.record(80, step, &refuse(admission), SLOW, now);
    assert_eq!(
        (first.effect, first.cooling_until),
        (Effect::Reclassify, None),
        "the first refusal only reclassifies"
    );
    let mut lengths = Vec::new();
    for k in 1..12 {
        let at = now + chrono::Duration::days(k);
        // The diagnostic for a dirty private seat keeps the original
        // admission grouping and therefore the same mixed-refusal backoff.
        let reason = if k % 2 == 1 { SEAT_DIRTY } else { admission };
        let rec = l.record(80, step, &refuse(reason), SLOW, at);
        assert_eq!(rec.effect, Effect::Reclassify);
        lengths.push((rec.cooling_until.expect("cooling") - at).num_seconds());
    }
    assert_eq!(&lengths[..3], &[600, 1200, 2400], "10 min, doubling");
    assert!(lengths.iter().all(|s| *s <= 24 * 3600), "{lengths:?}");
    assert_eq!(*lengths.last().unwrap(), 24 * 3600, "capped at 24 h");
    assert_eq!(
        l.cooling_cause(80, step, now + chrono::Duration::days(11)),
        Some(CooldownCause::Refused)
    );

    // A different reason in between resets the streak (`pool_gate` would
    // also clear it, but arms its own window, so a state refusal is the
    // clean probe).
    l.record(81, step, &refuse(admission), SLOW, now);
    l.record(81, step, &refuse("open_pr"), SLOW, now);
    assert_eq!(
        l.record(81, step, &refuse(admission), SLOW, now)
            .cooling_until,
        None
    );

    // So does any other outcome on the pair, a verdict included.
    l.record(82, step, &refuse(admission), SLOW, now);
    l.record(82, step, &out(OutcomeClass::Verdict, "rejected"), SLOW, now);
    assert_eq!(
        l.record(82, step, &refuse(admission), SLOW, now)
            .cooling_until,
        None
    );
}

/// #11909: the reaper prunes every tick. A prune just before each draw must
/// not drop a refusal streak whose cooldown reached the 24 h cap (the same
/// length as the prune window): the next identical refusal keeps the 24 h
/// cooldown instead of restarting at 10 min.
#[test]
fn a_prune_inside_the_refusal_loop_keeps_the_streak_capped() {
    let mut l = OutcomeLedger::default();
    let step = StepRole::ChampionMerge;
    let refuse = out(OutcomeClass::Refused, "not_eligible");
    let mut at = t0();
    let mut lengths = Vec::new();
    for _ in 0..16 {
        let rec = l.record(70, step, &refuse, SLOW, at);
        if let Some(until) = rec.cooling_until {
            lengths.push((until - at).num_seconds());
            // The next draw is just after the cooldown ends, with a reaper
            // prune in between.
            at = until + mins(1);
        } else {
            at += mins(1);
        }
        l.prune(at);
    }
    let capped: Vec<i64> = lengths
        .iter()
        .copied()
        .skip_while(|s| *s < 24 * 3600)
        .collect();
    assert!(capped.len() >= 4, "{lengths:?}");
    assert!(capped.iter().all(|s| *s == 24 * 3600), "the streak restarted: {lengths:?}");
    // A full window past the cooldown with no refusal: the streak is gone.
    l.prune(at + chrono::Duration::days(2));
    assert_eq!(
        l.record(70, step, &refuse, SLOW, at + chrono::Duration::days(2))
            .cooling_until,
        None
    );
}

/// #11969: a Curator or Champion-promote fast failure takes the ledger-local
/// window, never the issue ladder (whose release would restore `loom:issue`).
#[test]
fn a_non_builder_issue_step_fast_failure_takes_the_local_window() {
    let mut l = OutcomeLedger::default();
    let now = t0();
    let fail = out(OutcomeClass::Failed, "crashed");
    let quick = Duration::from_secs(20);
    for step in [StepRole::Curator, StepRole::ChampionPromote] {
        let lengths: Vec<i64> = (0..3)
            .map(|k| {
                let at = now + chrono::Duration::days(k);
                let rec = l.record(90, step, &fail, quick, at);
                assert_eq!(rec.effect, Effect::FastFailWindow, "{step}");
                (rec.cooling_until.unwrap() - at).num_seconds()
            })
            .collect();
        assert_eq!(lengths, [60, 120, 240], "{step}");
        assert_eq!(l.cooling_cause(90, step, now), Some(CooldownCause::FastFail));
    }
    let builder = l.record(91, StepRole::Builder, &fail, quick, now);
    assert_eq!((builder.effect, builder.cooling_until), (Effect::FastFailLadder, None));
}

/// Any other outcome on the pair resets the PR fast-fail streak, so the
/// window doubles only over consecutive fast failures.
#[test]
fn the_pr_fast_fail_streak_is_consecutive() {
    let mut l = OutcomeLedger::default();
    let now = t0();
    let quick = Duration::from_secs(20);
    let fail = out(OutcomeClass::Failed, "crashed");
    l.record(70, StepRole::Judge, &fail, quick, now);
    l.record(70, StepRole::Judge, &fail, quick, now + chrono::Duration::hours(2));
    l.record(
        70,
        StepRole::Judge,
        &out(OutcomeClass::Failed, "crashed"),
        SLOW,
        now + chrono::Duration::hours(4),
    );
    let at = now + chrono::Duration::hours(30);
    let rec = l.record(70, StepRole::Judge, &fail, quick, at);
    assert_eq!((rec.cooling_until.unwrap() - at).num_seconds(), 60, "back to the base");
}

/// #12524: a file written by #12519 (cause `forge_ladder_fallback`, no
/// `fallback` field) still restores as a fallback window.
#[test]
fn the_pre_12524_fallback_cause_still_restores() {
    let now = t0();
    let until = now + mins(240);
    let json = format!(
        r#"[{{"item":4,"step":"champion_merge","until":"{}","cause":"forge_ladder_fallback"}}]"#,
        until.to_rfc3339()
    );
    let pairs: Vec<PersistedPair> = serde_json::from_str(&json).unwrap();
    let mut l = OutcomeLedger::default();
    l.restore(pairs, now + mins(1));
    assert_eq!(
        l.cooling_cause(4, StepRole::ChampionMerge, now + mins(1)),
        Some(CooldownCause::ForgeLadderFallback)
    );
}

// ------------------------------------------------- the dispatch section

/// #14874: the section selector bounds a dispatch's own text by the next
/// dispatch header, matches the complete `sweep_id=` field, ignores a
/// transcript mention of one, and tells a headerless log from a log of other
/// dispatches.
#[test]
fn the_section_selector_bounds_a_dispatch_by_the_next_header() {
    use DispatchSection::{Absent, Headerless, Section};
    let log = "\
==== loom-daemon dispatch: t sweep_id=j-1 item=4 step=judge ====
first run: sweep_id=j-2 mentioned in transcript
LOOM_STEP_OUTCOME role=judge target=4 class=failed reason=crash
==== loom-daemon dispatch: t sweep_id=j-2 item=4 step=judge ====
LOOM_STEP_OUTCOME role=judge target=4 class=noop reason=ci_pending
==== loom-daemon dispatch: t sweep_id=j-21 item=4 step=judge ====
LOOM_STEP_OUTCOME role=judge target=4 class=verdict reason=reviewed
";
    assert_eq!(dispatch_section(log, "j-1"), Section("first run: sweep_id=j-2 mentioned in transcript\nLOOM_STEP_OUTCOME role=judge target=4 class=failed reason=crash\n"));
    assert_eq!(
        dispatch_section(log, "j-2"),
        Section("LOOM_STEP_OUTCOME role=judge target=4 class=noop reason=ci_pending\n")
    );
    // `j-2` is a prefix of `j-21`: each matches only its own header.
    assert_eq!(
        dispatch_section(log, "j-21"),
        Section("LOOM_STEP_OUTCOME role=judge target=4 class=verdict reason=reviewed\n")
    );
    assert_eq!(dispatch_section(log, "j-3"), Absent);
    assert_eq!(dispatch_section(log, "j"), Absent);
    // A log that never carried a header is launch-time text, not absence.
    let refusal = "Error: private workspace preparation refused: seat_dirty: dirty\n";
    assert_eq!(dispatch_section(refusal, "j-1"), Headerless(refusal));
    // A header must start its line; the marker indented or mid-line is
    // transcript, not a header.
    let indented = "  ==== loom-daemon dispatch: t sweep_id=j-1 ====\noutcome line\n";
    assert_eq!(dispatch_section(indented, "j-1"), Headerless(indented));
}

// ------------------------------------------------- #16601: the rate-limit retry

fn cooldown(resets_at: u64) -> crate::sweep_registry::step_spawn::ended::RateLimitCooldown {
    crate::sweep_registry::step_spawn::ended::RateLimitCooldown {
        key: "zai-1".to_string(),
        resets_at: Some(resets_at),
    }
}

/// A rate-limited end arms the pair's relaunch: the pair waits for the
/// refused key's own deadline — never a fixed delay — and nothing is charged
/// for it: no run, no fast-fail streak, no refusal streak.
#[test]
fn a_rate_limited_end_arms_the_relaunch_and_waits_for_the_key() {
    use crate::step_dispatch::rate_limit_retry::RelaunchPlan;
    let now = t0();
    let deadline = (now + mins(7)).timestamp();
    let mut ledger = OutcomeLedger::default();
    let refused = out(OutcomeClass::Refused, RATE_LIMITED);
    let rec = ledger.record(42, StepRole::Builder, &refused, SLOW, now);
    assert_eq!(rec.effect, Effect::Uncharged);
    assert_eq!(rec.cooling_until, None, "the outcome alone arms no window");
    assert_eq!(
        ledger.relaunch(42, StepRole::Builder, now),
        None,
        "no mark named a deadline, so there is nothing to wait for"
    );
    let until = ledger.arm_rate_limit_retry(
        42,
        StepRole::Builder,
        Some("claude"),
        &cooldown(u64::try_from(deadline).unwrap()),
        now,
    );
    assert_eq!(until, now + mins(7), "the window is the key's deadline");
    assert_eq!(
        ledger.cooling_cause(42, StepRole::Builder, now),
        Some(CooldownCause::RateLimitRetry)
    );
    assert!(ledger
        .snapshot(now + mins(6))
        .is_cooling(42, StepRole::Builder, now + mins(6)));
    assert!(!ledger
        .snapshot(now + mins(7))
        .is_cooling(42, StepRole::Builder, now + mins(7)));
    let relaunch = ledger
        .relaunch(42, StepRole::Builder, now)
        .expect("pending");
    assert_eq!(
        relaunch.plan(),
        RelaunchPlan::Pinned {
            runtime: "claude".into()
        }
    );
    assert_eq!(relaunch.until(now), now + mins(7));
    assert_eq!(relaunch.key, "zai-1");
    let durable = ledger.persisted(now);
    let [pair] = durable.as_slice() else {
        panic!("one pair: {durable:?}")
    };
    assert!(pair.runs.is_empty(), "no item-failure attempt is charged");
    assert_eq!(
        pair.cause,
        Some(CooldownCause::Refused),
        "an older daemon reads a plain refusal's window"
    );
}

/// Explicit abandonment clears the retry and a verdict clears the item's history.
#[test]
fn abandonment_or_a_verdict_ends_the_relaunch() {
    let now = t0();
    let deadline = u64::try_from((now + mins(7)).timestamp()).unwrap();
    let mut ledger = OutcomeLedger::default();
    ledger.arm_rate_limit_retry(42, StepRole::Builder, Some("claude"), &cooldown(deadline), now);
    assert!(ledger.clear_relaunch(42, StepRole::Builder), "abandoning a pending retry");
    assert!(!ledger.clear_relaunch(42, StepRole::Builder), "once");
    assert_eq!(ledger.relaunch(42, StepRole::Builder, now), None);
    // The window already in force stands: nothing may relaunch before the key.
    assert_eq!(ledger.cooling_until(42, StepRole::Builder, now), Some(now + mins(7)));

    ledger.arm_rate_limit_retry(42, StepRole::Builder, Some("claude"), &cooldown(deadline), now);
    let verdict = out(OutcomeClass::Verdict, "pr_opened");
    ledger.record(42, StepRole::Builder, &verdict, SLOW, now + mins(1));
    assert_eq!(
        ledger.relaunch(42, StepRole::Builder, now),
        None,
        "the item's completion ends it"
    );
}

/// Three consecutive rate limits on one runtime give it up: the relaunch is
/// then the walk's next eligible runtime, with the given-up one left out,
/// and a rate limit on the new runtime starts that runtime's own count.
#[test]
fn three_relaunches_on_one_runtime_move_the_retry_to_the_fallback_walk() {
    use crate::step_dispatch::rate_limit_retry::{RelaunchPlan, SAME_RUNTIME_RELAUNCHES};
    let now = t0();
    let mut ledger = OutcomeLedger::default();
    let deadline_after = |at: DateTime<Utc>| u64::try_from((at + mins(5)).timestamp()).unwrap();
    ledger.arm_rate_limit_retry(
        42,
        StepRole::Builder,
        Some("claude"),
        &cooldown(deadline_after(now)),
        now,
    );
    for i in 1..SAME_RUNTIME_RELAUNCHES {
        let again = now + mins(i64::from(i) * 10);
        let deadline = deadline_after(again);
        ledger.arm_rate_limit_retry(
            42,
            StepRole::Builder,
            Some("claude"),
            &cooldown(deadline),
            again,
        );
        assert_eq!(
            ledger
                .relaunch(42, StepRole::Builder, again)
                .map(|r| r.plan()),
            Some(RelaunchPlan::Pinned {
                runtime: "claude".into()
            }),
            "relaunch {i} is still on the runtime it ran on"
        );
    }
    let spent_at = now + mins(40);
    let deadline = u64::try_from((spent_at + mins(5)).timestamp()).unwrap();
    ledger.arm_rate_limit_retry(
        42,
        StepRole::Builder,
        Some("claude"),
        &cooldown(deadline),
        spent_at,
    );
    assert_eq!(
        ledger
            .relaunch(42, StepRole::Builder, spent_at)
            .map(|r| r.plan()),
        Some(RelaunchPlan::Fallback {
            excluded: vec!["claude".into()]
        })
    );
    // The fallback walk landed on codex, which the provider limited too.
    let moved_at = now + mins(60);
    let deadline = u64::try_from((moved_at + mins(5)).timestamp()).unwrap();
    ledger.arm_rate_limit_retry(
        42,
        StepRole::Builder,
        Some("codex"),
        &cooldown(deadline),
        moved_at,
    );
    assert_eq!(
        ledger
            .relaunch(42, StepRole::Builder, moved_at)
            .map(|r| r.plan()),
        Some(RelaunchPlan::Pinned {
            runtime: "codex".into()
        })
    );
}

#[test]
fn an_undated_repeat_waits_from_the_latest_rate_limit() {
    let mut ledger = OutcomeLedger::default();
    let cooldown = crate::sweep_registry::step_spawn::ended::RateLimitCooldown {
        key: "seat".into(),
        resets_at: None,
    };
    let now = t0();
    ledger.arm_rate_limit_retry(42, StepRole::Builder, Some("claude"), &cooldown, now);
    let later = now + mins(20);
    let until =
        ledger.arm_rate_limit_retry(42, StepRole::Builder, Some("claude"), &cooldown, later);
    assert_eq!(until, later + mins(10));
    assert_eq!(
        ledger
            .relaunch(42, StepRole::Builder, later)
            .unwrap()
            .armed_at,
        now
    );
}

/// The retry is durable with its window, and ends with its lifetime.
#[test]
fn the_relaunch_survives_a_restart_and_ends_with_its_lifetime() {
    use crate::step_dispatch::rate_limit_retry::RETRY_LIFETIME;
    let now = t0();
    let deadline = u64::try_from((now + mins(7)).timestamp()).unwrap();
    let mut ledger = OutcomeLedger::default();
    ledger.arm_rate_limit_retry(42, StepRole::Builder, Some("claude"), &cooldown(deadline), now);
    let mut restarted = OutcomeLedger::default();
    restarted.restore(ledger.persisted(now), now + mins(1));
    assert_eq!(
        restarted.relaunch(42, StepRole::Builder, now + mins(1)),
        ledger.relaunch(42, StepRole::Builder, now)
    );
    assert_eq!(
        restarted.cooling_cause(42, StepRole::Builder, now + mins(1)),
        Some(CooldownCause::RateLimitRetry),
        "the restored window is the retry's"
    );
    assert_eq!(
        restarted.cooling_until(42, StepRole::Builder, now + mins(1)),
        Some(now + mins(7))
    );
    let life = chrono::Duration::from_std(RETRY_LIFETIME).unwrap();
    assert_eq!(restarted.relaunch(42, StepRole::Builder, now + life), None, "outlived");
    restarted.prune(now + life);
    assert!(restarted.persisted(now + life).is_empty(), "and dropped");
}

/// An exhausted seat (1310) stays the provider-exhaustion path: uncharged,
/// with no relaunch and no window.
#[test]
fn an_exhausted_seat_schedules_no_relaunch() {
    let now = t0();
    let mut ledger = OutcomeLedger::default();
    let exhausted = out(OutcomeClass::Refused, PROVIDER_EXHAUSTED);
    let rec = ledger.record(42, StepRole::Builder, &exhausted, SLOW, now);
    assert_eq!(rec.effect, Effect::Uncharged);
    assert_eq!(ledger.relaunch(42, StepRole::Builder, now), None);
    assert_eq!(ledger.cooling_until(42, StepRole::Builder, now), None);
}
