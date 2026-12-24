//! Live proof for `signoz/guard-soak.sql` (#17569): the committed guard-soak
//! review, executed verbatim by `clickhouse local` in the same pinned image
//! the SigNoz trial's telemetry store runs, over the rows in
//! `fixtures/signoz_guard_soak/fixture.sql`. Requires Docker; never converts
//! missing Docker to a pass. The static half (vocabulary, parameters, span
//! names) is `signoz_trial_artifacts.rs`, which runs everywhere.
//!
//! The file reads two spans the destructive-command guards write and lays out
//! the #17242 switch-over gates beside the per-rule review. Its header names
//! the traps that return a plausible number instead of an error; the fixture
//! is built so each one fails loudly if the SQL stops handling it:
//!
//! - **Two "Rust decisions".** The false-deny gate is on the ENFORCED
//!   decision (`loom.guard.verdict`); agreement and the missed-catastrophic
//!   gate are on the EFFECTIVE one (enforced, else the log-mode `would`). The
//!   catastrophic fixture row with `verdict = allow` and `would = deny` must
//!   not be reported as missed, and a log-mode `would` must not appear among
//!   the false denies.
//! - **The join is execution AND command hash.** The same hash denied in
//!   another execution must not match.
//! - **Absence is not zero.** A bash deny with no shadow row, and a denied
//!   step with no `loom.sweep` close in the store, are counted apart from the
//!   figures they could have lowered; the failed share over no closed step is
//!   NULL.
//! - **Replayed delivery.** One shadow span is in the fixture twice,
//!   byte-identical, and every section must count it once.
//! - **Event order.** The bash hook records a deny before its EXIT trap runs
//!   the shadow, so a shadow row earlier than a deny cannot answer for it, and
//!   each shadow row answers for one deny at most.
//! - **Step outcomes.** Planned rolls and host interruptions are excluded
//!   from the failed share. A step that died unobserved counts as failed.
//! - **The window edge.** A deny at `until - 1 s` whose shadow row lands
//!   just past `until` is matched, not "no shadow row".
//! - **Every attribute is a string.** The negative control reads `eval_us`
//!   from `attributes_number` and observes the failure mode: 0 on every row,
//!   no error.
//! - **Three kinds of shadow row (#17568).** Unusual rows, the fixed-
//!   probability sample's members and deadline records share one span name.
//!   The review sections (1-5, 8, 10) must read only the unusual rows, so
//!   their figures are what they were before the sample existed although the
//!   fixture holds sampled clean allows and deadline records beside them;
//!   sections 6, 7 and 11 read only the members and keep two probabilities
//!   apart; and the population estimate is NULL, never 0, over no member.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common/clickhouse_local.rs"]
mod clickhouse_local;
#[path = "common/hub_image.rs"]
mod hub_image;

use std::collections::BTreeMap;

/// Same pin as `signoz_github_shadow_queries.rs` and the trial's telemetry store.
use clickhouse_local::{clickhouse_with, CLICKHOUSE_IMAGE};

const QUERIES: &str = include_str!("../../defaults/observability/signoz/guard-soak.sql");
const FIXTURE: &str = include_str!("fixtures/signoz_guard_soak/fixture.sql");

/// Two ISO weeks: 2026-12-07 and 2026-12-14, both Mondays.
const SINCE: &str = "2026-12-07 00:00:00";
const UNTIL: &str = "2026-12-21 00:00:00";

type Row = BTreeMap<String, serde_json::Value>;

fn clickhouse(script: &str, format: &str) -> String {
    clickhouse_with(
        script,
        &[
            format!("--param_since={SINCE}"),
            format!("--param_until={UNTIL}"),
            format!("--format={format}"),
        ],
    )
}

/// The committed statements. Line comments are stripped **before** the split
/// on `;` (no `;` or `--` occurs inside a string literal in the file).
fn statements(sql: &str) -> Vec<String> {
    let code = sql
        .lines()
        .map(|line| line.find("--").map_or(line, |at| &line[..at]))
        .collect::<Vec<_>>()
        .join("\n");
    code.split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

/// Every committed statement's rows, in file order, each preceded by a marker
/// row so the concatenated `JSONEachRow` output can be attributed.
fn sections() -> Vec<Vec<Row>> {
    let committed = statements(QUERIES);
    let mut script = String::from(FIXTURE);
    for (index, statement) in committed.iter().enumerate() {
        script.push_str(&format!("\nSELECT {index} AS loom_section_marker;\n{statement};\n"));
    }
    let mut sections: Vec<Vec<Row>> = Vec::new();
    for line in clickhouse(&script, "JSONEachRow").lines() {
        let row: Row = serde_json::from_str(line).expect("JSONEachRow line");
        if row.contains_key("loom_section_marker") {
            sections.push(Vec::new());
        } else {
            sections.last_mut().expect("marker first").push(row);
        }
    }
    assert_eq!(sections.len(), committed.len(), "every statement produced a section");
    sections
}

/// Runs one query over the fixture and returns its rows.
fn run(query: &str) -> Vec<Row> {
    clickhouse(&format!("{FIXTURE}\n{query};"), "JSONEachRow")
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("JSONEachRow line"))
        .collect()
}

/// Section `index` with exactly one committed fragment replaced. Panics if
/// the fragment is absent, so a counterfactual cannot quietly become a
/// no-op that "passes".
fn mutated(index: usize, from: &str, to: &str) -> String {
    let statement = &statements(QUERIES)[index];
    assert!(
        statement.contains(from),
        "mutation target {from:?} is no longer in section {index}; the committed query \
         changed and this counterfactual no longer tests what it claims"
    );
    statement.replacen(from, to, 1)
}

fn num(row: &Row, key: &str) -> f64 {
    let v = row
        .get(key)
        .unwrap_or_else(|| panic!("column {key} missing from {row:?}"));
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .unwrap_or_else(|| panic!("column {key} is not a number in {row:?}"))
}

fn text<'a>(row: &'a Row, key: &str) -> &'a str {
    row.get(key)
        .and_then(serde_json::Value::as_str)
        .unwrap_or_else(|| panic!("column {key} is not a string in {row:?}"))
}

fn strings<'a>(row: &'a Row, key: &str) -> Vec<&'a str> {
    row.get(key)
        .and_then(serde_json::Value::as_array)
        .unwrap_or_else(|| panic!("column {key} is not an array in {row:?}"))
        .iter()
        .map(|v| {
            v.as_str()
                .unwrap_or_else(|| panic!("{key} holds a non-string in {row:?}"))
        })
        .collect()
}

fn is_null(row: &Row, key: &str) -> bool {
    row.get(key).is_some_and(serde_json::Value::is_null)
}

/// The one row of `rows` whose column `key` reads `value`.
fn by<'a>(rows: &'a [Row], key: &str, value: &str) -> &'a Row {
    rows.iter()
        .find(|row| text(row, key) == value)
        .unwrap_or_else(|| panic!("no row with {key} = {value} in {rows:?}"))
}

