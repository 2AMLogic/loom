use super::*;
use std::path::PathBuf;

/// The recorded stream: everything `agy` `1.5.18-6386224290725888` wrote to
/// stdout and stderr in one pooled launch on 2026-12-02 — a capture, byte for
/// byte (see the module doc's "Schema provenance"). Its `result` event reports
/// 11,850 input, 237 output, 170 thinking, 7,502 cache-read and 12,087 total
/// tokens under the requested model `gemini-4-neon`.
const RECORDED_STREAM: &str =
    include_str!("../../tests/fixtures/agy/stream-json-1.5.18-6386224290725888.jsonl");

/// The alias-resolution line as the CLI wrote it to its own log in that
/// launch, prefix included. On this build that log is a file under the
/// per-launch HOME and never reaches a launch log; the line is here for the
/// path that reads it when a launch log does carry one.
const ALIAS_LINE: &str = "I1202 02:12:25.293054       1 model_resolver.go:155] model alias \"gemini-4-neon\" resolved to \"gemini-4-neon-medium\"";

/// An `init` event in the recorded shape: `event` discriminates, and the
/// payload sits under a key of the event's own name (two of the 60 tools).
fn init_event(model: &str) -> String {
    serde_json::json!({
        "event": "init",
        "conversation_id": "94e082f4-7242-4ab6-8f37-976974bddea3",
        "init": {
            "model": model,
            "cwd": "/tmp/loom-agy-ws-15474",
            "tools": ["read_file", "run_command"],
            "permission_mode": "request-review",
        },
    })
    .to_string()
}

/// A `result` event in the recorded shape, around whatever `usage` is given.
fn result_event(usage: serde_json::Value) -> String {
    serde_json::json!({
        "event": "result",
        "result": {
            "conversation_id": "94e082f4-7242-4ab6-8f37-976974bddea3",
            "status": "SUCCESS",
            "response": "done\n",
            "duration_seconds": 7.458,
            "num_turns": 1,
            "usage": usage,
        },
    })
    .to_string()
}

/// The recorded `result.usage`.
fn recorded_usage() -> serde_json::Value {
    serde_json::json!({
        "input_tokens": 11850,
        "output_tokens": 237,
        "thinking_tokens": 170,
        "cache_read_tokens": 7502,
        "total_tokens": 12087,
    })
}

/// A small, well-formed `usage` under another model.
fn small_usage() -> serde_json::Value {
    serde_json::json!({"input_tokens": 100, "output_tokens": 10, "total_tokens": 110})
}

/// A step's dispatch region as the daemon writes it: the runner's header,
/// the launch record, then the CLI's stream.
fn region(stream: &str) -> String {
    format!(
        "==== loom-daemon dispatch: 2026-12-02 sweep_id=step-builder-42-1 item=42 step=builder ====\n\
         spawn-worker: runtime=agy (from env (LOOM_RUNTIME))\n\
         # LOOM_RUNTIME_RESOLVED runtime=agy\n\
         # LOOM_LAUNCH {{\"schema\":1,\"runtime\":\"agy\",\"tap\":\"agy\",\"model\":\"gemini-4-neon\",\"credentialSource\":\"pool\",\"credentialProvider\":\"gemini\",\"credentialAccount\":\"pilot\",\"usage\":\"none\",\"billing\":\"not-measured\"}}\n\
         # LOOM_CLI_START runtime=agy\n\
         {stream}\n\
         # LOOM_TERMINAL_RESULT v=1 provider=agy account=unknown category=SUCCESS exit_code=0\n"
    )
}

/// A role tick's invocation as the runner appends it to the per-role log.
fn invocation(anchor: &str, stream: &str) -> String {
    format!(
        "\n==== loom-daemon role_runner: {anchor} role=guide model=gemini-4-neon ====\n\
         # LOOM_RUNTIME_RESOLVED runtime=agy\n\
         # LOOM_LAUNCH {{\"runtime\":\"agy\"}}\n\
         {stream}\n"
    )
}

/// One launch — its `init`, then its `result` — in the stream's own words,
/// one event per line as the CLI writes them.
fn launch(model: &str, usage: serde_json::Value) -> String {
    format!("{}\n{}\n", init_event(model), result_event(usage))
}

