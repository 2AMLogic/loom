use super::*;
use std::path::PathBuf;

/// The lines a pooled `agy` 1.5.18 launch is **recorded** to have written
/// (https://github.com/2AMLogic/loom/issues/15474#issuecomment-7206255449,
/// 2026-11-27), transcribed — not a capture: no host this reader was built on
/// had the binary. The `init` event's recorded fields are `model`, `cwd`,
/// `permission_mode` and `tools` (60 entries there; two stand in here). Its
/// `"type":"init"` discriminator is the stream-json convention, not a recorded
/// fact — see `an_init_event_under_another_discriminator_names_no_model`.
fn init_event(model: &str) -> String {
    serde_json::json!({
        "type": "init",
        "model": model,
        "cwd": "/tmp/loom-agy-ws-15474",
        "permission_mode": "request-review",
        "tools": ["read_file", "run_command"],
    })
    .to_string()
}

/// The CLI's own log line, verbatim from the record, under the Go-log prefix
/// shape the same record shows for another of the CLI's lines
/// (`auto_updater.go:285] …`).
const ALIAS_LINE: &str =
    "2026/11/27 00:02:43 model.go:212] model alias \"gemini-4-neon\" resolved to \"gemini-4-neon-medium\"";

/// A step's dispatch region as the daemon writes it: the runner's header,
/// the launch record, the CLI's own log, then its stream.
fn region(model: &str) -> String {
    format!(
        "==== loom-daemon dispatch: 2026-11-27 sweep_id=step-builder-42-1 item=42 step=builder ====\n\
         # LOOM_RUNTIME_RESOLVED runtime=agy\n\
         # LOOM_LAUNCH {{\"schema\":1,\"runtime\":\"agy\",\"tap\":\"agy\",\"model\":\"{model}\",\"credentialSource\":\"pool\",\"credentialProvider\":\"gemini\",\"credentialAccount\":\"pilot\",\"usage\":\"none\",\"billing\":\"not-measured\"}}\n\
         # LOOM_CLI_START runtime=agy\n\
         {ALIAS_LINE}\n\
         {}\n",
        init_event(model),
    )
}