/// The one row of `rows` matching both columns.
fn by2<'a>(rows: &'a [Row], k1: &str, v1: &str, k2: &str, v2: &str) -> &'a Row {
    rows.iter()
        .find(|row| text(row, k1) == v1 && text(row, k2) == v2)
        .unwrap_or_else(|| panic!("no row with {k1} = {v1}, {k2} = {v2} in {rows:?}"))
}

#[test]
#[ignore = "requires Docker: CI explicitly invokes this test with --ignored"]
fn committed_guard_soak_queries_lay_out_the_switch_over_gates_on_real_clickhouse() {
    if !hub_image::available(CLICKHOUSE_IMAGE) {
        return;
    }
    // The file runs verbatim, comments included, as the README says.
    clickhouse(&format!("{FIXTURE}\nSET readonly = 1;\n{QUERIES}"), "TSV");

    let s = sections();
    assert_eq!(s.len(), 12, "guard-soak.sql is documented as sections 0 through 11");

    // ---- 0. preflight: both spans arrived; the replayed shadow row is one ---
    let preflight = &s[0];
    let shadow = by(preflight, "span", "guard.shadow");
    assert_eq!(
        num(shadow, "rows"),
        30.0,
        "every kind of shadow row, S10 delivered twice and counted once: {shadow:?}"
    );
    assert_eq!(num(shadow, "executions"), 9.0);
    assert_eq!(num(shadow, "steps"), 7.0, "two unlabelled sessions carry no loom.sweep_id");
    assert_eq!(num(shadow, "repos"), 3.0);
    assert_eq!(num(shadow, "roles"), 2.0);
    let verdict = by(preflight, "span", "guard.verdict");
    assert_eq!(num(verdict, "rows"), 10.0);
    assert_eq!(num(verdict, "executions"), 5.0);
    assert_eq!(num(verdict, "steps"), 5.0);
    assert_eq!(num(verdict, "repos"), 2.0);
    let raw: Row = serde_json::from_str(
        clickhouse(
            &format!(
                "{FIXTURE}\nSELECT count() AS rows FROM signoz_traces.signoz_index_v3 \
                 WHERE name = 'guard.shadow' AND span_id = 'S10';"
            ),
            "JSONEachRow",
        )
        .trim(),
    )
    .unwrap();
    assert_eq!(
        num(&raw, "rows"),
        2.0,
        "the fixture must deliver S10 twice for the above to prove anything"
    );

    // ---- 1. agreement on the EFFECTIVE decision ----------------------------
    // The eight sampled clean allows and the two deadline records are not
    // here: every figure below is what it was before the sample existed.
    let matrix = &s[1];
    assert_eq!(matrix.len(), 7, "{matrix:?}");
    let expected: [(&str, &str, &str, f64, f64, f64); 7] = [
        ("allow", "allow", "agree", 4.0, 4.0, 0.0),
        ("allow", "ask", "Rust would act, bash allowed", 2.0, 2.0, 0.0),
        ("allow", "deny", "Rust would act, bash allowed", 5.0, 5.0, 1.0),
        ("ask", "allow", "bash acted, Rust allowed", 2.0, 2.0, 0.0),
        ("deny", "allow", "bash acted, Rust allowed", 1.0, 1.0, 0.0),
        ("deny", "ask", "both acted, differently", 1.0, 1.0, 0.0),
        ("deny", "deny", "agree", 5.0, 5.0, 0.0),
    ];
    for (bash, effective, agreement, calls, hashes, mismatches) in expected {
        let row = by2(matrix, "bash_verdict", bash, "rust_effective", effective);
        assert_eq!(text(row, "agreement"), agreement, "{row:?}");
        assert_eq!(num(row, "calls"), calls, "{row:?}");
        assert_eq!(num(row, "hashes"), hashes, "{row:?}");
        assert_eq!(
            num(row, "agree_flag_mismatches"),
            mismatches,
            "the planted S21 (would=deny, agree=true) must be the one visible mismatch: {row:?}"
        );
    }
    let total: f64 = matrix.iter().map(|row| num(row, "calls")).sum();
    assert_eq!(total, 20.0, "the matrix covers every shadow row in the window");

    // ---- 2. false denies on the ENFORCED decision --------------------------
    let false_denies = &s[2];
    let listed: Vec<(&str, &str, &str, f64)> = false_denies
        .iter()
        .map(|r| {
            (
                text(r, "rust_rule"),
                text(r, "rust_enforced"),
                text(r, "command_sha"),
                num(r, "calls"),
            )
        })
        .collect();
    assert_eq!(
        listed,
        [
            ("catastrophic:force-push-default-implicit", "ask", "c00000000011", 1.0),
            ("catastrophic:gh-repo-delete", "deny", "c00000000018", 1.0),
            ("catastrophic:rm-root", "deny", "c00000000010", 1.0),
        ],
        "exactly the three T5 rows where Rust enforces and bash allowed; the replayed \
         c00000000010 counts once, and no log-mode `would` row may be here: {false_denies:?}"
    );
    assert!(false_denies
        .iter()
        .all(|r| text(r, "repo") == "org/three" && num(r, "steps") == 1.0));

    // ---- 3. what promotion would add ---------------------------------------
    let promotion = &s[3];
    let listed: Vec<(&str, &str, &str, f64, f64)> = promotion
        .iter()
        .map(|r| {
            (
                text(r, "rust_rule"),
                text(r, "would"),
                text(r, "command_sha"),
                num(r, "calls"),
                num(r, "steps"),
            )
        })
        .collect();
    assert_eq!(
        listed,
        [
            ("catastrophic:fork-bomb", "deny", "c00000000021", 1.0, 0.0),
            ("rm-protected-path", "deny", "c00000000012", 1.0, 1.0),
            ("rm-protected-path", "deny", "c00000000013", 1.0, 1.0),
            ("rm-protected-path", "ask", "c00000000014", 1.0, 1.0),
        ],
        "{promotion:?}"
    );

    // ---- 4. missed catastrophic commands, counts ---------------------------
    let counts = &s[4];
    assert_eq!(counts.len(), 1, "{counts:?}");
    assert_eq!(num(&counts[0], "catastrophic_denies"), 5.0, "{counts:?}");
    assert_eq!(
        num(&counts[0], "rust_denied"),
        2.0,
        "V1 (a log-mode `would` deny) and V10 (shadow row past `until`, inside the grace) \
         both match: {counts:?}"
    );
    assert_eq!(
        num(&counts[0], "rust_disagreed"),
        2.0,
        "V2 (Rust allowed) and V4 (Rust asked): {counts:?}"
    );
    assert_eq!(num(&counts[0], "no_shadow_row"), 1.0, "V3: {counts:?}");
    assert_eq!(num(&counts[0], "ambiguous_denies"), 0.0, "no retries here: {counts:?}");

    // ---- 5. missed catastrophic commands, rows -----------------------------
    let missed = &s[5];
    let listed: Vec<(&str, &str, &str)> = missed
        .iter()
        .map(|r| (text(r, "command_sha"), text(r, "outcome"), text(r, "rust_rule")))
        .collect();
    assert_eq!(
        listed,
        [
            ("c00000000002", "Rust allowed", ""),
            ("c00000000003", "no shadow row", ""),
            ("c00000000004", "Rust asked", "catastrophic:force-push-default-implicit"),
        ],
        "V1 and V10 are matched and absent; V3 stays unmatched although T7 denied its hash: \
         {missed:?}"
    );
    assert_eq!(text(&missed[0], "bash_rule"), "catastrophic:rm:h222222222222");
    assert_eq!(text(&missed[0], "sweep_id"), "step-builder-101-1");

    // ---- 6. latency over the sample members, one row per p ------------------
    let latency = &s[6];
    assert_eq!(latency.len(), 2, "two probabilities were in force: {latency:?}");
    let early = by(latency, "sample_p", "0.02");
    assert_eq!(num(early, "members"), 4.0, "C6..C8 and S17: {early:?}");
    assert_eq!(num(early, "missing_timing"), 0.0);
    assert_eq!(num(early, "eval_p50_us"), 3000.0, "of 1000, 2000, 3000 and 5000: {early:?}");
    assert_eq!(num(early, "eval_p99_us"), 5000.0, "{early:?}");
    assert_eq!(num(early, "eval_max_us"), 5000.0, "S17 is a member too: {early:?}");
    let late = by(latency, "sample_p", "0.1");
    assert_eq!(
        num(late, "members"),
        7.0,
        "C1..C5, S10 (delivered twice, one member) and S22: {late:?}"
    );
    assert_eq!(num(late, "missing_timing"), 1.0, "S22 carries no eval_us: {late:?}");
    assert_eq!(num(late, "eval_p50_us"), 80.0, "of 20, 40, 60, 80, 100 and 110: {late:?}");
    assert_eq!(num(late, "eval_p99_us"), 110.0, "{late:?}");
    assert_eq!(
        num(late, "eval_max_us"),
        110.0,
        "the 17 unusual rows that are not members stay out, S19's 9000 and Spre's 1 with them: {late:?}"
    );

    // ---- 7. parse status of the sample members, as shares -------------------
    let parse = &s[7];
    assert_eq!(parse.len(), 4, "{parse:?}");
    let late_understood = by2(parse, "sample_p", "0.1", "parse", "understood");
    assert_eq!(num(late_understood, "calls"), 6.0, "C1..C5 and S10: {late_understood:?}");
    assert_eq!(num(late_understood, "hashes"), 6.0);
    assert_eq!(num(late_understood, "member_share"), 0.8571, "{late_understood:?}");
    let late_unresolved = by2(parse, "sample_p", "0.1", "parse", "unresolved");
    assert_eq!(num(late_unresolved, "calls"), 1.0, "S22: {late_unresolved:?}");
    assert_eq!(num(late_unresolved, "member_share"), 0.1429, "{late_unresolved:?}");
    assert_eq!(num(by2(parse, "sample_p", "0.02", "parse", "understood"), "member_share"), 0.75);
    assert_eq!(num(by2(parse, "sample_p", "0.02", "parse", "understood"), "calls"), 3.0);
    let early_failed = by2(parse, "sample_p", "0.02", "parse", "failed");
    assert_eq!(num(early_failed, "calls"), 1.0, "S17: {early_failed:?}");
    assert_eq!(num(early_failed, "member_share"), 0.25, "{early_failed:?}");
    // Each p's shares sum to 1: the denominator is that p's members alone.
    for p in ["0.1", "0.02"] {
        let share: f64 = parse
            .iter()
            .filter(|r| text(r, "sample_p") == p)
            .map(|r| num(r, "member_share"))
            .sum();
        assert_eq!(share, 1.0, "p = {p}: {parse:?}");
    }

    // ---- 8. construct classes by frequency ---------------------------------
    let classes = &s[8];
    assert_eq!(
        num(by2(classes, "parse", "failed", "construct_class", "parse-error"), "calls"),
        2.0
    );
    assert_eq!(
        num(by2(classes, "parse", "unresolved", "construct_class", "rm-target"), "calls"),
        2.0
    );
    assert_eq!(
        num(by2(classes, "parse", "unresolved", "construct_class", "eval-computed"), "calls"),
        1.0,
        "S15 carries two classes and counts once under each: {classes:?}"
    );
    assert_eq!(
        num(
            by2(classes, "parse", "unresolved", "construct_class", "interpreter-payload"),
            "calls"
        ),
        1.0
    );
    assert_eq!(classes.len(), 4);

    // ---- 9. bash rules per week, with the failed-step share ----------------
    let bash = &s[9];
    assert_eq!(bash.len(), 9, "{bash:?}");
    let w1 = "2026-12-07";
    let w2 = "2026-12-14";
    let rm = by2(bash, "week", w2, "bash_rule", "rm-scope-outside-repo");
    assert_eq!(num(rm, "fires"), 2.0);
    assert_eq!(num(rm, "denies"), 2.0);
    assert_eq!(num(rm, "asks"), 0.0);
    assert_eq!(strings(rm, "sample_hashes"), ["c00000000005", "c00000000007"]);
    assert_eq!(num(rm, "steps_with_deny"), 2.0, "{rm:?}");
    assert_eq!(num(rm, "steps_closed"), 2.0, "{rm:?}");
    assert_eq!(num(rm, "steps_rolled"), 0.0, "{rm:?}");
    assert_eq!(num(rm, "steps_counted"), 2.0, "{rm:?}");
    assert_eq!(num(rm, "steps_failed"), 1.0, "T2 failed, T3 succeeded: {rm:?}");
    assert_eq!(num(rm, "failed_share"), 0.5, "{rm:?}");
    let rm_last = by2(bash, "week", w1, "bash_rule", "rm-scope-outside-repo");
    assert_eq!(num(rm_last, "steps_with_deny"), 1.0, "{rm_last:?}");
    assert_eq!(num(rm_last, "steps_closed"), 0.0, "T4 never closed in the store: {rm_last:?}");
    assert!(
        is_null(rm_last, "failed_share"),
        "a share over no closed step is NULL, never 0: {rm_last:?}"
    );
    let edge = by2(bash, "week", w2, "bash_rule", "catastrophic:force-push:h555555555555");
    assert_eq!(num(edge, "steps_with_deny"), 1.0);
    assert!(is_null(edge, "failed_share"), "T6 never closed: {edge:?}");
    let ask = by2(bash, "week", w2, "bash_rule", "ask:printenv:h666666666666");
    assert_eq!(num(ask, "asks"), 1.0);
    assert_eq!(num(ask, "steps_with_deny"), 0.0, "an ask denies no step: {ask:?}");
    assert!(is_null(ask, "failed_share"));
    // S1 started the day before `since`: its close is only findable through
    // the two-day look-back, and without it every S1 rule would read NULL.
    for rule in [
        "catastrophic:rm:h111111111111",
        "catastrophic:rm:h222222222222",
        "catastrophic:curl:h333333333333",
        "catastrophic:git:h444444444444",
    ] {
        let row = by2(bash, "week", w1, "bash_rule", rule);
        assert_eq!(num(row, "steps_closed"), 1.0, "{rule}: {row:?}");
        assert_eq!(num(row, "steps_failed"), 0.0, "{rule}: {row:?}");
        assert_eq!(num(row, "failed_share"), 0.0, "{rule}: S1 succeeded: {row:?}");
    }

    // ---- 10. rust rules per week -------------------------------------------
    let rust = &s[10];
    assert_eq!(rust.len(), 9, "{rust:?}");
    assert!(
        rust.iter().all(|r| !r.contains_key("fires")),
        "a shadow row carries only the SELECTED rule, so section 10 must not call its count \
         `fires`: {rust:?}"
    );
    let rm = by2(rust, "week", w2, "rust_rule", "rm-protected-path");
    assert_eq!(num(rm, "selected_calls"), 5.0, "{rm:?}");
    assert_eq!(num(rm, "enforced_asks"), 0.0);
    assert_eq!(num(rm, "enforced_denies"), 1.0, "{rm:?}");
    assert_eq!(num(rm, "would_asks"), 1.0, "{rm:?}");
    assert_eq!(num(rm, "would_denies"), 3.0, "{rm:?}");
    assert_eq!(num(rm, "agreed"), 2.0, "{rm:?}");
    assert_eq!(num(rm, "disagreed"), 3.0, "{rm:?}");
    assert_eq!(
        strings(rm, "sample_hashes"),
        [
            "c00000000005",
            "c00000000007",
            "c00000000012",
            "c00000000013",
            "c00000000014"
        ]
    );
    let root = by2(rust, "week", w2, "rust_rule", "catastrophic:rm-root");
    assert_eq!(num(root, "enforced_denies"), 1.0);
    assert_eq!(num(root, "would_denies"), 0.0, "S1a is in the earlier week: {root:?}");
    assert!(
        strings(root, "bash_rules").is_empty(),
        "S10's call was allowed by bash, so no bash rule tags it: {root:?}"
    );
    let root_last = by2(rust, "week", w1, "rust_rule", "catastrophic:rm-root");
    assert_eq!(
        strings(root_last, "bash_rules"),
        ["catastrophic:rm:h111111111111"],
        "the only mapping between the two engines' ids the store carries: {root_last:?}"
    );
    let implicit = by2(rust, "week", w2, "rust_rule", "catastrophic:force-push-default-implicit");
    assert_eq!(num(implicit, "enforced_asks"), 1.0);
    assert_eq!(num(implicit, "disagreed"), 1.0);
    let planted = by2(rust, "week", w2, "rust_rule", "catastrophic:fork-bomb");
    assert_eq!(num(planted, "would_denies"), 1.0);
    assert_eq!(
        num(planted, "agreed"),
        1.0,
        "the planted wrong flag reads as agreed here: {planted:?}"
    );
    assert!(
        rust.iter()
            .all(|r| text(r, "rust_rule") != "catastrophic:force-push-default"),
        "S19 is past `until`, so its rule has no weekly row: {rust:?}"
    );

    // ---- 11. coverage: the population estimate and the deadline records ----
    let coverage = &s[11];
    assert_eq!(coverage.len(), 3, "no p, 0.02 and 0.1: {coverage:?}");
    let presample = by(coverage, "sample_p", "");
    assert_eq!(num(presample, "sampled_completions"), 0.0, "{presample:?}");
    assert!(
        is_null(presample, "estimated_completions"),
        "rows from before the sample estimate nothing, which is NULL, never 0: {presample:?}"
    );
    assert_eq!(num(presample, "deadline_records"), 0.0);
    let early = by(coverage, "sample_p", "0.02");
    assert_eq!(num(early, "sampled_completions"), 4.0, "{early:?}");
    assert_eq!(num(early, "estimated_completions"), 200.0, "4 / 0.02: {early:?}");
    assert_eq!(num(early, "deadline_records"), 1.0, "D2: {early:?}");
    assert_eq!(num(early, "deadline_hashes"), 1.0);
    assert_eq!(strings(early, "deadline_sample_hashes"), ["c00000000041"]);
    let late = by(coverage, "sample_p", "0.1");
    assert_eq!(num(late, "sampled_completions"), 7.0, "{late:?}");
    assert_eq!(num(late, "estimated_completions"), 70.0, "7 / 0.1: {late:?}");
    assert_eq!(num(late, "deadline_records"), 1.0, "D1: {late:?}");
    assert_eq!(strings(late, "deadline_sample_hashes"), ["c00000000031"]);
    let total: f64 = coverage.iter().map(|r| num(r, "sampled_completions")).sum();
    assert_eq!(total, 11.0, "every member is at one p: S10's replay counts once");
}