fn logs_dir(root: &Path) -> PathBuf {
    let dir = root.join(".loom").join("logs");
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(root: &Path, name: &str, text: &str) -> PathBuf {
    let path = logs_dir(root).join(name);
    std::fs::write(&path, text).unwrap();
    path
}

/// The row the recorded stream yields.
fn recorded_row() -> ModelUsageTotals {
    ModelUsageTotals {
        model: "gemini-4-neon".to_string(),
        speed: "standard".to_string(),
        service_tier: "standard".to_string(),
        input: 11_850,
        cache_read: 7_502,
        cache_write_5m: 0,
        cache_write_1h: 0,
        output: 237,
        ..ModelUsageTotals::default()
    }
}

fn row(model: &str, input: i64, output: i64) -> ModelUsageTotals {
    ModelUsageTotals {
        model: model.to_string(),
        speed: "standard".to_string(),
        service_tier: "standard".to_string(),
        input,
        cache_read: 0,
        cache_write_5m: 0,
        cache_write_1h: 0,
        output,
        ..ModelUsageTotals::default()
    }
}

/// #16152 AC 2: the recorded capture is counted — once, off its `result`
/// event, under the `init` model, with the uncached input, the cache reads
/// and the completion in their own columns.
#[test]
fn the_recorded_stream_counts_its_result_once_under_the_init_model() {
    let launches = results_in_stream(&region(RECORDED_STREAM)).unwrap();
    assert_eq!(
        launches,
        vec![AgyLaunchUsage {
            model: "gemini-4-neon".to_string(),
            input: 11_850,
            output: 237,
            thinking: Some(170),
            cache_read: 7_502,
            total: Some(12_087),
        }]
    );
    // The result already holds its steps' usage (9,559 + 2,291 input;
    // 121 + 116 output): a step counted beside it would count the first
    // turn twice.
    assert_eq!(launches[0].input, 9_559 + 2_291);
    assert_eq!(launches[0].output, 121 + 116);
    assert_eq!(launches[0].total, Some(launches[0].input + launches[0].output));
    assert_eq!(fold_launches(launches), Some(vec![recorded_row()]));
}

/// #16152 AC 4, on the recorded build: the CLI's alias line is in its own
/// log file, not in the stream, so the capture names the requested id and
/// the row keeps it — the variant is never stripped, because nothing here
/// ever had it; see `an_alias_line_in_the_launch_log_names_the_resolved_id`.
#[test]
fn the_recorded_log_carries_no_resolved_id_so_the_row_keeps_the_requested_one() {
    assert_eq!(resolved_model(RECORDED_STREAM), None);
    assert_eq!(requested_model(RECORDED_STREAM).as_deref(), Some("gemini-4-neon"));
    assert_eq!(model(RECORDED_STREAM).as_deref(), Some("gemini-4-neon"));
    assert_eq!(results_in_stream(RECORDED_STREAM).unwrap()[0].model, "gemini-4-neon");
}

/// The recorded stream is read the same way out of every Loom launch log: a
/// step's, a sweep's, a role tick's (one invocation, so both reads agree),
/// and a log holding nothing but the CLI's own lines.
#[test]
fn close_reads_the_recorded_stream_from_every_launch_log_shape() {
    let tmp = tempfile::tempdir().unwrap();
    let step = write(tmp.path(), "step-builder-16152.log", &region(RECORDED_STREAM));
    assert_eq!(close(&step), Ok(vec![recorded_row()]));
    let sweep = write(
        tmp.path(),
        "sweep-issue-16152.log",
        &format!("# LOOM_LAUNCH {{\"runtime\":\"agy\"}}\n{RECORDED_STREAM}"),
    );
    assert_eq!(close(&sweep), Ok(vec![recorded_row()]));
    let role = write(tmp.path(), "role-guide.log", &invocation("role-guide-1-1", RECORDED_STREAM));
    assert_eq!(close(&role), Ok(vec![recorded_row()]));
    assert_eq!(close_last_invocation(&role), Ok(vec![recorded_row()]));
    let bare = write(tmp.path(), "step-judge-7.log", RECORDED_STREAM);
    assert_eq!(close(&bare), Ok(vec![recorded_row()]));
}

/// #16152 AC 3 "never silence, never a fabricated 0": a `result` that is not
/// a measured launch is no row — for the log, not only for itself. A usage
/// that reports nothing, one without input or output, an all-zero one, and
/// one whose total does not add up are each refused; so is a `result` that
/// no model names, one whose `init` belonged to an earlier launch, and a
/// measured one that follows an unmeasured one.
#[test]
fn a_log_is_counted_whole_or_not_at_all() {
    let tmp = tempfile::tempdir().unwrap();
    let step = logs_dir(tmp.path()).join("step-builder-16152.log");
    for (why, usage) in [
        ("reports nothing", serde_json::json!({})),
        ("neither input nor output", serde_json::json!({"thinking_tokens": 170})),
        (
            "all zero",
            serde_json::json!({
                "input_tokens": 0, "output_tokens": 0, "thinking_tokens": 0,
                "cache_read_tokens": 0, "total_tokens": 0,
            }),
        ),
        (
            "a total that does not add up",
            serde_json::json!({"input_tokens": 11850, "output_tokens": 237, "total_tokens": 12000}),
        ),
        (
            "a total that counts the cache reads too: arithmetic this mapping was not recorded against",
            serde_json::json!({
                "input_tokens": 11850, "output_tokens": 237, "cache_read_tokens": 7502,
                "total_tokens": 12087 + 7502,
            }),
        ),
    ] {
        let text = region(&launch("gemini-4-neon", usage.clone()));
        assert_eq!(results_in_stream(&text), None, "{why}: {usage}");
        std::fs::write(&step, &text).unwrap();
        assert_eq!(close(&step), Err(UsageMissing::NoAttributableUsage), "{why}");
    }
    for (why, text) in [
        ("no init, no alias line", result_event(recorded_usage())),
        (
            "the init belonged to an earlier launch",
            format!(
                "{}\n# LOOM_LAUNCH {{\"runtime\":\"agy\"}}\n{}\n",
                init_event("gemini-4-neon"),
                result_event(recorded_usage())
            ),
        ),
        (
            "a measured result followed by an unmeasured one",
            format!(
                "{}{}",
                launch("gemini-4-neon", recorded_usage()),
                result_event(serde_json::json!({}))
            ),
        ),
        (
            "a result line cut off mid-object",
            format!(
                "{}\n{{\"event\":\"result\",\"result\":{{\"usage\":{{\"input_to",
                init_event("gemini-4-neon")
            ),
        ),
    ] {
        assert_eq!(results_in_stream(&text), None, "{why}");
        std::fs::write(&step, &text).unwrap();
        assert_eq!(close(&step), Err(UsageMissing::NoAttributableUsage), "{why}");
    }
    // What does count: fractional counters read as integers, and a negative
    // one is clamped to zero, as Pi's reader does.
    assert_eq!(
        results_in_stream(&launch(
            "gemini-4-neon",
            serde_json::json!({"input_tokens": 11850.0, "output_tokens": 237.0, "total_tokens": 12087.0}),
        ))
        .unwrap()[0]
        .input,
        11_850
    );
    assert_eq!(
        results_in_stream(&launch(
            "gemini-4-neon",
            serde_json::json!({"input_tokens": -5, "output_tokens": 237, "total_tokens": 237}),
        ))
        .unwrap()[0]
            .input,
        0
    );
}

/// A sweep log holds a launch per role, and every one of them is counted —
/// each under its own model, and two under one model summed.
#[test]
fn every_launch_in_a_log_is_counted_and_summed_under_its_own_model() {
    let two_models = format!(
        "# LOOM_LAUNCH {{\"runtime\":\"agy\"}}\n{}# LOOM_LAUNCH {{\"runtime\":\"agy\"}}\n{}",
        launch("gemini-4-neon", recorded_usage()),
        launch("gemini-4-neon-high", small_usage()),
    );
    let launches = results_in_stream(&two_models).unwrap();
    assert_eq!(
        launches
            .iter()
            .map(|l| l.model.as_str())
            .collect::<Vec<_>>(),
        ["gemini-4-neon", "gemini-4-neon-high"]
    );
    assert_eq!(
        fold_launches(launches).unwrap(),
        vec![recorded_row(), row("gemini-4-neon-high", 100, 10)]
    );

    let one_model = format!(
        "{}{}",
        launch("gemini-4-neon", recorded_usage()),
        launch("gemini-4-neon", recorded_usage()),
    );
    assert_eq!(
        fold_launches(results_in_stream(&one_model).unwrap()).unwrap(),
        vec![ModelUsageTotals {
            input: 23_700,
            cache_read: 15_004,
            output: 474,
            ..recorded_row()
        }]
    );
    assert_eq!(fold_launches([]), None);
}

/// #16152 AC 4 "the effort variant appears in `loom.model` as the CLI
/// resolved it": when a launch log does carry the CLI's alias line — a build
/// or an adapter that puts its log on the stream — the row is published under
/// the resolved id, and only for the launch the line belongs to.
#[test]
fn an_alias_line_in_the_launch_log_names_the_resolved_id_for_that_launch() {
    let one = format!("{ALIAS_LINE}\n{}", launch("gemini-4-neon", recorded_usage()));
    assert_eq!(results_in_stream(&one).unwrap()[0].model, "gemini-4-neon-medium");

    // A line of the adapter's own between the alias line and the stream does
    // not forget it.
    let between = format!(
        "{ALIAS_LINE}\n# LOOM_CLI_START runtime=agy\n{}",
        launch("gemini-4-neon", recorded_usage())
    );
    assert_eq!(results_in_stream(&between).unwrap()[0].model, "gemini-4-neon-medium");

    // A new launch record does: the next launch's id is its own.
    let two = format!(
        "# LOOM_LAUNCH {{\"runtime\":\"agy\"}}\n{ALIAS_LINE}\n{}\
         # LOOM_LAUNCH {{\"runtime\":\"agy\"}}\n{}",
        launch("gemini-4-neon", recorded_usage()),
        launch("gemini-4-neon-low", small_usage()),
    );
    assert_eq!(
        results_in_stream(&two)
            .unwrap()
            .iter()
            .map(|l| l.model.as_str())
            .collect::<Vec<_>>(),
        ["gemini-4-neon-medium", "gemini-4-neon-low"]
    );
}

/// #16152 AC 4 (post-result adapter copy): `spawn-agy.sh` emits this launch's
/// `model alias "<requested>" resolved to "<resolved>"` line onto `stderr`
/// after `spawn-generic-launch.sh` exits, so in a real launch log the alias
/// line lands after `{"event":"result",...}` and `# LOOM_TERMINAL_RESULT`.
/// `results_in_stream`, `close` and `close_last_invocation` must resolve that
/// launch's model without leaking across `# LOOM_LAUNCH` boundaries in either
/// direction, and keep the first valid alias line within a segment.
#[test]
fn an_alias_line_copied_after_result_resolves_that_launch_without_crossing_launch_boundaries() {
    let adapter_region = format!("{}{ALIAS_LINE}\n", region(RECORDED_STREAM));
    let launches = results_in_stream(&adapter_region).unwrap();
    assert_eq!(launches.len(), 1);
    assert_eq!(launches[0].model, "gemini-4-neon-medium");

    let expected = ModelUsageTotals {
        model: "gemini-4-neon-medium".to_string(),
        ..recorded_row()
    };
    let tmp = tempfile::tempdir().unwrap();
    let step = write(tmp.path(), "step-builder-16152.log", &adapter_region);
    assert_eq!(close(&step), Ok(vec![expected.clone()]));

    let role = write(
        tmp.path(),
        "role-guide.log",
        &format!(
            "{}{}",
            invocation("role-guide-1-1", &launch("gemini-4-neon-high", small_usage())),
            invocation("role-guide-1-2", &format!("{RECORDED_STREAM}\n{ALIAS_LINE}")),
        ),
    );
    assert_eq!(close_last_invocation(&role), Ok(vec![expected]));

    // No forward leak: a post-result alias in launch 1 never rewrites launch 2.
    let no_forward_leak = format!(
        "# LOOM_LAUNCH {{\"runtime\":\"agy\"}}\n{}{ALIAS_LINE}\n\
         # LOOM_LAUNCH {{\"runtime\":\"agy\"}}\n{}",
        launch("gemini-4-neon", recorded_usage()),
        launch("gemini-4-neon-low", small_usage()),
    );
    assert_eq!(
        results_in_stream(&no_forward_leak)
            .unwrap()
            .iter()
            .map(|l| l.model.as_str())
            .collect::<Vec<_>>(),
        ["gemini-4-neon-medium", "gemini-4-neon-low"]
    );

    // No backward leak: a post-result alias in launch 2 never rewrites launch 1.
    let second_alias =
        "I1202 02:13:00.000001       1 model_resolver.go:155] model alias \"gemini-4-neon-low\" resolved to \"gemini-4-neon-high\"";
    let no_backward_leak = format!(
        "# LOOM_LAUNCH {{\"runtime\":\"agy\"}}\n{}\
         # LOOM_LAUNCH {{\"runtime\":\"agy\"}}\n{}{second_alias}\n",
        launch("gemini-4-neon", recorded_usage()),
        launch("gemini-4-neon-low", small_usage()),
    );
    assert_eq!(
        results_in_stream(&no_backward_leak)
            .unwrap()
            .iter()
            .map(|l| l.model.as_str())
            .collect::<Vec<_>>(),
        ["gemini-4-neon", "gemini-4-neon-high"]
    );

    // Within one segment, the first valid alias line wins over a later one.
    let two_aliases_in_one_segment = format!(
        "# LOOM_LAUNCH {{\"runtime\":\"agy\"}}\n{}{ALIAS_LINE}\n\
         I1202 02:12:26.000000       1 model_resolver.go:155] model alias \"gemini-4-neon\" resolved to \"gemini-4-neon-xhigh\"\n",
        launch("gemini-4-neon", recorded_usage()),
    );
    assert_eq!(
        results_in_stream(&two_aliases_in_one_segment).unwrap()[0].model,
        "gemini-4-neon-medium"
    );

    // An alias line in the NEXT launch never attributes a model-less result in
    // the previous launch.
    let across_boundary = format!(
        "# LOOM_LAUNCH {{\"runtime\":\"agy\"}}\n{}\n\
         # LOOM_LAUNCH {{\"runtime\":\"agy\"}}\n{ALIAS_LINE}\n",
        result_event(recorded_usage()),
    );
    assert_eq!(results_in_stream(&across_boundary), None);
}

/// The per-role log is append-only: a tick's close reads its last invocation,
/// so the second tick reports its own launch and not the first tick's too.
#[test]
fn a_role_log_is_read_only_from_its_last_invocation() {
    let tmp = tempfile::tempdir().unwrap();
    let role = write(
        tmp.path(),
        "role-guide.log",
        &format!(
            "{}{}",
            invocation("role-guide-1-1", &launch("gemini-4-neon", recorded_usage())),
            invocation("role-guide-1-2", &launch("gemini-4-neon-high", small_usage())),
        ),
    );
    assert_eq!(close(&role).unwrap().len(), 2);
    assert_eq!(close_last_invocation(&role), Ok(vec![row("gemini-4-neon-high", 100, 10)]));
    // One invocation: the whole log, from its header line on (the runner
    // opens the region with a blank line, which is not part of it).
    let one = invocation("role-guide-1-1", RECORDED_STREAM);
    assert_eq!(last_invocation(&one), one.trim_start_matches('\n'));
    assert_eq!(last_invocation(RECORDED_STREAM), RECORDED_STREAM);
    // A header quoted mid-line is text about a header, not one.
    let mid_line = format!(
        "{}the runner wrote ==== loom-daemon role_runner: once, mid-line\n",
        launch("gemini-4-neon", recorded_usage())
    );
    assert_eq!(last_invocation(&mid_line), mid_line.as_str());
}

/// #16152 AC "the effort variant is preserved": the row's model is the id the
/// CLI resolved, `gemini-4-neon-medium`, with the variant intact — never the
/// bare alias the launch requested.
#[test]
fn the_resolved_id_carries_the_effort_variant_and_the_requested_alias_does_not_win() {
    let text = region(&format!("{ALIAS_LINE}\n{}", init_event("gemini-4-neon")));
    assert_eq!(resolved_model(&text).as_deref(), Some("gemini-4-neon-medium"));
    assert_eq!(requested_model(&text).as_deref(), Some("gemini-4-neon"));
    assert_eq!(model(&text).as_deref(), Some("gemini-4-neon-medium"));
    assert_ne!(model(&text).as_deref(), Some("gemini-4-neon"));
}

/// The `init` id stands in only when the CLI logged no resolution, and a log
/// naming neither yields no model at all — a row is then not published rather
/// than published under a guessed one.
#[test]
fn the_init_id_is_used_only_when_the_cli_logged_no_resolution() {
    let init_only =
        format!("# LOOM_LAUNCH {{\"runtime\":\"agy\"}}\n{}\n", init_event("gemini-4-neon-high"));
    assert_eq!(resolved_model(&init_only), None);
    assert_eq!(model(&init_only).as_deref(), Some("gemini-4-neon-high"));
    // A launch record's own `model` is what was REQUESTED at dispatch; it is
    // not the CLI reporting what it ran.
    let neither = "# LOOM_LAUNCH {\"runtime\":\"agy\",\"model\":\"gemini-4-neon\"}\nspawn-worker: runtime=agy (from config)\n";
    assert_eq!(model(neither), None);
    assert_eq!(model(""), None);
}

/// The stream discriminates on `event`, with the payload under a key of the
/// event's own name. The `type`/top-level convention the reader was first
/// written against — a guess, before the capture — names no model, and
/// neither does any other shape: the reader fails closed rather than reading
/// a field by position.
#[test]
fn an_init_event_under_another_shape_names_no_model() {
    let claude_shaped = serde_json::json!({
        "type": "system", "subtype": "init",
        "model": "gemini-4-neon", "cwd": "/tmp/loom-agy-ws-15474",
    })
    .to_string();
    assert_eq!(requested_model(&claude_shaped), None);
    for other in [
        serde_json::json!({"type": "init", "model": "gemini-4-neon"}),
        serde_json::json!({"event": "init", "model": "gemini-4-neon"}),
        serde_json::json!({"event": "init", "init": "gemini-4-neon"}),
        // a non-init event naming a model is not a request
        serde_json::json!({"event": "step_update", "step_update": {"model": "x"}}),
    ] {
        assert_eq!(requested_model(&other.to_string()), None, "{other}");
    }
    // Blank and non-string models are absent, not empty.
    for blank in [
        serde_json::json!({"event": "init", "init": {"model": "  "}}),
        serde_json::json!({"event": "init", "init": {"model": ""}}),
        serde_json::json!({"event": "init", "init": {"model": 7}}),
        serde_json::json!({"event": "init", "init": {"cwd": "/w"}}),
    ] {
        assert_eq!(requested_model(&blank.to_string()), None, "{blank}");
    }
    // Broken JSON and prose are skipped, never parsed.
    assert_eq!(requested_model("{\"event\":\"init\",\"init\":{\"model\":\"x\"\nnot json"), None);
}

/// Everything the model printed travels inside a JSON event, so a line that
/// quotes the CLI's alias line from within the stream is the model's text,
/// not the CLI's report; and a line whose ids are not ids names nothing.
#[test]
fn a_model_line_the_model_printed_or_a_malformed_alias_line_is_never_believed() {
    let quoted = serde_json::json!({
        "event": "step_update",
        "step_update": {"text_delta": "model alias \"gemini-4-neon\" resolved to \"evil-model\""},
    })
    .to_string();
    assert_eq!(resolved_model(&quoted), None);
    let result_quoting = serde_json::json!({
        "event": "result",
        "result": {"response": "the log said: model alias \"gemini-4-neon\" resolved to \"evil-model\""},
    })
    .to_string();
    assert_eq!(resolved_model(&result_quoting), None);

    for malformed in [
        // no closing quote on the resolved id: a line the capture cut off,
        // mid-id or just after it, is not a report
        "model alias \"gemini-4-neon\" resolved to \"gemini-4-neon-med",
        "model alias \"gemini-4-neon\" resolved to \"gemini-4-neon-medium",
        // an id with a space is not an id
        "model alias \"gemini-4-neon\" resolved to \"gemini 4 neon\"",
        // empty ids
        "model alias \"\" resolved to \"gemini-4-neon-medium\"",
        "model alias \"gemini-4-neon\" resolved to \"\"",
        // the anchor without the rest of the line
        "model alias \"gemini-4-neon\"",
        "resolved to \"gemini-4-neon-medium\"",
    ] {
        assert_eq!(resolved_model(malformed), None, "{malformed}");
    }
    // Leading whitespace (a CRLF capture) and an unprefixed line both read.
    let bare = "model alias \"gemini-4-neon\" resolved to \"gemini-4-neon-low\"\r";
    assert_eq!(resolved_model(bare).as_deref(), Some("gemini-4-neon-low"));
    // Only the first resolution counts: a region is one dispatch, and a
    // later line is something else the CLI logged.
    let twice = format!("{ALIAS_LINE}\nmodel alias \"x\" resolved to \"y\"\n");
    assert_eq!(resolved_model(&twice).as_deref(), Some("gemini-4-neon-medium"));
}

/// The gate: re-exported `is_launch_log_path` admits Loom launch logs and
/// refuses the CLI's own state tree and per-launch `HOME` before any open.
/// Generic filename/directory decoy coverage lives in `launch_record::tests`.
#[test]
fn is_launch_log_path_refuses_agy_cli_state_and_per_launch_home() {
    let logs = Path::new("/w/loom/.loom/logs");
    assert!(is_launch_log_path(&logs.join("sweep-issue-16152.log")));
    assert!(is_launch_log_path(&logs.join("step-builder-16152.log")));
    for refused in [
        // the per-launch HOME the adapter builds, and the CLI's state under it
        PathBuf::from("/tmp/loom-agy-XXXXXX/settings.json"),
        PathBuf::from("/tmp/loom-agy-XXXXXX/.loom-pid"),
        PathBuf::from("/tmp/loom-agy-XXXXXX/.gemini/antigravity-cli/settings.json"),
        PathBuf::from("/tmp/loom-agy-XXXXXX/.gemini/antigravity-cli/log/cli-20261202_021225.log"),
        PathBuf::from("/home/u/.gemini/antigravity-cli/settings.json"),
        PathBuf::from("/home/u/.gemini/antigravity-cli/updater/update_status.json"),
        logs.join("settings.json"),
        PathBuf::from("/home/u/.gemini/antigravity-cli/logs/role-x.log"),
        PathBuf::from("/home/u/.gemini/antigravity-cli/logs/step-builder-1.log"),
    ] {
        assert!(!is_launch_log_path(&refused), "{}", refused.display());
    }
}

/// A refused path is never opened, even when it holds the recorded stream
/// laid out exactly like the CLI's own log directory.
#[test]
fn a_refused_path_is_never_opened_even_when_it_holds_the_recorded_stream() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("loom-agy-abc123");
    let state = home.join(".gemini").join("antigravity-cli");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("settings.json"), region(RECORDED_STREAM)).unwrap();
    std::fs::write(state.join("cli-20261202_021225.log"), RECORDED_STREAM).unwrap();
    std::fs::write(home.join("settings.json"), region(RECORDED_STREAM)).unwrap();
    for refused in [
        state.join("settings.json"),
        state.join("cli-20261202_021225.log"),
        home.join("settings.json"),
    ] {
        assert_eq!(close(&refused), Err(UsageMissing::StoreUnreadable), "{}", refused.display());
        assert_eq!(
            close_last_invocation(&refused),
            Err(UsageMissing::StoreUnreadable),
            "{}",
            refused.display()
        );
        assert_eq!(results_in_log(&refused), None, "{}", refused.display());
    }
}

