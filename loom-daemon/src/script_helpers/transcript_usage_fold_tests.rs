//! `message.id` dedupe regression tests (issue #8186, fixed by #9303).

use super::*;
use crate::script_helpers::sweep_experiment::sum_transcript_usage;

/// One streamed assistant message written as three chunks that share
/// `msg_A` (identical cumulative usage, as measured on real transcripts), a
/// second message `msg_B` whose chunks *grow*, and one id-less record.
fn streamed_transcript() -> String {
    let chunk = |id: &str, ts: &str, input: i64, output: i64, read: i64, w5: i64, w1: i64| {
        serde_json::json!({"type": "assistant", "timestamp": ts, "message": {
            "model": "claude-opus-5", "id": id, "usage": {
                "input_tokens": input, "output_tokens": output,
                "cache_read_input_tokens": read,
                "cache_creation_input_tokens": w5 + w1,
                "cache_creation": {"ephemeral_5m_input_tokens": w5,
                                   "ephemeral_1h_input_tokens": w1}}}})
        .to_string()
    };
    [
        chunk("msg_A", "2026-09-28T01:00:00Z", 10, 100, 1000, 5, 50),
        chunk("msg_A", "2026-09-28T01:00:01Z", 10, 100, 1000, 5, 50),
        chunk("msg_A", "2026-09-28T01:00:02Z", 10, 100, 1000, 5, 50),
        chunk("msg_B", "2026-09-28T01:01:00Z", 3, 7, 0, 0, 0),
        chunk("msg_B", "2026-09-28T01:01:01Z", 3, 40, 0, 0, 0),
        r#"{"message":{"model":"claude-opus-5","usage":{"input_tokens":1,"output_tokens":1}}}"#
            .to_string(),
    ]
    .join("\n")
}

#[test]
fn repeated_message_id_chunks_count_once_at_their_maximum() {
    let mut fold = UsageFold::default();
    fold.add_text(&streamed_transcript());
    assert_eq!(fold.blocks, 6, "every block is seen");
    let rows = fold.rows();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    // msg_A once + msg_B at its max + the id-less record.
    assert_eq!(row.input, 10 + 3 + 1);
    assert_eq!(row.output, 100 + 40 + 1);
    assert_eq!(row.cache_read, 1000);
    assert_eq!(row.cache_write_5m, 5);
    assert_eq!(row.cache_write_1h, 50);
    assert_eq!(fold.first_timestamp.as_deref(), Some("2026-09-28T01:00:00Z"));
    assert_eq!(fold.last_timestamp.as_deref(), Some("2026-09-28T01:01:01Z"));
}

#[test]
fn both_shared_readers_dedupe_and_still_reconcile() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent-x.jsonl");
    std::fs::write(&path, streamed_transcript()).unwrap();

    let mut fold = UsageFold::default();
    fold.add_text(&std::fs::read_to_string(&path).unwrap());
    let rows = fold.rows();
    let grouped: i64 = rows
        .iter()
        .map(|r| r.input + r.output + r.cache_read + r.cache_write_5m + r.cache_write_1h)
        .sum();
    assert_eq!(grouped, 14 + 141 + 1000 + 55, "deduped, not summed per chunk");

    let flat = sum_transcript_usage(&path);
    assert_eq!(flat.usage_blocks, 6);
    assert_eq!(flat.input_tokens, 14);
    assert_eq!(flat.output_tokens, 141);
    assert_eq!(flat.cache_read_input_tokens, 1000);
    assert_eq!(flat.cache_creation_input_tokens, 55);
    assert_eq!(flat.model.as_deref(), Some("claude-opus-5"));
}

#[test]
fn merge_rows_adds_matching_tuples() {
    let mut fold = UsageFold::default();
    fold.add_text(&streamed_transcript());
    let mut totals = BTreeMap::new();
    merge_rows(&mut totals, fold.rows());
    merge_rows(&mut totals, fold.rows());
    let merged: Vec<_> = totals.into_values().collect();
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].input, 28);
}

#[test]
fn model_usage_totals_serde_is_backward_compatible() {
    let legacy = r#"{
        "model": "claude-opus-5",
        "speed": "standard",
        "service_tier": "standard",
        "input": 100,
        "cache_read": 200,
        "cache_write_5m": 300,
        "cache_write_1h": 400,
        "output": 50
    }"#;
    let decoded: ModelUsageTotals = serde_json::from_str(legacy).unwrap();
    assert_eq!(decoded.model, "claude-opus-5");
    assert_eq!(decoded.turn_count, 0);
    assert_eq!(decoded.first_turn_cache_read, None);
    assert_eq!(decoded.first_turn_cache_write, None);
    assert_eq!(decoded.first_turn_at, None);
    assert!(!decoded.cache_write_ttl_measured);

    // Zero/None/false new fields are omitted when serializing so wire shapes stay compact.
    let encoded = serde_json::to_value(&decoded).unwrap();
    let obj = encoded.as_object().unwrap();
    for key in [
        "turn_count",
        "first_turn_cache_read",
        "first_turn_cache_write",
        "first_turn_at",
        "cache_write_ttl_measured",
    ] {
        assert!(!obj.contains_key(key), "default field {key} must be omitted: {obj:?}");
    }
}