/// Section `index` with everything from `start` up to (not including) `end`
/// replaced. Panics when either marker is absent or out of order, so a
/// counterfactual cannot quietly become a no-op that "passes".
fn replaced_between(index: usize, start: &str, end: &str, replacement: &str) -> String {
    let statement = &statements(QUERIES)[index];
    let from = statement
        .find(start)
        .unwrap_or_else(|| panic!("{start:?} is no longer in section {index}"));
    let to = statement[from..]
        .find(end)
        .unwrap_or_else(|| panic!("{end:?} no longer follows {start:?} in section {index}"))
        + from;
    format!("{}{}{}", &statement[..from], replacement, &statement[to..])
}

/// The counterfactual for the trap the issue names: matching a bash
/// catastrophic deny against `loom.guard.verdict` alone. On the pinned
/// engine that reports the log-mode match (V1: `verdict = allow`,
/// `would = deny`) as a miss, moving one deny from `rust_denied` to
/// `rust_disagreed`.
#[test]
#[ignore = "requires Docker: CI explicitly invokes this test with --ignored"]
fn matching_a_catastrophic_deny_on_the_enforced_decision_alone_reports_a_log_mode_match_as_missed()
{
    if !hub_image::available(CLICKHOUSE_IMAGE) {
        return;
    }
    let committed = run(&statements(QUERIES)[4]);
    assert_eq!(num(&committed[0], "rust_denied"), 2.0, "{committed:?}");

    let naive = replaced_between(
        4,
        "any(if(attributes_string['loom.guard.verdict'] != 'allow',",
        " AS rust_effective",
        "any(attributes_string['loom.guard.verdict'])",
    );
    let wrong = run(&naive);
    assert_eq!(num(&wrong[0], "catastrophic_denies"), 5.0, "{wrong:?}");
    assert_eq!(
        num(&wrong[0], "rust_denied"),
        1.0,
        "only V10's shadow row denies outright; V1's log-mode match is lost: {wrong:?}"
    );
    assert_eq!(num(&wrong[0], "rust_disagreed"), 3.0, "{wrong:?}");
    assert_eq!(num(&wrong[0], "no_shadow_row"), 1.0, "{wrong:?}");
}

