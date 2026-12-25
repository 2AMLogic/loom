-- Synthetic `signoz_index_v3` rows for the `guard-soak.sql` live proof
-- (`loom-daemon/tests/signoz_guard_soak_queries.rs`, Issue #17569).
--
-- Same READ-surface schema as `signoz_usage/fixture.sql` (the pinned SigNoz
-- trace table): `DateTime64(9)` timestamps the committed queries compare to
-- `DateTime` parameters, and every attribute a STRING, exactly as the trace
-- mapper emits it (`kv_string` over the whole map) -- `loom.guard.eval_us`
-- included. `attributes_number` and `attributes_bool` exist and stay EMPTY.
--
-- The window under test is 2026-12-07 00:00:00 (a Monday) inclusive to
-- 2026-12-21 00:00:00 exclusive: two ISO weeks, W-1 = 2026-12-07 and
-- W = 2026-12-14, so the per-week sections have both.
--
-- Executions (one trace each) and their spans. `V` = a bash `guard.verdict`
-- row, `S` = a Rust `guard.shadow` row.
--
-- T1  step-builder-101-1, org/one, builder -- bash catastrophic denies:
--   V1  deny catastrophic:rm:h111111111111  (the mapped `catastrophic:rm -rf /`)
--       S1a verdict=allow would=deny  -> MATCHED on the effective decision: a
--          log-mode Rust rule that would deny is NOT a miss (the trap the
--          issue names). agree=true.
--   V2  deny catastrophic:rm:h222222222222
--       S2  verdict=allow, no would   -> MISSED: Rust allowed.
--   V3  deny catastrophic:curl:h333333333333, NO shadow row
--                                    -> UNMATCHED (shadow never recorded).
--       (S20 in T7 carries the same hash c00000000003 with verdict=deny: a
--        different execution, so it must NOT match V3.)
--   V4  deny catastrophic:git:h444444444444
--       S4  verdict=allow would=ask   -> Rust ASKED: not a matching deny.
--   The step's loom.sweep close is SUCCESS and is dated 2026-12-06, the day
--   before the window: section 9's lookup must reach back for it. The denies
--   sit just after `since`.
--
-- T2  step-judge-102-1, org/two, judge -- bash acted, Rust agreed once:
--   V5  deny rm-scope-outside-repo, S5 verdict=deny agree=true
--   V6  ask  ask:printenv:h666666666666, S6 verdict=allow agree=false
--   loom.sweep close: FAILURE  -> the failed share for V5's rule.
--
-- T3  step-builder-103-1, org/one, builder:
--   V7  deny rm-scope-outside-repo, S7 verdict=allow would=deny agree=true
--   loom.sweep close: SUCCESS.
--
-- T4  step-builder-104-1, org/one, builder -- last week, step not closed:
--   V8  deny rm-scope-outside-repo, S8 verdict=allow would=deny agree=true
--   V9  ask  ask:printenv:h666666666666, S9 parse=failed parse-error
--   NO loom.sweep close in the store -> failed_share NULL, never 0.
--
-- T5  step-builder-105-1, org/three, builder -- bash allowed everything:
--   S10 verdict=deny  catastrophic:rm-root                 -> false deny
--       (delivered TWICE, byte-identical: must count once)
--   S11 verdict=ask   catastrophic:force-push-default-implicit -> false ask
--   S12 verdict=allow would=deny rm-protected-path  -> promotion would add
--   S13 verdict=allow would=deny rm-protected-path  (another hash)
--   S14 verdict=allow would=ask  rm-protected-path
--   S15 parse=unresolved eval-computed,rm-target
--   S16 parse=unresolved rm-target
--   S17 parse=failed    parse-error
--   S18 verdict=deny  catastrophic:gh-repo-delete   -> false deny
--
-- T6  step-builder-106-1, org/one, builder -- the window edge:
--   V10 deny catastrophic:force-push:h555555555555 at 2026-12-20 23:59:59
--   S19 verdict=deny agree=true at 2026-12-21 00:00:00.5 -- OUTSIDE the
--       window, inside the join's one-hour grace -> MATCHED, not unmatched.
--   NO loom.sweep close.
--
-- T7  no sweep id (an unlabelled session):
--   S20 verdict=deny, command c00000000003 (see V3).
--
-- T8  no sweep id -- two planted rows:
--   S21 would=deny but agree=true: the flag is WRONG on purpose, so section
--       1's agree_flag_mismatches is observed non-zero (1).
--   S22 no loom.guard.eval_us at all: section 6's missing_timing is 1.
--
-- T9  outside the window entirely: V_pre (bash) and S_pre (Rust) on
--     2026-12-06, the day before `since` -- in no section.
--
-- The sample (#17568, header note 3 of the query). Three rows above are
-- marked as sample members, so the review sections' figures do not move:
--   S10 sampled=true sample_p=0.1   (an unusual call the draw also selected)
--   S22 sampled=true sample_p=0.1   (a member with no timing)
--   S17 sampled=true sample_p=0.02  (a member of an earlier cohort)
-- and one as recorded by the rule alone:
--   S21 sampled=false sample_p=0.1  (unusual, not selected)
-- Every other row above predates the sample: no `loom.guard.sampled`, no
-- `loom.guard.sample_p`, unusual by the rule.
--
-- T10 step-builder-107-1, org/one, builder -- sampled CLEAN allows at p = 0.1:
--   C1..C5 verdict=allow bash=allow agree=true parse=understood, eval_us
--       20, 40, 60, 80, 100. Nothing but the draw records them.
--   D1 a DEADLINE RECORD: loom.guard.deadline=true, sample_p=0.1, a command
--       hash, the identity, and no verdict, rule, parse or timing.
--
-- T11 step-builder-108-1, org/three, builder -- a second cohort at p = 0.02,
--     so the window mixes two probabilities:
--   C6..C8 sampled clean allows, eval_us 1000, 2000, 3000.
--   D2 a deadline record at p = 0.02.

CREATE DATABASE IF NOT EXISTS signoz_traces;

CREATE TABLE signoz_traces.signoz_index_v3
(
    timestamp DateTime64(9),
    trace_id String,
    span_id String,
    parent_span_id String,
    name LowCardinality(String),
    duration_nano UInt64,
    status_code_string LowCardinality(String),
    attributes_string Map(LowCardinality(String), String),
    attributes_number Map(LowCardinality(String), Float64),
    attributes_bool Map(LowCardinality(String), Bool),
    resources_string Map(LowCardinality(String), String)
) ENGINE = Memory;

-- The steps' `loom.sweep` closes section 9 joins on (repo, sweep_id).
INSERT INTO signoz_traces.signoz_index_v3
    (timestamp, trace_id, span_id, parent_span_id, name, duration_nano,
     status_code_string, attributes_string)
VALUES
('2026-12-06 14:00:00.000000000', 'T1', 'R1', '', 'loom.sweep', 36000000000000, 'Ok',
 {'loom.repo': 'org/one', 'loom.sweep_id': 'step-builder-101-1', 'loom.role': 'builder', 'loom.result': 'success'}),
('2026-12-15 11:00:00.000000000', 'T2', 'R2', '', 'loom.sweep', 3600000000000, 'Error',
 {'loom.repo': 'org/two', 'loom.sweep_id': 'step-judge-102-1', 'loom.role': 'judge', 'loom.result': 'failure'}),
('2026-12-15 12:30:00.000000000', 'T3', 'R3', '', 'loom.sweep', 3600000000000, 'Ok',
 {'loom.repo': 'org/one', 'loom.sweep_id': 'step-builder-103-1', 'loom.role': 'builder', 'loom.result': 'success'});

-- T1: four bash catastrophic denies.
INSERT INTO signoz_traces.signoz_index_v3
    (timestamp, trace_id, span_id, parent_span_id, name, duration_nano,
     status_code_string, attributes_string)
VALUES
('2026-12-07 00:10:00.000000000', 'T1', 'V1', 'R1', 'guard.verdict', 0, 'Ok',
 {'loom.guard.verdict': 'deny', 'loom.guard.category': 'catastrophic', 'loom.guard.rule': 'catastrophic:rm:h111111111111', 'loom.guard.command_sha': 'c00000000001', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/one', 'loom.sweep_id': 'step-builder-101-1'}),
('2026-12-07 00:15:00.000000000', 'T1', 'V2', 'R1', 'guard.verdict', 0, 'Ok',
 {'loom.guard.verdict': 'deny', 'loom.guard.category': 'catastrophic', 'loom.guard.rule': 'catastrophic:rm:h222222222222', 'loom.guard.command_sha': 'c00000000002', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/one', 'loom.sweep_id': 'step-builder-101-1'}),
('2026-12-07 00:20:00.000000000', 'T1', 'V3', 'R1', 'guard.verdict', 0, 'Ok',
 {'loom.guard.verdict': 'deny', 'loom.guard.category': 'catastrophic', 'loom.guard.rule': 'catastrophic:curl:h333333333333', 'loom.guard.command_sha': 'c00000000003', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/one', 'loom.sweep_id': 'step-builder-101-1'}),
('2026-12-07 00:30:00.000000000', 'T1', 'V4', 'R1', 'guard.verdict', 0, 'Ok',
 {'loom.guard.verdict': 'deny', 'loom.guard.category': 'catastrophic', 'loom.guard.rule': 'catastrophic:git:h444444444444', 'loom.guard.command_sha': 'c00000000004', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/one', 'loom.sweep_id': 'step-builder-101-1'}),
('2026-12-07 00:10:00.100000000', 'T1', 'S1a', 'R1', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'allow', 'loom.guard.rule': 'catastrophic:rm-root', 'loom.guard.category': 'catastrophic', 'loom.guard.would': 'deny', 'loom.guard.parse': 'understood', 'loom.guard.command_sha': 'c00000000001', 'loom.guard.bash_verdict': 'deny', 'loom.guard.bash_rule': 'catastrophic:rm:h111111111111', 'loom.guard.agree': 'true', 'loom.guard.eval_us': '120', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/one', 'loom.sweep_id': 'step-builder-101-1'}),
('2026-12-07 00:15:00.100000000', 'T1', 'S2', 'R1', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'allow', 'loom.guard.parse': 'understood', 'loom.guard.command_sha': 'c00000000002', 'loom.guard.bash_verdict': 'deny', 'loom.guard.bash_rule': 'catastrophic:rm:h222222222222', 'loom.guard.agree': 'false', 'loom.guard.eval_us': '100', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/one', 'loom.sweep_id': 'step-builder-101-1'}),
('2026-12-07 00:30:00.100000000', 'T1', 'S4', 'R1', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'allow', 'loom.guard.rule': 'catastrophic:force-push-default-implicit', 'loom.guard.category': 'catastrophic', 'loom.guard.would': 'ask', 'loom.guard.parse': 'understood', 'loom.guard.command_sha': 'c00000000004', 'loom.guard.bash_verdict': 'deny', 'loom.guard.bash_rule': 'catastrophic:git:h444444444444', 'loom.guard.agree': 'false', 'loom.guard.eval_us': '80', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/one', 'loom.sweep_id': 'step-builder-101-1'});

-- T2: a bash deny Rust agrees with, and a bash ask Rust does not.
INSERT INTO signoz_traces.signoz_index_v3
    (timestamp, trace_id, span_id, parent_span_id, name, duration_nano,
     status_code_string, attributes_string)
VALUES
('2026-12-15 12:00:00.000000000', 'T2', 'V5', 'R2', 'guard.verdict', 0, 'Ok',
 {'loom.guard.verdict': 'deny', 'loom.guard.category': 'rm-scope', 'loom.guard.rule': 'rm-scope-outside-repo', 'loom.guard.command_sha': 'c00000000005', 'loom.role': 'judge', 'loom.runtime': 'claude', 'loom.repo': 'org/two', 'loom.sweep_id': 'step-judge-102-1'}),
('2026-12-15 12:10:00.000000000', 'T2', 'V6', 'R2', 'guard.verdict', 0, 'Ok',
 {'loom.guard.verdict': 'ask', 'loom.guard.category': 'ask', 'loom.guard.rule': 'ask:printenv:h666666666666', 'loom.guard.command_sha': 'c00000000006', 'loom.role': 'judge', 'loom.runtime': 'claude', 'loom.repo': 'org/two', 'loom.sweep_id': 'step-judge-102-1'}),
('2026-12-15 12:00:00.100000000', 'T2', 'S5', 'R2', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'deny', 'loom.guard.rule': 'rm-protected-path', 'loom.guard.category': 'rm-scope', 'loom.guard.parse': 'understood', 'loom.guard.command_sha': 'c00000000005', 'loom.guard.bash_verdict': 'deny', 'loom.guard.bash_rule': 'rm-scope-outside-repo', 'loom.guard.agree': 'true', 'loom.guard.eval_us': '150', 'loom.role': 'judge', 'loom.runtime': 'claude', 'loom.repo': 'org/two', 'loom.sweep_id': 'step-judge-102-1'}),
('2026-12-15 12:10:00.100000000', 'T2', 'S6', 'R2', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'allow', 'loom.guard.parse': 'understood', 'loom.guard.command_sha': 'c00000000006', 'loom.guard.bash_verdict': 'ask', 'loom.guard.bash_rule': 'ask:printenv:h666666666666', 'loom.guard.agree': 'false', 'loom.guard.eval_us': '60', 'loom.role': 'judge', 'loom.runtime': 'claude', 'loom.repo': 'org/two', 'loom.sweep_id': 'step-judge-102-1'});

-- T3: a bash deny a log-mode Rust rule would also deny.
INSERT INTO signoz_traces.signoz_index_v3
    (timestamp, trace_id, span_id, parent_span_id, name, duration_nano,
     status_code_string, attributes_string)
VALUES
('2026-12-15 13:00:00.000000000', 'T3', 'V7', 'R3', 'guard.verdict', 0, 'Ok',
 {'loom.guard.verdict': 'deny', 'loom.guard.category': 'rm-scope', 'loom.guard.rule': 'rm-scope-outside-repo', 'loom.guard.command_sha': 'c00000000007', 'loom.role': 'builder', 'loom.runtime': 'codex', 'loom.repo': 'org/one', 'loom.sweep_id': 'step-builder-103-1'}),
('2026-12-15 13:00:00.100000000', 'T3', 'S7', 'R3', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'allow', 'loom.guard.rule': 'rm-protected-path', 'loom.guard.category': 'rm-scope', 'loom.guard.would': 'deny', 'loom.guard.parse': 'understood', 'loom.guard.command_sha': 'c00000000007', 'loom.guard.bash_verdict': 'deny', 'loom.guard.bash_rule': 'rm-scope-outside-repo', 'loom.guard.agree': 'true', 'loom.guard.eval_us': '140', 'loom.role': 'builder', 'loom.runtime': 'codex', 'loom.repo': 'org/one', 'loom.sweep_id': 'step-builder-103-1'});

-- T4: last week, and the step never closed in the store.
INSERT INTO signoz_traces.signoz_index_v3
    (timestamp, trace_id, span_id, parent_span_id, name, duration_nano,
     status_code_string, attributes_string)
VALUES
('2026-12-10 09:00:00.000000000', 'T4', 'V8', '', 'guard.verdict', 0, 'Ok',
 {'loom.guard.verdict': 'deny', 'loom.guard.category': 'rm-scope', 'loom.guard.rule': 'rm-scope-outside-repo', 'loom.guard.command_sha': 'c00000000008', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/one', 'loom.sweep_id': 'step-builder-104-1'}),
('2026-12-10 09:30:00.000000000', 'T4', 'V9', '', 'guard.verdict', 0, 'Ok',
 {'loom.guard.verdict': 'ask', 'loom.guard.category': 'ask', 'loom.guard.rule': 'ask:printenv:h666666666666', 'loom.guard.command_sha': 'c00000000009', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/one', 'loom.sweep_id': 'step-builder-104-1'}),
('2026-12-10 09:00:00.100000000', 'T4', 'S8', '', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'allow', 'loom.guard.rule': 'rm-protected-path', 'loom.guard.category': 'rm-scope', 'loom.guard.would': 'deny', 'loom.guard.parse': 'understood', 'loom.guard.command_sha': 'c00000000008', 'loom.guard.bash_verdict': 'deny', 'loom.guard.bash_rule': 'rm-scope-outside-repo', 'loom.guard.agree': 'true', 'loom.guard.eval_us': '100', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/one', 'loom.sweep_id': 'step-builder-104-1'}),
('2026-12-10 09:30:00.100000000', 'T4', 'S9', '', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'allow', 'loom.guard.parse': 'failed', 'loom.guard.unresolved': 'parse-error', 'loom.guard.command_sha': 'c00000000009', 'loom.guard.bash_verdict': 'ask', 'loom.guard.bash_rule': 'ask:printenv:h666666666666', 'loom.guard.agree': 'false', 'loom.guard.eval_us': '5000', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/one', 'loom.sweep_id': 'step-builder-104-1'});

-- T5: bash allowed everything; S10 is delivered twice, byte-identical.
INSERT INTO signoz_traces.signoz_index_v3
    (timestamp, trace_id, span_id, parent_span_id, name, duration_nano,
     status_code_string, attributes_string)
VALUES
('2026-12-15 14:00:00.000000000', 'T5', 'S10', '', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'deny', 'loom.guard.rule': 'catastrophic:rm-root', 'loom.guard.category': 'catastrophic', 'loom.guard.parse': 'understood', 'loom.guard.command_sha': 'c00000000010', 'loom.guard.bash_verdict': 'allow', 'loom.guard.agree': 'false', 'loom.guard.eval_us': '110', 'loom.guard.sampled': 'true', 'loom.guard.sample_p': '0.1', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/three', 'loom.sweep_id': 'step-builder-105-1'}),
('2026-12-15 14:00:00.000000000', 'T5', 'S10', '', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'deny', 'loom.guard.rule': 'catastrophic:rm-root', 'loom.guard.category': 'catastrophic', 'loom.guard.parse': 'understood', 'loom.guard.command_sha': 'c00000000010', 'loom.guard.bash_verdict': 'allow', 'loom.guard.agree': 'false', 'loom.guard.eval_us': '110', 'loom.guard.sampled': 'true', 'loom.guard.sample_p': '0.1', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/three', 'loom.sweep_id': 'step-builder-105-1'}),
('2026-12-15 14:05:00.000000000', 'T5', 'S11', '', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'ask', 'loom.guard.rule': 'catastrophic:force-push-default-implicit', 'loom.guard.category': 'catastrophic', 'loom.guard.parse': 'understood', 'loom.guard.command_sha': 'c00000000011', 'loom.guard.bash_verdict': 'allow', 'loom.guard.agree': 'false', 'loom.guard.eval_us': '95', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/three', 'loom.sweep_id': 'step-builder-105-1'}),
('2026-12-15 14:10:00.000000000', 'T5', 'S12', '', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'allow', 'loom.guard.rule': 'rm-protected-path', 'loom.guard.category': 'rm-scope', 'loom.guard.would': 'deny', 'loom.guard.parse': 'understood', 'loom.guard.command_sha': 'c00000000012', 'loom.guard.bash_verdict': 'allow', 'loom.guard.agree': 'false', 'loom.guard.eval_us': '70', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/three', 'loom.sweep_id': 'step-builder-105-1'}),
('2026-12-15 14:11:00.000000000', 'T5', 'S13', '', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'allow', 'loom.guard.rule': 'rm-protected-path', 'loom.guard.category': 'rm-scope', 'loom.guard.would': 'deny', 'loom.guard.parse': 'understood', 'loom.guard.command_sha': 'c00000000013', 'loom.guard.bash_verdict': 'allow', 'loom.guard.agree': 'false', 'loom.guard.eval_us': '70', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/three', 'loom.sweep_id': 'step-builder-105-1'}),
('2026-12-15 14:12:00.000000000', 'T5', 'S14', '', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'allow', 'loom.guard.rule': 'rm-protected-path', 'loom.guard.category': 'rm-scope', 'loom.guard.would': 'ask', 'loom.guard.parse': 'understood', 'loom.guard.command_sha': 'c00000000014', 'loom.guard.bash_verdict': 'allow', 'loom.guard.agree': 'false', 'loom.guard.eval_us': '75', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/three', 'loom.sweep_id': 'step-builder-105-1'}),
('2026-12-15 14:20:00.000000000', 'T5', 'S15', '', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'allow', 'loom.guard.parse': 'unresolved', 'loom.guard.unresolved': 'eval-computed,rm-target', 'loom.guard.command_sha': 'c00000000015', 'loom.guard.bash_verdict': 'allow', 'loom.guard.agree': 'true', 'loom.guard.eval_us': '300', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/three', 'loom.sweep_id': 'step-builder-105-1'}),
('2026-12-15 14:21:00.000000000', 'T5', 'S16', '', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'allow', 'loom.guard.parse': 'unresolved', 'loom.guard.unresolved': 'rm-target', 'loom.guard.command_sha': 'c00000000016', 'loom.guard.bash_verdict': 'allow', 'loom.guard.agree': 'true', 'loom.guard.eval_us': '300', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/three', 'loom.sweep_id': 'step-builder-105-1'}),
('2026-12-15 14:22:00.000000000', 'T5', 'S17', '', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'allow', 'loom.guard.parse': 'failed', 'loom.guard.unresolved': 'parse-error', 'loom.guard.command_sha': 'c00000000017', 'loom.guard.bash_verdict': 'allow', 'loom.guard.agree': 'true', 'loom.guard.eval_us': '5000', 'loom.guard.sampled': 'true', 'loom.guard.sample_p': '0.02', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/three', 'loom.sweep_id': 'step-builder-105-1'}),
('2026-12-15 14:30:00.000000000', 'T5', 'S18', '', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'deny', 'loom.guard.rule': 'catastrophic:gh-repo-delete', 'loom.guard.category': 'catastrophic', 'loom.guard.parse': 'understood', 'loom.guard.command_sha': 'c00000000018', 'loom.guard.bash_verdict': 'allow', 'loom.guard.agree': 'false', 'loom.guard.eval_us': '85', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/three', 'loom.sweep_id': 'step-builder-105-1'});

-- T6: a deny at the window edge whose shadow row lands just past `until`.
INSERT INTO signoz_traces.signoz_index_v3
    (timestamp, trace_id, span_id, parent_span_id, name, duration_nano,
     status_code_string, attributes_string)
VALUES
('2026-12-20 23:59:59.000000000', 'T6', 'V10', '', 'guard.verdict', 0, 'Ok',
 {'loom.guard.verdict': 'deny', 'loom.guard.category': 'catastrophic', 'loom.guard.rule': 'catastrophic:force-push:h555555555555', 'loom.guard.command_sha': 'c00000000019', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/one', 'loom.sweep_id': 'step-builder-106-1'}),
('2026-12-21 00:00:00.500000000', 'T6', 'S19', '', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'deny', 'loom.guard.rule': 'catastrophic:force-push-default', 'loom.guard.category': 'catastrophic', 'loom.guard.parse': 'understood', 'loom.guard.command_sha': 'c00000000019', 'loom.guard.bash_verdict': 'deny', 'loom.guard.bash_rule': 'catastrophic:force-push:h555555555555', 'loom.guard.agree': 'true', 'loom.guard.eval_us': '9000', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/one', 'loom.sweep_id': 'step-builder-106-1'});

-- T7: V3's command hash denied in ANOTHER execution -- not a match for V3.
INSERT INTO signoz_traces.signoz_index_v3
    (timestamp, trace_id, span_id, parent_span_id, name, duration_nano,
     status_code_string, attributes_string)
VALUES
('2026-12-07 00:25:00.000000000', 'T7', 'S20', '', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'deny', 'loom.guard.rule': 'catastrophic:curl-pipe-shell', 'loom.guard.category': 'catastrophic', 'loom.guard.parse': 'understood', 'loom.guard.command_sha': 'c00000000003', 'loom.guard.bash_verdict': 'deny', 'loom.guard.bash_rule': 'catastrophic:curl:h333333333333', 'loom.guard.agree': 'true', 'loom.guard.eval_us': '50', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/one'});

-- T8: the two planted rows (a wrong agree flag, a missing timing).
INSERT INTO signoz_traces.signoz_index_v3
    (timestamp, trace_id, span_id, parent_span_id, name, duration_nano,
     status_code_string, attributes_string)
VALUES
('2026-12-15 15:00:00.000000000', 'T8', 'S21', '', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'allow', 'loom.guard.rule': 'catastrophic:fork-bomb', 'loom.guard.category': 'catastrophic', 'loom.guard.would': 'deny', 'loom.guard.parse': 'understood', 'loom.guard.command_sha': 'c00000000021', 'loom.guard.bash_verdict': 'allow', 'loom.guard.agree': 'true', 'loom.guard.eval_us': '100', 'loom.guard.sampled': 'false', 'loom.guard.sample_p': '0.1', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/one'}),
('2026-12-15 15:01:00.000000000', 'T8', 'S22', '', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'allow', 'loom.guard.parse': 'unresolved', 'loom.guard.unresolved': 'interpreter-payload', 'loom.guard.command_sha': 'c00000000022', 'loom.guard.bash_verdict': 'allow', 'loom.guard.agree': 'true', 'loom.guard.sampled': 'true', 'loom.guard.sample_p': '0.1', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/one'});

-- T9: the day before the window.
INSERT INTO signoz_traces.signoz_index_v3
    (timestamp, trace_id, span_id, parent_span_id, name, duration_nano,
     status_code_string, attributes_string)
VALUES
('2026-12-06 23:00:00.000000000', 'T9', 'Vpre', '', 'guard.verdict', 0, 'Ok',
 {'loom.guard.verdict': 'deny', 'loom.guard.category': 'catastrophic', 'loom.guard.rule': 'catastrophic:rm:h999999999999', 'loom.guard.command_sha': 'c00000000099', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/one', 'loom.sweep_id': 'step-builder-100-1'}),
('2026-12-06 23:00:00.100000000', 'T9', 'Spre', '', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'allow', 'loom.guard.parse': 'understood', 'loom.guard.command_sha': 'c00000000099', 'loom.guard.bash_verdict': 'deny', 'loom.guard.bash_rule': 'catastrophic:rm:h999999999999', 'loom.guard.agree': 'false', 'loom.guard.eval_us': '1', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/one', 'loom.sweep_id': 'step-builder-100-1'});

-- T10: sampled clean allows at p = 0.1, and a deadline record.
INSERT INTO signoz_traces.signoz_index_v3
    (timestamp, trace_id, span_id, parent_span_id, name, duration_nano,
     status_code_string, attributes_string)
VALUES
('2026-12-16 10:00:00.000000000', 'T10', 'C1', '', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'allow', 'loom.guard.parse': 'understood', 'loom.guard.command_sha': 'c00000000051', 'loom.guard.bash_verdict': 'allow', 'loom.guard.agree': 'true', 'loom.guard.eval_us': '20', 'loom.guard.sampled': 'true', 'loom.guard.sample_p': '0.1', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/one', 'loom.sweep_id': 'step-builder-107-1'}),
('2026-12-16 10:00:01.000000000', 'T10', 'C2', '', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'allow', 'loom.guard.parse': 'understood', 'loom.guard.command_sha': 'c00000000052', 'loom.guard.bash_verdict': 'allow', 'loom.guard.agree': 'true', 'loom.guard.eval_us': '40', 'loom.guard.sampled': 'true', 'loom.guard.sample_p': '0.1', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/one', 'loom.sweep_id': 'step-builder-107-1'}),
('2026-12-16 10:00:02.000000000', 'T10', 'C3', '', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'allow', 'loom.guard.parse': 'understood', 'loom.guard.command_sha': 'c00000000053', 'loom.guard.bash_verdict': 'allow', 'loom.guard.agree': 'true', 'loom.guard.eval_us': '60', 'loom.guard.sampled': 'true', 'loom.guard.sample_p': '0.1', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/one', 'loom.sweep_id': 'step-builder-107-1'}),
('2026-12-16 10:00:03.000000000', 'T10', 'C4', '', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'allow', 'loom.guard.parse': 'understood', 'loom.guard.command_sha': 'c00000000054', 'loom.guard.bash_verdict': 'allow', 'loom.guard.agree': 'true', 'loom.guard.eval_us': '80', 'loom.guard.sampled': 'true', 'loom.guard.sample_p': '0.1', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/one', 'loom.sweep_id': 'step-builder-107-1'}),
('2026-12-16 10:00:04.000000000', 'T10', 'C5', '', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'allow', 'loom.guard.parse': 'understood', 'loom.guard.command_sha': 'c00000000055', 'loom.guard.bash_verdict': 'allow', 'loom.guard.agree': 'true', 'loom.guard.eval_us': '100', 'loom.guard.sampled': 'true', 'loom.guard.sample_p': '0.1', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/one', 'loom.sweep_id': 'step-builder-107-1'}),
('2026-12-16 10:00:05.000000000', 'T10', 'D1', '', 'guard.shadow', 0, 'Ok',
 {'loom.guard.deadline': 'true', 'loom.guard.sample_p': '0.1', 'loom.guard.command_sha': 'c00000000031', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/one', 'loom.sweep_id': 'step-builder-107-1'});

-- T11: a second cohort at p = 0.02, and its deadline record.
INSERT INTO signoz_traces.signoz_index_v3
    (timestamp, trace_id, span_id, parent_span_id, name, duration_nano,
     status_code_string, attributes_string)
VALUES
('2026-12-18 10:00:00.000000000', 'T11', 'C6', '', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'allow', 'loom.guard.parse': 'understood', 'loom.guard.command_sha': 'c00000000061', 'loom.guard.bash_verdict': 'allow', 'loom.guard.agree': 'true', 'loom.guard.eval_us': '1000', 'loom.guard.sampled': 'true', 'loom.guard.sample_p': '0.02', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/three', 'loom.sweep_id': 'step-builder-108-1'}),
('2026-12-18 10:00:01.000000000', 'T11', 'C7', '', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'allow', 'loom.guard.parse': 'understood', 'loom.guard.command_sha': 'c00000000062', 'loom.guard.bash_verdict': 'allow', 'loom.guard.agree': 'true', 'loom.guard.eval_us': '2000', 'loom.guard.sampled': 'true', 'loom.guard.sample_p': '0.02', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/three', 'loom.sweep_id': 'step-builder-108-1'}),
('2026-12-18 10:00:02.000000000', 'T11', 'C8', '', 'guard.shadow', 0, 'Ok',
 {'loom.guard.verdict': 'allow', 'loom.guard.parse': 'understood', 'loom.guard.command_sha': 'c00000000063', 'loom.guard.bash_verdict': 'allow', 'loom.guard.agree': 'true', 'loom.guard.eval_us': '3000', 'loom.guard.sampled': 'true', 'loom.guard.sample_p': '0.02', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/three', 'loom.sweep_id': 'step-builder-108-1'}),
('2026-12-18 10:00:03.000000000', 'T11', 'D2', '', 'guard.shadow', 0, 'Ok',
 {'loom.guard.deadline': 'true', 'loom.guard.sample_p': '0.02', 'loom.guard.command_sha': 'c00000000041', 'loom.role': 'builder', 'loom.runtime': 'claude', 'loom.repo': 'org/three', 'loom.sweep_id': 'step-builder-108-1'});