fn logs_dir(root: &Path) -> PathBuf {
    let dir = root.join(".loom").join("logs");
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// #16152 AC "the effort variant is preserved": the row's model is the id the
/// CLI resolved, `gemini-4-neon-medium`, with the variant intact — never the
/// bare alias the launch requested.
#[test]
fn the_resolved_id_carries_the_effort_variant_and_the_requested_alias_does_not_win() {
    let text = region("gemini-4-neon");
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

/// The `init` event's name is recorded; its discriminator is not. A record
/// under any other shape names no model — the reader fails closed rather
/// than reading a field by position.
#[test]
fn an_init_event_under_another_discriminator_names_no_model() {
    let claude_shaped = serde_json::json!({
        "type": "system", "subtype": "init",
        "model": "gemini-4-neon", "cwd": "/tmp/loom-agy-ws-15474",
    })
    .to_string();
    assert_eq!(requested_model(&claude_shaped), None);
    let no_type = serde_json::json!({"model": "gemini-4-neon"}).to_string();
    assert_eq!(requested_model(&no_type), None);
    // Blank and non-string models are absent, not empty.
    for blank in [
        r#"{"type":"init","model":"  "}"#,
        r#"{"type":"init","model":""}"#,
        r#"{"type":"init","model":7}"#,
        r#"{"type":"init","cwd":"/w"}"#,
    ] {
        assert_eq!(requested_model(blank), None, "{blank}");
    }
    // Broken JSON and prose are skipped, never parsed.
    assert_eq!(requested_model("{\"type\":\"init\",\"model\":\"x\"\nnot json"), None);
}

/// Everything the model printed travels inside a JSON event, so a line that
/// quotes the CLI's alias line from within the stream is the model's text,
/// not the CLI's report; and a line whose ids are not ids names nothing.
#[test]
fn a_model_line_the_model_printed_or_a_malformed_alias_line_is_never_believed() {
    let quoted = serde_json::json!({
        "type": "text",
        "text": "model alias \"gemini-4-neon\" resolved to \"evil-model\"",
    })
    .to_string();
    assert_eq!(resolved_model(&quoted), None);
    let result_quoting = serde_json::json!({
        "type": "result",
        "result": "the log said: model alias \"gemini-4-neon\" resolved to \"evil-model\"",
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

/// The gate: every Loom launch log shape is admitted, and the CLI's own state
/// tree, the operator's, and every decoy is refused before any open.
#[test]
fn is_launch_log_path_admits_every_loom_launch_log_and_refuses_the_cli_state_and_decoys() {
    let logs = Path::new("/w/loom/.loom/logs");
    for accepted in [
        "sweep-issue-16152.log",
        "role-curator.log",
        "role-judge_2.log",
        "step-builder-16152.log",
        "step-judge-7.log",
        "step-champion_promote-16152.log",
        "step-champion_merge-7.log",
    ] {
        assert!(is_launch_log_path(&logs.join(accepted)), "{accepted}");
    }
    for refused in [
        // the per-launch HOME the adapter builds, and the CLI's state under it
        PathBuf::from("/tmp/loom-agy-XXXXXX/settings.json"),
        PathBuf::from("/tmp/loom-agy-XXXXXX/.loom-pid"),
        PathBuf::from("/tmp/loom-agy-XXXXXX/.gemini/antigravity-cli/settings.json"),
        PathBuf::from("/home/u/.gemini/antigravity-cli/settings.json"),
        PathBuf::from("/home/u/.gemini/antigravity-cli/updater/update_status.json"),
        // right directory, wrong name
        logs.join("settings.json"),
        logs.join("sweep-issue-.log"),
        logs.join("sweep-issue-12a.log"),
        logs.join("role-.log"),
        logs.join("step-builder.log"),
        logs.join("step-builder-.log"),
        logs.join("step--1.log"),
        logs.join("step-builder-x.log"),
        logs.join("step-builder-1.log.bak"),
        logs.join("step-builder-1.jsonl"),
        logs.join("role-../../x.log"),
        logs.join("step-..-1.log"),
        logs.join("daemon.log"),
        // right name, wrong directory
        PathBuf::from("/w/loom/logs/step-builder-1.log"),
        PathBuf::from("/w/loom/.loom/step-builder-1.log"),
        PathBuf::from("/home/u/.gemini/antigravity-cli/logs/role-x.log"),
        PathBuf::from("/home/u/.gemini/antigravity-cli/logs/step-builder-1.log"),
    ] {
        assert!(!is_launch_log_path(&refused), "{}", refused.display());
    }
}

/// A refused path is never opened, even when it holds a readable stream laid
/// out exactly like the CLI's own state directory.
#[test]
fn a_refused_path_is_never_opened_even_when_it_holds_a_valid_stream() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("loom-agy-abc123");
    let state = home.join(".gemini").join("antigravity-cli");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("settings.json"), region("gemini-4-neon")).unwrap();
    std::fs::write(home.join("settings.json"), region("gemini-4-neon")).unwrap();
    for refused in [state.join("settings.json"), home.join("settings.json")] {
        assert_eq!(close(&refused), Err(UsageMissing::StoreUnreadable), "{}", refused.display());
    }
}

/// #16152 AC "never silence, never a fabricated 0": a close names an
/// unreadable log, and otherwise says nothing was attributable — for an empty
/// log, a truncated JSON line, and a log holding the recorded stream alike.
/// No path returns a row.
#[test]
fn close_names_an_unreadable_log_and_otherwise_says_nothing_attributable() {
    let tmp = tempfile::tempdir().unwrap();
    let logs = logs_dir(tmp.path());
    let step = logs.join("step-builder-16152.log");

    // Not there yet: nothing to read.
    assert_eq!(close(&step), Err(UsageMissing::StoreUnreadable));

    for text in [
        String::new(),
        "==== dispatch ====\nno agy here\n".to_string(),
        // a result line cut off mid-object
        format!("{}\n{{\"type\":\"result\",\"usage\":{{\"input_to", region("gemini-4-neon")),
        region("gemini-4-neon"),
    ] {
        std::fs::write(&step, &text).unwrap();
        assert_eq!(close(&step), Err(UsageMissing::NoAttributableUsage), "{text:?}");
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
    // a `runtime_usage::`. This module owns its gate outright for that reason.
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