/// The counterfactual for header note 4: joining the shadow row on the
/// command hash alone. T7 denied V3's hash in another execution, so the
/// unmatched deny reads as matched and the coverage gap disappears.
#[test]
#[ignore = "requires Docker: CI explicitly invokes this test with --ignored"]
fn joining_the_shadow_row_on_the_command_hash_alone_matches_another_executions_deny() {
    if !hub_image::available(CLICKHOUSE_IMAGE) {
        return;
    }
    let committed = run(&statements(QUERIES)[4]);
    assert_eq!(num(&committed[0], "no_shadow_row"), 1.0, "{committed:?}");

    let hash_only = mutated(4, "SELECT trace_id, command_sha,", "SELECT command_sha,").replacen(
        "GROUP BY trace_id, command_sha",
        "GROUP BY command_sha",
        1,
    );
    let wrong = run(&hash_only);
    assert_eq!(
        num(&wrong[0], "no_shadow_row"),
        0.0,
        "T7's S20 carries V3's hash with verdict = deny: {wrong:?}"
    );
    assert_eq!(
        num(&wrong[0], "rust_denied"),
        3.0,
        "V3 is wrongly matched through the other execution: {wrong:?}"
    );
}

/// One more `guard.verdict` deny of V1's command in V1's execution, a minute
/// later: an agent retrying a denied call.
const RETRY_DENY: &str = "INSERT INTO signoz_traces.signoz_index_v3 \
    (timestamp, trace_id, span_id, name, attributes_string) VALUES \
    ('2026-12-07 00:11:00', 'T1', 'V1r', 'guard.verdict', \
     {'loom.guard.verdict': 'deny', 'loom.guard.category': 'catastrophic', \
      'loom.guard.rule': 'catastrophic:rm:h111111111111', \
      'loom.guard.command_sha': 'c00000000001', 'loom.sweep_id': 'step-builder-101-1'});";