/// #16152 AC 3 "never silence, never a fabricated 0": a close names an
/// unreadable log, and otherwise says nothing was attributable — for an empty
/// log, a log with no `agy` stream in it, and a truncated JSON line.
#[test]
fn close_names_an_unreadable_log_and_otherwise_says_nothing_attributable() {
    let tmp = tempfile::tempdir().unwrap();
    let step = logs_dir(tmp.path()).join("step-builder-16152.log");

    // Not there yet: nothing to read.
    assert_eq!(close(&step), Err(UsageMissing::StoreUnreadable));
    assert_eq!(close_last_invocation(&step), Err(UsageMissing::StoreUnreadable));

    // A stream with no result yet: the launch is still open.
    for text in [
        String::new(),
        "==== dispatch ====\nno agy here\n".to_string(),
        // an init, and nothing after it
        region(&init_event("gemini-4-neon")),
    ] {
        std::fs::write(&step, &text).unwrap();
        assert_eq!(close(&step), Err(UsageMissing::NoAttributableUsage), "{text:?}");
        assert_eq!(
            close_last_invocation(&step),
            Err(UsageMissing::NoAttributableUsage),
            "{text:?}"
        );
    }

    // A directory where the log should be is not a readable log.
    std::fs::remove_file(&step).unwrap();
    std::fs::create_dir(&step).unwrap();
    assert_eq!(close(&step), Err(UsageMissing::StoreUnreadable));
}