#[test]
fn first_turn_cache_is_chronological_across_out_of_order_files_and_deduped_chunks() {
    // Later transcript folded first (e.g. arbitrary read_dir or UUID sort order).
    let later_transcript = concat!(
        r#"{"type":"assistant","timestamp":"2026-12-07T02:05:00Z","message":{"id":"m_late","model":"claude-opus-5","usage":{"input_tokens":5,"output_tokens":20,"cache_read_input_tokens":90000,"cache_creation":{"ephemeral_5m_input_tokens":2000,"ephemeral_1h_input_tokens":0}}}}"#,
        "\n",
    );
    // Earlier transcript has a streamed turn-1 message whose second chunk grows cache counters.
    let earlier_transcript = concat!(
        r#"{"type":"assistant","timestamp":"2026-12-07T02:00:00Z","message":{"id":"m_first","model":"claude-opus-5","usage":{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":12000,"cache_creation":{"ephemeral_5m_input_tokens":10000,"ephemeral_1h_input_tokens":0}}}}"#,
        "\n",
        r#"{"type":"assistant","timestamp":"2026-12-07T02:00:01Z","message":{"id":"m_first","model":"claude-opus-5","usage":{"input_tokens":10,"output_tokens":40,"cache_read_input_tokens":12000,"cache_creation":{"ephemeral_5m_input_tokens":35000,"ephemeral_1h_input_tokens":0}}}}"#,
        "\n",
    );

    // Case A: single UsageFold receiving files out of chronological order.
    let mut single_fold = UsageFold::default();
    single_fold.add_text(later_transcript);
    single_fold.add_text(earlier_transcript);
    let rows = single_fold.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].turn_count, 2, "streamed chunks deduped to 2 turns");
    assert_eq!(rows[0].first_turn_cache_read, Some(12_000));
    assert_eq!(rows[0].first_turn_cache_write, Some(35_000));
    assert!(rows[0].cache_write_ttl_measured);

    // Case B: separate UsageFolds merged via merge_rows in reverse chronological order.
    let mut fold_late = UsageFold::default();
    fold_late.add_text(later_transcript);
    let mut fold_early = UsageFold::default();
    fold_early.add_text(earlier_transcript);
    let mut totals = BTreeMap::new();
    merge_rows(&mut totals, fold_late.rows());
    merge_rows(&mut totals, fold_early.rows());
    let merged: Vec<_> = totals.into_values().collect();
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].turn_count, 2);
    assert_eq!(merged[0].first_turn_cache_read, Some(12_000));
    assert_eq!(merged[0].first_turn_cache_write, Some(35_000));
    assert!(merged[0].cache_write_ttl_measured);
}

#[test]
fn flat_only_nonzero_cache_write_clears_ttl_measured_flag() {
    let mut fold = UsageFold::default();
    fold.add_text(concat!(
        r#"{"type":"assistant","timestamp":"2026-12-07T03:00:00Z","message":{"id":"m1","model":"claude-opus-5","usage":{"input_tokens":10,"output_tokens":10,"cache_creation":{"ephemeral_5m_input_tokens":500,"ephemeral_1h_input_tokens":0}}}}"#,
        "\n",
        r#"{"type":"assistant","timestamp":"2026-12-07T03:01:00Z","message":{"id":"m2","model":"claude-opus-5","usage":{"input_tokens":10,"output_tokens":10,"cache_creation_input_tokens":0}}}"#,
        "\n",
    ));
    let rows = fold.rows();
    assert!(
        rows[0].cache_write_ttl_measured,
        "zero-write flat turn does not taint measured TTL"
    );

    fold.add_text(
        r#"{"type":"assistant","timestamp":"2026-12-07T03:02:00Z","message":{"id":"m3","model":"claude-opus-5","usage":{"input_tokens":10,"output_tokens":10,"cache_creation_input_tokens":700}}}"#,
    );
    let rows = fold.rows();
    assert!(
        !rows[0].cache_write_ttl_measured,
        "non-zero flat fallback write taints measured TTL so prompt_cache_ttl is omitted"
    );
}