/// The retry's own shadow row, on which Rust allows.
const RETRY_ALLOWED: &str = "INSERT INTO signoz_traces.signoz_index_v3 \
    (timestamp, trace_id, span_id, name, attributes_string) VALUES \
    ('2026-12-07 00:11:00.1', 'T1', 'S1r', 'guard.shadow', \
     {'loom.guard.verdict': 'allow', 'loom.guard.bash_verdict': 'deny', \
      'loom.guard.bash_rule': 'catastrophic:rm:h111111111111', \
      'loom.guard.command_sha': 'c00000000001'});";

/// Section 4's counts as (denies, denied, disagreed, no row, ambiguous).
fn missed_counts(script: &str) -> [f64; 5] {
    let rows = run(&format!("{script}\n{}", statements(QUERIES)[4]));
    [
        "catastrophic_denies",
        "rust_denied",
        "rust_disagreed",
        "no_shadow_row",
        "ambiguous_denies",
    ]
    .map(|column| num(&rows[0], column))
}

/// The rows section 5 lists for `command_sha`, as (denied_at, outcome).
fn listed_for(script: &str, command_sha: &str) -> Vec<(String, String)> {
    run(&format!("{script}\n{}", statements(QUERIES)[5]))
        .iter()
        .filter(|row| text(row, "command_sha") == command_sha)
        .map(|row| (text(row, "denied_at").to_owned(), text(row, "outcome").to_owned()))
        .collect()
}

/// A retry is a second invocation: one shadow deny must not answer for both.
/// V1's shadow row (00:10:00.1) precedes the retry (00:11:00), so it can only
/// be V1's: the retry is certainly unanswered, not ambiguous. When the retry
/// has a shadow row of its own on which Rust allows, that row could answer
/// either call, so both are listed as ambiguous.
#[test]
#[ignore = "requires Docker: CI explicitly invokes this test with --ignored"]
fn a_retried_catastrophic_deny_is_accounted_once_per_invocation() {
    if !hub_image::available(CLICKHOUSE_IMAGE) {
        return;
    }
    assert_eq!(missed_counts(RETRY_DENY), [6.0, 2.0, 2.0, 2.0, 0.0]);
    assert_eq!(
        listed_for(RETRY_DENY, "c00000000001"),
        [("2026-12-07 00:11:00.000000000".to_owned(), "no shadow row".to_owned())],
        "only the retry is unanswered; V1's earlier shadow row is V1's"
    );

    let both = format!("{RETRY_DENY}\n{RETRY_ALLOWED}");
    assert_eq!(missed_counts(&both), [6.0, 2.0, 3.0, 1.0, 2.0], "{both}");
    let listed = run(&format!("{both}\n{}", statements(QUERIES)[5]));
    let retried: Vec<&Row> = listed
        .iter()
        .filter(|row| text(row, "command_sha") == "c00000000001")
        .collect();
    assert_eq!(retried.len(), 2, "either call may be the miss: {listed:?}");
    for row in retried {
        assert_eq!(text(row, "outcome"), "ambiguous", "{row:?}");
        assert_eq!(num(row, "unmatched_calls"), 1.0, "{row:?}");
    }
}

/// One `guard.shadow` row (Rust denies) and one bash catastrophic deny in a
/// fresh execution with one command hash, at the given instants.
fn shadow_then_deny(trace: &str, shadow_at: &str, deny_at: &str) -> String {
    format!(
        "INSERT INTO signoz_traces.signoz_index_v3 \
         (timestamp, trace_id, span_id, name, attributes_string) VALUES \
         ('{shadow_at}', '{trace}', '{trace}-S', 'guard.shadow', \
          {{'loom.guard.verdict': 'deny', 'loom.guard.bash_verdict': 'deny', \
           'loom.guard.bash_rule': 'catastrophic:rm:h777777777777', \
           'loom.guard.command_sha': 'c00000000077'}}), \
         ('{deny_at}', '{trace}', '{trace}-V', 'guard.verdict', \
          {{'loom.guard.verdict': 'deny', 'loom.guard.category': 'catastrophic', \
           'loom.guard.rule': 'catastrophic:rm:h777777777777', \
           'loom.guard.command_sha': 'c00000000077'}});"
    )
}