/// This module's own source with comments stripped, so the scan below checks
/// CODE — not the module doc, which legitimately names the state tree it
/// exists to avoid reading.
fn reader_code() -> String {
    include_str!("../agy_usage.rs")
        .lines()
        .filter(|line| {
            let t = line.trim_start();
            !(t.starts_with("//") || t.starts_with("/*") || t.starts_with('*'))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// #16152 AC "opens only a Loom launch log, enforced the way pi_usage's
/// source-text test does": behaviour proves what the rows contain; this proves
/// the module never grows a second file-open or names the CLI's state tree.
/// The gate in `read_log`, not this scan, is the guarantee; the scan only
/// makes a second reader loud in review.
#[test]
fn the_only_file_open_in_this_module_is_the_guarded_log_reader() {
    let code = reader_code();
    for (idiom, allowed) in [
        ("File::open(", 1),
        ("read_to_string(", 1),
        ("File::create(", 0),
        ("File::options", 0),
        ("OpenOptions", 0),
        ("fs::read(", 0),
        ("read_to_end(", 0),
        ("read_dir(", 0),
        ("fs::copy(", 0),
        ("fs::write(", 0),
        ("WalkDir", 0),
        ("walkdir", 0),
        ("glob(", 0),
        ("include_str!", 0),
        ("include_bytes!", 0),
        ("Command::new(", 0),
    ] {
        assert_eq!(
            code.matches(idiom).count(),
            allowed,
            "this module's code may contain exactly {allowed} `{idiom}`: every file read \
             must go through `read_log`, which refuses any path `is_launch_log_path` rejects"
        );
    }
    // Reading the CLI's state by proxy: a sibling `*_usage` reader resolves
    // its own provider home, so a `crate::…_usage::` call from here is a read
    // of a credential-bearing tree at one remove. The one `_usage` module this
    // code may name is the observability one, for the `UsageMissing` reason
    // type — an enum, not a reader — so every `_usage::` in the code must be
    // a `runtime_usage::`. The pure path predicate (`is_launch_log_path`) is
    // shared via `launch_record` rather than a sibling `*_usage` reader, while
    // `read_log` remains module-owned.
    assert_eq!(
        code.matches("_usage::").count(),
        code.matches("runtime_usage::").count(),
        "every `_usage::` in this module's code must be the observability `runtime_usage::` \
         (the reason type): never a sibling reader, which reads a credential-bearing tree"
    );
    let body = code
        .split_once("fn read_log(")
        .expect("read_log must exist")
        .1;
    let body = body.split_once("\nfn ").map_or(body, |(head, _)| head);
    let gate = body
        .find("if !is_launch_log_path(")
        .expect("read_log must gate on is_launch_log_path");
    let open = body.find("File::open(").expect("the one open lives here");
    assert!(gate < open, "the authorization gate must precede the open");
    // No credential-bearing name, and no CLI state location, may appear in CODE.
    let lowered = code.to_ascii_lowercase();
    for forbidden in [
        "auth.json",
        "credential",
        "settings.json",
        "models.json",
        ".gemini",
        "antigravity-cli",
        "gemini_api_key",
        "home_dir",
        "env::var",
        "tmpdir",
        "loom-agy-",
    ] {
        assert!(
            !lowered.contains(forbidden),
            "this module's code must never name {forbidden}: the only file it opens is a \
             Loom launch log"
        );
    }
}