/// The bash hook records its verdict BEFORE its EXIT trap runs the shadow, so
/// a shadow row earlier than a deny cannot be that deny's. Counted by
/// execution and hash alone, such a row cleared the later deny.
#[test]
#[ignore = "requires Docker: CI explicitly invokes this test with --ignored"]
fn an_earlier_shadow_row_cannot_clear_a_later_catastrophic_deny() {
    if !hub_image::available(CLICKHOUSE_IMAGE) {
        return;
    }
    let earlier = shadow_then_deny("TX", "2026-12-08 00:04:00.050", "2026-12-08 00:06:00");
    assert_eq!(
        missed_counts(&earlier),
        [6.0, 2.0, 2.0, 2.0, 0.0],
        "the 00:06 deny has no shadow row at or after it: {earlier}"
    );
    assert_eq!(
        listed_for(&earlier, "c00000000077"),
        [("2026-12-08 00:06:00.000000000".to_owned(), "no shadow row".to_owned())]
    );

    // The control: the same two rows in emission order are a match, and a
    // shadow row at the deny's own instant still answers it.
    for shadow_at in ["2026-12-08 00:06:00.050", "2026-12-08 00:06:00"] {
        let ordered = shadow_then_deny("TX", shadow_at, "2026-12-08 00:06:00");
        assert_eq!(missed_counts(&ordered), [6.0, 3.0, 2.0, 1.0, 0.0], "{ordered}");
        assert!(listed_for(&ordered, "c00000000077").is_empty(), "{ordered}");
    }
}

/// A complete earlier pair whose deny falls just before the one-hour grace
/// and whose shadow row falls just inside it: that shadow row is read, its
/// deny is not, and it must not answer for a later deny in the window.
#[test]
#[ignore = "requires Docker: CI explicitly invokes this test with --ignored"]
fn a_pair_straddling_the_grace_start_cannot_clear_a_deny_in_the_window() {
    if !hub_image::available(CLICKHOUSE_IMAGE) {
        return;
    }
    let pair = shadow_then_deny("TY", "2026-12-06 23:00:00.200", "2026-12-06 22:59:59.900");
    let later = "INSERT INTO signoz_traces.signoz_index_v3 \
        (timestamp, trace_id, span_id, name, attributes_string) VALUES \
        ('2026-12-07 00:05:00', 'TY', 'TY-V2', 'guard.verdict', \
         {'loom.guard.verdict': 'deny', 'loom.guard.category': 'catastrophic', \
          'loom.guard.rule': 'catastrophic:rm:h777777777777', \
          'loom.guard.command_sha': 'c00000000077'});";
    let script = format!("{pair}\n{later}");
    assert_eq!(
        missed_counts(&script),
        [6.0, 2.0, 2.0, 2.0, 0.0],
        "the in-window deny has no shadow row of its own: {script}"
    );
    assert_eq!(
        listed_for(&script, "c00000000077"),
        [("2026-12-07 00:05:00.000000000".to_owned(), "no shadow row".to_owned())]
    );
}

/// `join_use_nulls` is a caller setting that turns an unmatched right side into
/// NULL; no section's result may depend on it.
#[test]
#[ignore = "requires Docker: CI explicitly invokes this test with --ignored"]
fn no_section_depends_on_the_callers_join_use_nulls_setting() {
    if !hub_image::available(CLICKHOUSE_IMAGE) {
        return;
    }
    for (index, statement) in statements(QUERIES).iter().enumerate() {
        let default = run(&format!("SET join_use_nulls = 0;\n{statement}"));
        let nulls = run(&format!("SET join_use_nulls = 1;\n{statement}"));
        assert_eq!(default, nulls, "section {index}");
    }
}

/// The guard spans carry `loom.repo` only when the hook's environment names it;
/// a known failed step must stay in section 9's share without it.
#[test]
#[ignore = "requires Docker: CI explicitly invokes this test with --ignored"]
fn a_failed_step_is_counted_when_its_guard_spans_carry_no_repo() {
    if !hub_image::available(CLICKHOUSE_IMAGE) {
        return;
    }
    let from = "'loom.repo': 'org/two', 'loom.sweep_id': 'step-judge-102-1'}),";
    let to = "'loom.sweep_id': 'step-judge-102-1'}),";
    assert!(FIXTURE.contains(from), "T2's guard rows changed");
    let fixture = FIXTURE.replace(from, to);
    let rows: Vec<Row> =
        clickhouse(&format!("{fixture}\n{};", statements(QUERIES)[9]), "JSONEachRow")
            .lines()
            .map(|line| serde_json::from_str(line).expect("JSONEachRow line"))
            .collect();
    let rm = by2(&rows, "week", "2026-12-14", "bash_rule", "rm-scope-outside-repo");
    assert_eq!(num(rm, "steps_closed"), 2.0, "{rm:?}");
    assert_eq!(num(rm, "steps_failed"), 1.0, "{rm:?}");
}

/// Section 9's row for the rule that denied both T2 and T3 in the same week.
fn weekly_rm_outcomes(t2_result: &str, t3_result: &str) -> Row {
    let t2 = "'loom.sweep_id': 'step-judge-102-1', 'loom.role': 'judge', 'loom.result': 'failure'}";
    let t3 =
        "'loom.sweep_id': 'step-builder-103-1', 'loom.role': 'builder', 'loom.result': 'success'}";
    assert!(FIXTURE.contains(t2) && FIXTURE.contains(t3), "T2's or T3's close changed");
    let fixture = FIXTURE
        .replace(t2, &t2.replace("'failure'", &format!("'{t2_result}'")))
        .replace(t3, &t3.replace("'success'", &format!("'{t3_result}'")));
    let rows: Vec<Row> =
        clickhouse(&format!("{fixture}\n{};", statements(QUERIES)[9]), "JSONEachRow")
            .lines()
            .map(|line| serde_json::from_str(line).expect("JSONEachRow line"))
            .collect();
    by2(&rows, "week", "2026-12-14", "bash_rule", "rm-scope-outside-repo").clone()
}

#[test]
#[ignore = "requires Docker: CI explicitly invokes this test with --ignored"]
fn a_planned_roll_interruption_is_not_in_the_failed_share_denominator() {
    if !hub_image::available(CLICKHOUSE_IMAGE) {
        return;
    }
    let t3_rolled = weekly_rm_outcomes("failure", "interrupted_by_roll");
    assert_eq!(num(&t3_rolled, "steps_closed"), 2.0, "{t3_rolled:?}");
    assert_eq!(num(&t3_rolled, "steps_rolled"), 1.0, "{t3_rolled:?}");
    assert_eq!(num(&t3_rolled, "steps_counted"), 1.0, "{t3_rolled:?}");
    assert_eq!(num(&t3_rolled, "steps_failed"), 1.0, "{t3_rolled:?}");
    assert_eq!(
        num(&t3_rolled, "failed_share"),
        1.0,
        "T2 failed and T3 was a planned roll: the share is 1 of 1, not 1 of 2: {t3_rolled:?}"
    );

    let both_rolled = weekly_rm_outcomes("interrupted_by_roll", "interrupted_by_roll");
    assert_eq!(num(&both_rolled, "steps_closed"), 2.0, "{both_rolled:?}");
    assert_eq!(num(&both_rolled, "steps_rolled"), 2.0, "{both_rolled:?}");
    assert_eq!(num(&both_rolled, "steps_counted"), 0.0, "{both_rolled:?}");
    assert!(
        is_null(&both_rolled, "failed_share"),
        "no counted step: the share is NULL, never 0: {both_rolled:?}"
    );
}

#[test]
#[ignore = "requires Docker: CI explicitly invokes this test with --ignored"]
fn a_host_loss_interruption_is_not_in_the_failed_share_denominator() {
    if !hub_image::available(CLICKHOUSE_IMAGE) {
        return;
    }
    let host_lost = weekly_rm_outcomes("failure", "interrupted_by_host_loss");
    assert_eq!(num(&host_lost, "steps_counted"), 1.0, "{host_lost:?}");
    assert_eq!(num(&host_lost, "steps_closed"), 2.0, "{host_lost:?}");
    assert_eq!(num(&host_lost, "steps_host_lost"), 1.0, "{host_lost:?}");
    assert_eq!(num(&host_lost, "steps_failed"), 1.0, "{host_lost:?}");
    assert_eq!(num(&host_lost, "failed_share"), 1.0, "{host_lost:?}");

    let interrupted = weekly_rm_outcomes("interrupted_by_roll", "interrupted_by_host_loss");
    assert_eq!(num(&interrupted, "steps_closed"), 2.0, "{interrupted:?}");
    assert_eq!(num(&interrupted, "steps_rolled"), 1.0, "{interrupted:?}");
    assert_eq!(num(&interrupted, "steps_host_lost"), 1.0, "{interrupted:?}");
    assert_eq!(num(&interrupted, "steps_counted"), 0.0, "{interrupted:?}");
    assert!(is_null(&interrupted, "failed_share"), "{interrupted:?}");
}

#[test]
#[ignore = "requires Docker: CI explicitly invokes this test with --ignored"]
fn a_step_that_died_unobserved_counts_as_failed() {
    if !hub_image::available(CLICKHOUSE_IMAGE) {
        return;
    }
    let lost = weekly_rm_outcomes("failure", "process_lost");
    assert_eq!(num(&lost, "steps_closed"), 2.0, "{lost:?}");
    assert_eq!(num(&lost, "steps_counted"), 2.0, "{lost:?}");
    assert_eq!(num(&lost, "steps_failed"), 2.0, "{lost:?}");
    assert_eq!(num(&lost, "failed_share"), 1.0, "{lost:?}");
}

/// A measured zero is a timing; no timing at all is NULL, never 0.
#[test]
#[ignore = "requires Docker: CI explicitly invokes this test with --ignored"]
fn a_zero_timing_is_measured_and_an_untimed_window_has_no_latency() {
    if !hub_image::available(CLICKHOUSE_IMAGE) {
        return;
    }
    let schema = &FIXTURE[..FIXTURE.find("INSERT INTO").expect("fixture inserts")];
    let latency = |timings: &[&str]| -> Row {
        let mut script = schema.to_owned();
        for (i, attributes) in timings.iter().enumerate() {
            script.push_str(&format!(
                "INSERT INTO signoz_traces.signoz_index_v3 \
                 (timestamp, trace_id, span_id, name, attributes_string) VALUES \
                 ('2026-12-15 00:00:00', 'T', 'S{i}', 'guard.shadow', {{{attributes}}});\n"
            ));
        }
        script.push_str(&format!("{};", statements(QUERIES)[6]));
        serde_json::from_str(clickhouse(&script, "JSONEachRow").trim()).expect("one row")
    };

    let zeroes = latency(&[
        "'loom.guard.eval_us': '0', 'loom.guard.sampled': 'true', 'loom.guard.sample_p': '1'",
        "'loom.guard.eval_us': '0', 'loom.guard.sampled': 'true', 'loom.guard.sample_p': '1'",
        "'loom.guard.eval_us': '80', 'loom.guard.sampled': 'true', 'loom.guard.sample_p': '1'",
    ]);
    assert_eq!(num(&zeroes, "missing_timing"), 0.0, "{zeroes:?}");
    assert_eq!(num(&zeroes, "eval_p50_us"), 0.0, "{zeroes:?}");
    assert_eq!(num(&zeroes, "eval_max_us"), 80.0, "{zeroes:?}");

    let untimed = latency(&[
        "'loom.guard.sampled': 'true', 'loom.guard.sample_p': '1'",
        "'loom.guard.eval_us': 'x', 'loom.guard.sampled': 'true', 'loom.guard.sample_p': '1'",
    ]);
    assert_eq!(num(&untimed, "missing_timing"), 2.0, "{untimed:?}");
    for column in ["eval_p50_us", "eval_p99_us", "eval_max_us"] {
        assert!(is_null(&untimed, column), "{column}: {untimed:?}");
    }
}

/// One committed-fragment replacement on an already-mutated statement.
fn mutated_str(statement: &str, from: &str, to: &str) -> String {
    assert!(statement.contains(from), "{from:?} is no longer in the mutated statement");
    statement.replacen(from, to, 1)
}

/// Section `index` over `fixture` instead of the committed one.
fn run_over(fixture: &str, index: usize) -> Vec<Row> {
    clickhouse(&format!("{fixture}\n{};", statements(QUERIES)[index]), "JSONEachRow")
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("JSONEachRow line"))
        .collect()
}

/// The counterfactual for the mixed window: section 6 without its `GROUP BY
/// sample_p` pools the 0.02 and the 0.1 cohort, and the pooled quantiles
/// describe neither (80 us and 3000 us at p50 in the committed section).
#[test]
#[ignore = "requires Docker: CI explicitly invokes this test with --ignored"]
fn pooling_two_probabilities_in_one_latency_row_describes_neither_cohort() {
    if !hub_image::available(CLICKHOUSE_IMAGE) {
        return;
    }
    let pooled =
        mutated(6, "SELECT sample_p,\n       count() AS members", "SELECT count() AS members");
    let pooled = mutated_str(&pooled, "GROUP BY sample_p\nORDER BY sample_p", "");
    let rows = run(&pooled);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(num(&rows[0], "members"), 11.0, "both cohorts: {rows:?}");
    assert_eq!(num(&rows[0], "eval_p50_us"), 110.0, "{rows:?}");
    assert_eq!(num(&rows[0], "eval_p99_us"), 5000.0, "{rows:?}");
    let committed = run(&statements(QUERIES)[6]);
    assert_eq!(
        committed
            .iter()
            .map(|r| text(r, "sample_p"))
            .collect::<Vec<_>>(),
        ["0.02", "0.1"],
        "the committed section keeps the cohorts apart: {committed:?}"
    );
}

/// The counterfactual for header note 3: section 1 without its `WHERE` reads
/// every shadow row as unusual, so the sample's clean allows swell the
/// agreed-allow cell and the deadline records, which carry no verdict at all,
/// land in a cell of their own that reads as agreement.
#[test]
#[ignore = "requires Docker: CI explicitly invokes this test with --ignored"]
fn reading_every_shadow_row_as_unusual_counts_the_sample_and_the_deadline_records() {
    if !hub_image::available(CLICKHOUSE_IMAGE) {
        return;
    }
    let naive = replaced_between(
        1,
        "WHERE verdict IN ('allow', 'ask', 'deny')",
        "GROUP BY bash_verdict, rust_effective",
        "",
    );
    let rows = run(&naive);
    assert_eq!(rows.len(), 8, "{rows:?}");
    let agreed = by2(&rows, "bash_verdict", "allow", "rust_effective", "allow");
    assert_eq!(
        num(agreed, "calls"),
        12.0,
        "four unusual rows plus eight sampled clean allows: {agreed:?}"
    );
    let deadline = by2(&rows, "bash_verdict", "", "rust_effective", "");
    assert_eq!(num(deadline, "calls"), 2.0, "D1 and D2: {deadline:?}");
    assert_eq!(text(deadline, "agreement"), "agree", "{deadline:?}");
    assert_eq!(num(deadline, "agree_flag_mismatches"), 2.0, "{deadline:?}");
    let committed = run(&statements(QUERIES)[1]);
    let total: f64 = committed.iter().map(|r| num(r, "calls")).sum();
    assert_eq!(total, 20.0, "the committed section reads the unusual rows alone: {committed:?}");
}

/// With no sample member in the window — the probability was never
/// configured — the population estimate is NULL, never 0, the member
/// sections are empty, and the review sections are unaffected.
#[test]
#[ignore = "requires Docker: CI explicitly invokes this test with --ignored"]
fn a_window_with_no_sample_member_estimates_nothing() {
    if !hub_image::available(CLICKHOUSE_IMAGE) {
        return;
    }
    let unsampled =
        FIXTURE.replace("'loom.guard.sampled': 'true'", "'loom.guard.sampled': 'false'");
    assert!(unsampled != FIXTURE, "the fixture no longer marks any member");
    for index in [6, 7] {
        assert!(run_over(&unsampled, index).is_empty(), "section {index} over no member");
    }
    let coverage = run_over(&unsampled, 11);
    assert_eq!(coverage.len(), 3, "one row per p seen, members or not: {coverage:?}");
    for row in &coverage {
        assert_eq!(num(row, "sampled_completions"), 0.0, "{row:?}");
        assert!(
            is_null(row, "estimated_completions"),
            "no member, no estimate: NULL, never 0: {row:?}"
        );
    }
    assert_eq!(num(by(&coverage, "sample_p", "0.02"), "deadline_records"), 1.0);
    let matrix = run_over(&unsampled, 1);
    let total: f64 = matrix.iter().map(|r| num(r, "calls")).sum();
    assert_eq!(total, 20.0, "{matrix:?}");
}

/// A sampled row without a probability cannot be scaled: the estimate reads
/// NULL rather than dividing by a zero that ClickHouse would turn into
/// `inf`.
#[test]
#[ignore = "requires Docker: CI explicitly invokes this test with --ignored"]
fn a_member_without_a_probability_estimates_nothing() {
    if !hub_image::available(CLICKHOUSE_IMAGE) {
        return;
    }
    let stray = format!(
        "{FIXTURE}\nINSERT INTO signoz_traces.signoz_index_v3 \
         (timestamp, trace_id, span_id, name, attributes_string) VALUES \
         ('2026-12-17 00:00:00', 'T12', 'X1', 'guard.shadow', \
          {{'loom.guard.sampled': 'true'}});"
    );
    let coverage = run_over(&stray, 11);
    let row = by(&coverage, "sample_p", "");
    assert_eq!(num(row, "sampled_completions"), 1.0, "{row:?}");
    assert!(is_null(row, "estimated_completions"), "{row:?}");
}

#[test]
#[ignore = "requires Docker: CI explicitly invokes this test with --ignored"]
fn tiny_inclusion_probabilities_round_trip_before_weighting() {
    if !hub_image::available(CLICKHOUSE_IMAGE) {
        return;
    }
    // Request the estimate as text so JSON formatting cannot turn infinity
    // into null or round the last digit of the returned float.
    let coverage = &statements(QUERIES)[11];
    let rows = run(&format!(
        "INSERT INTO signoz_traces.signoz_index_v3
         (timestamp, trace_id, span_id, name, attributes_string)
         SELECT toDateTime('2026-12-17 00:00:00'), 'tiny', p, 'guard.shadow',
                map('loom.guard.sampled', 'true', 'loom.guard.sample_p', p)
         FROM (SELECT arrayJoin(['1e-12', '1e-260', '7e-309', '5e-324']) AS p);
         SET readonly = 1;
         SELECT sample_p, toString(estimated_completions) AS estimate FROM ({coverage})"
    ));
    for p in ["1e-12", "1e-260", "7e-309"] {
        let row = by(&rows, "sample_p", p);
        assert_eq!(num(row, "estimate"), 1.0 / p.parse::<f64>().unwrap(), "p = {p}");
    }
    assert!(is_null(by(&rows, "sample_p", "5e-324"), "estimate"));
}

/// The negative control for header note 1. Reading `eval_us` from
/// `attributes_number` does not error on the pinned engine: it returns 0 on
/// every row, which reads as "every evaluation took no time" — indistinguishable
/// from a backend that lost the data.
#[test]
#[ignore = "requires Docker: CI explicitly invokes this test with --ignored"]
fn reading_eval_us_from_attributes_number_silently_returns_zero() {
    if !hub_image::available(CLICKHOUSE_IMAGE) {
        return;
    }
    let rows = run("SELECT count() AS shadow_rows, \
             max(attributes_number['loom.guard.eval_us']) AS wrong_container, \
             max(toUInt64OrZero(attributes_string['loom.guard.eval_us'])) AS right_container \
         FROM signoz_traces.signoz_index_v3 \
         WHERE name = 'guard.shadow' \
           AND timestamp >= toDateTime('2026-12-07 00:00:00') \
           AND timestamp < toDateTime('2026-12-21 00:00:00')");
    assert_eq!(rows.len(), 1);
    assert_eq!(
        num(&rows[0], "shadow_rows"),
        31.0,
        "raw rows, the replayed S10 and the sampled and deadline rows included: no section may \
         count them like this"
    );
    assert_eq!(
        num(&rows[0], "wrong_container"),
        0.0,
        "if this ever stops being 0, the pinned SigNoz schema changed where span attributes \
         land and guard-soak.sql's container rule must be revisited: {rows:?}"
    );
    assert_eq!(
        num(&rows[0], "right_container"),
        5000.0,
        "S22 has no timing and S19's 9000 is past `until`: {rows:?}"
    );
}

// Fail this test binary on any spawn of the real `gh` (#10225, extends #10138).
#[allow(dead_code)]
#[path = "../src/live_gh_guard.rs"]
mod live_gh_guard;
