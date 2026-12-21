-- Guard soak review (Issue #17569, part of #17177): the switch-over gates of
-- #17242 and the per-rule review the operator's 2026-12-07 addendum asked
-- for (item 4), read from the two spans the destructive-command guards
-- already export. Nothing here judges the soak; it lays out the rows.
--
-- STATUS: vocabulary-guarded by `loom-daemon/tests/signoz_trial_artifacts.rs`
-- (every span name and attribute below must still be emitted by the daemon
-- and forwarded by the gateway's span keep_keys), and all eleven statements
-- are executed verbatim against the pinned
-- `clickhouse/clickhouse-server:25.12.5` by
-- `loom-daemon/tests/signoz_guard_soak_queries.rs` in CI. Not yet run
-- against the live store.
--
-- Source: `signoz_traces.signoz_index_v3`, two instant spans, both children
-- of the step's execution trace and never carrying the command, a path or a
-- reason text (defaults/docs/guard-hooks.md, "Verdict telemetry" and "Rust
-- guard shadow"):
--
--   guard.verdict  the BASH guard's record, one per ask or deny it enforced
--                  (`loom.guard.verdict` is `ask` or `deny` here).
--   guard.shadow   the RUST guard's record, written ONLY for a call it would
--                  act on, could not fully read, or disagrees with bash
--                  about. A clean allow both engines agree on writes
--                  nothing, and every bash ask or deny has a shadow row
--                  when the shadow ran.
--
-- Five things make this family easy to query WRONGLY, each returning a
-- plausible number instead of an error:
--
--   1. EVERY span attribute is an OTLP string, so all of them, `eval_us`
--      included, are read from `attributes_string` and converted. A
--      subscript into `attributes_number` returns 0 on every row.
--
--   2. Two different "Rust decisions" exist and the gates do not use the
--      same one. `loom.guard.verdict` on a shadow row is what Rust ENFORCES
--      today; while rules ship in `log` mode that is `allow` for nearly
--      every call, and what a fired log-mode rule would do is in
--      `loom.guard.would`. The EFFECTIVE decision is the enforced one when
--      it is not `allow`, else `would`, else `allow`: what Rust would
--      enforce once its firing rule is promoted. #17242's false-deny gate
--      is on the ENFORCED decision (section 2); agreement, the missed-
--      catastrophic gate and the promotion figures are on the EFFECTIVE one
--      (sections 1, 3, 4, 5 and 10). A query that compared bash's deny with
--      `loom.guard.verdict` alone reports as missed every catastrophic deny
--      whose Rust rule is still in log mode.
--
--   3. The shadow population is UNUSUAL calls only. The recording rule
--      above means there is no row for an agreed clean allow, so the store
--      has no count of evaluated calls: a missing shadow row is not a Rust
--      allow (the shadow may not have run at all), and the latency and
--      parse sections describe the recorded calls, not the fleet. Until
--      #17568 records a sample of all evaluated calls, sections 6, 7 and 8
--      are triage lists, not rates: none of them prints a share, because
--      the denominator does not exist yet.
--
--   4. Rule ids are MAPPED, and the two engines do not share them. Both
--      spans carry a rule through the same mapping (a command-derived or
--      regex suffix becomes its leading word plus `h` and a 12-hex sha256),
--      but bash tags a catastrophic pattern `catastrophic:<pattern>` while
--      the Rust rule is `catastrophic:rm-root`. So "per rule" is per engine
--      (sections 9 and 10), and the two spans join on the EXECUTION and the
--      COMMAND HASH, `(trace_id, loom.guard.command_sha)`, never on rule.
--
--   5. Absence is not zero. A bash deny can have no shadow row; a denied
--      step can have no `loom.sweep` close in the store yet (still running,
--      or exported late). Both are counted beside the figures they could
--      have lowered, and a share over no closed step is NULL, never 0.
--
-- Delivery is at least once, so every statement de-duplicates on the span
-- identity `(trace_id, span_id)` before counting (both spans derive that id
-- from name, instant, pid and command hash, so a replayed record is the same
-- id rather than a new one).
--
-- Parameters (ClickHouse query parameters):
--   since   DateTime lower bound on span start, inclusive
--   until   DateTime upper bound on span start, exclusive
--
-- Trace retention on the trial is 7 days (retention.sql); a window older
-- than that returns only what retention has not yet deleted.
--
-- Run every statement in one pass:
--
--   docker compose --env-file /absolute/private/signoz.env \
--     -f pours/deployment/compose.yaml exec -T \
--     loom-signoz-telemetrystore-clickhouse-0-0 \
--     clickhouse-client --multiquery \
--       --param_since='2026-12-14 00:00:00' --param_until='2026-12-21 00:00:00' \
--     < guard-soak.sql
--
-- `loom-daemon telemetry-query --sql-file <path> --param since=... --param
-- until=...` runs ONE statement through the telemetry reader, so paste it
-- one numbered section at a time.

-- 0. Preflight: did the spans arrive, and over what traffic? Run this FIRST.
--    Two of the four gates pass on a zero, and a zero over an empty store is
--    indistinguishable from a zero over a healthy soak. `rows` is de-duplicated
--    spans, `executions` the distinct traces, `steps` the distinct
--    `loom.sweep_id` values (an interactive session has none).
SELECT name AS span,
       count() AS rows,
       uniqExact(trace_id) AS executions,
       uniqExactIf(sweep_id, sweep_id != '') AS steps,
       uniqExactIf(repo, repo != '') AS repos,
       uniqExactIf(role, role != '') AS roles,
       min(ts) AS first_seen,
       max(ts) AS last_seen
FROM (
    SELECT name, trace_id,
           any(timestamp) AS ts,
           any(attributes_string['loom.sweep_id']) AS sweep_id,
           any(attributes_string['loom.repo']) AS repo,
           any(attributes_string['loom.role']) AS role
    FROM signoz_traces.signoz_index_v3
    WHERE name IN ('guard.verdict', 'guard.shadow')
      AND timestamp >= {since:DateTime}
      AND timestamp < {until:DateTime}
    GROUP BY name, trace_id, span_id
)
GROUP BY span
ORDER BY span;

-- 1. Agreement: every shadow row by bash's verdict and Rust's EFFECTIVE
--    decision. This is what shadow mode exists to measure, and it is the
--    population every other shadow section is a slice of. `agree` is the
--    daemon's own flag for the same comparison; `agree_flag_mismatches`
--    must be 0, and a non-zero value means the daemon's definition of
--    agreement has moved and this file's `effective` is stale.
SELECT bash_verdict,
       rust_effective,
       multiIf(bash_verdict = rust_effective, 'agree',
               bash_verdict = 'allow', 'Rust would act, bash allowed',
               rust_effective = 'allow', 'bash acted, Rust allowed',
               'both acted, differently') AS agreement,
       count() AS calls,
       uniqExact(command_sha) AS hashes,
       countIf(agree != if(bash_verdict = rust_effective, 'true', 'false')) AS agree_flag_mismatches
FROM (
    SELECT trace_id, span_id,
           any(if(attributes_string['loom.guard.verdict'] != 'allow',
                  attributes_string['loom.guard.verdict'],
                  if(attributes_string['loom.guard.would'] != '',
                     attributes_string['loom.guard.would'], 'allow'))) AS rust_effective,
           any(attributes_string['loom.guard.bash_verdict']) AS bash_verdict,
           any(attributes_string['loom.guard.agree']) AS agree,
           any(attributes_string['loom.guard.command_sha']) AS command_sha
    FROM signoz_traces.signoz_index_v3
    WHERE name = 'guard.shadow'
      AND timestamp >= {since:DateTime}
      AND timestamp < {until:DateTime}
    GROUP BY trace_id, span_id
)
GROUP BY bash_verdict, rust_effective
ORDER BY bash_verdict, rust_effective;

-- 2. False denies, the #17242 gate ON THE ENFORCED DECISION: Rust already
--    asks or denies (`loom.guard.verdict`) where bash allowed. The gate
--    passes when this returns no rows, "unless a person reading that row
--    says Rust is right" -- so each row is one command hash to look up, with
--    the rule that fired and where. A log-mode rule that would deny is NOT
--    here: that is section 3.
SELECT rust_rule,
       category,
       repo,
       role,
       runtime,
       verdict AS rust_enforced,
       command_sha,
       count() AS calls,
       uniqExactIf(sweep_id, sweep_id != '') AS steps,
       min(ts) AS first_seen,
       max(ts) AS last_seen
FROM (
    SELECT trace_id, span_id,
           any(timestamp) AS ts,
           any(attributes_string['loom.guard.verdict']) AS verdict,
           any(attributes_string['loom.guard.rule']) AS rust_rule,
           any(attributes_string['loom.guard.category']) AS category,
           any(attributes_string['loom.guard.bash_verdict']) AS bash_verdict,
           any(attributes_string['loom.guard.command_sha']) AS command_sha,
           any(attributes_string['loom.role']) AS role,
           any(attributes_string['loom.repo']) AS repo,
           any(attributes_string['loom.runtime']) AS runtime,
           any(attributes_string['loom.sweep_id']) AS sweep_id
    FROM signoz_traces.signoz_index_v3
    WHERE name = 'guard.shadow'
      AND timestamp >= {since:DateTime}
      AND timestamp < {until:DateTime}
    GROUP BY trace_id, span_id
)
WHERE bash_verdict = 'allow'
  AND verdict IN ('ask', 'deny')
GROUP BY rust_rule, category, repo, role, runtime, verdict, command_sha
ORDER BY calls DESC, rust_rule, repo, role, command_sha;

-- 3. What promotion would add: a log-mode rule fired (`loom.guard.would` is
--    ask or deny) where bash allowed, so nothing stopped the call today.
--    Each row is friction a promotion of that rule would introduce; read it
--    beside section 9's fires for the bash rule that covers the same
--    command. Not part of the false-deny gate: Rust enforces nothing here.
SELECT rust_rule,
       category,
       would,
       repo,
       role,
       runtime,
       command_sha,
       count() AS calls,
       uniqExactIf(sweep_id, sweep_id != '') AS steps,
       min(ts) AS first_seen,
       max(ts) AS last_seen
FROM (
    SELECT trace_id, span_id,
           any(timestamp) AS ts,
           any(attributes_string['loom.guard.verdict']) AS verdict,
           any(attributes_string['loom.guard.rule']) AS rust_rule,
           any(attributes_string['loom.guard.category']) AS category,
           any(attributes_string['loom.guard.would']) AS would,
           any(attributes_string['loom.guard.bash_verdict']) AS bash_verdict,
           any(attributes_string['loom.guard.command_sha']) AS command_sha,
           any(attributes_string['loom.role']) AS role,
           any(attributes_string['loom.repo']) AS repo,
           any(attributes_string['loom.runtime']) AS runtime,
           any(attributes_string['loom.sweep_id']) AS sweep_id
    FROM signoz_traces.signoz_index_v3
    WHERE name = 'guard.shadow'
      AND timestamp >= {since:DateTime}
      AND timestamp < {until:DateTime}
    GROUP BY trace_id, span_id
)
WHERE bash_verdict = 'allow'
  AND verdict = 'allow'
  AND would IN ('ask', 'deny')
GROUP BY rust_rule, category, would, repo, role, runtime, command_sha
ORDER BY calls DESC, rust_rule, repo, role, command_sha;

-- 4. Missed catastrophic commands, the #17242 gate, in counts: every bash
--    DENY in the `catastrophic` category, by whether a shadow row for the
--    same execution and command hash has Rust's EFFECTIVE decision as deny.
--    `rust_denied` is a match (a log-mode catastrophic rule that `would`
--    deny counts, since that is what Rust enforces once promoted).
--    `rust_disagreed` is a deny whose shadow row says Rust asked or allowed,
--    and `no_shadow_row` a deny with no shadow row at all: the Rust guard
--    may not have run, or its record was lost. The two are kept apart
--    because they have different fixes; the gate fails on either being
--    non-zero, and section 5 lists them.
--    The shadow side is read one hour either side of the window so a deny at
--    the window edge is not misreported: the shadow row is written moments
--    after the verdict, and the execution and hash still have to match.
WITH bash AS (
    SELECT trace_id, span_id,
           any(attributes_string['loom.guard.command_sha']) AS command_sha
    FROM signoz_traces.signoz_index_v3
    WHERE name = 'guard.verdict'
      AND timestamp >= {since:DateTime}
      AND timestamp < {until:DateTime}
      AND attributes_string['loom.guard.verdict'] = 'deny'
      AND attributes_string['loom.guard.category'] = 'catastrophic'
    GROUP BY trace_id, span_id
),
shadow AS (
    SELECT trace_id, span_id,
           any(attributes_string['loom.guard.command_sha']) AS command_sha,
           any(if(attributes_string['loom.guard.verdict'] != 'allow',
                  attributes_string['loom.guard.verdict'],
                  if(attributes_string['loom.guard.would'] != '',
                     attributes_string['loom.guard.would'], 'allow'))) AS rust_effective
    FROM signoz_traces.signoz_index_v3
    WHERE name = 'guard.shadow'
      AND timestamp >= {since:DateTime} - INTERVAL 1 HOUR
      AND timestamp < {until:DateTime} + INTERVAL 1 HOUR
    GROUP BY trace_id, span_id
),
rust_deny AS (
    SELECT DISTINCT trace_id, command_sha FROM shadow WHERE rust_effective = 'deny'
),
rust_any AS (
    SELECT trace_id, command_sha
    FROM shadow
    GROUP BY trace_id, command_sha
)
SELECT count() AS catastrophic_denies,
       countIf(d.trace_id != '') AS rust_denied,
       countIf(d.trace_id = '' AND a.trace_id != '') AS rust_disagreed,
       countIf(d.trace_id = '' AND a.trace_id = '') AS no_shadow_row
FROM bash AS b
LEFT JOIN rust_deny AS d ON b.trace_id = d.trace_id AND b.command_sha = d.command_sha
LEFT JOIN rust_any AS a ON b.trace_id = a.trace_id AND b.command_sha = a.command_sha;

-- 5. Missed catastrophic commands, the rows: every bash catastrophic deny
--    that is not matched (section 4's `rust_disagreed` and `no_shadow_row`),
--    with the command hash to look up and what Rust said instead.
WITH bash AS (
    SELECT trace_id, span_id,
           any(timestamp) AS ts,
           any(attributes_string['loom.guard.rule']) AS bash_rule,
           any(attributes_string['loom.guard.command_sha']) AS command_sha,
           any(attributes_string['loom.role']) AS role,
           any(attributes_string['loom.repo']) AS repo,
           any(attributes_string['loom.runtime']) AS runtime,
           any(attributes_string['loom.sweep_id']) AS sweep_id
    FROM signoz_traces.signoz_index_v3
    WHERE name = 'guard.verdict'
      AND timestamp >= {since:DateTime}
      AND timestamp < {until:DateTime}
      AND attributes_string['loom.guard.verdict'] = 'deny'
      AND attributes_string['loom.guard.category'] = 'catastrophic'
    GROUP BY trace_id, span_id
),
shadow AS (
    SELECT trace_id, span_id,
           any(attributes_string['loom.guard.rule']) AS rust_rule,
           any(attributes_string['loom.guard.command_sha']) AS command_sha,
           any(if(attributes_string['loom.guard.verdict'] != 'allow',
                  attributes_string['loom.guard.verdict'],
                  if(attributes_string['loom.guard.would'] != '',
                     attributes_string['loom.guard.would'], 'allow'))) AS rust_effective
    FROM signoz_traces.signoz_index_v3
    WHERE name = 'guard.shadow'
      AND timestamp >= {since:DateTime} - INTERVAL 1 HOUR
      AND timestamp < {until:DateTime} + INTERVAL 1 HOUR
    GROUP BY trace_id, span_id
),
rust_deny AS (
    SELECT DISTINCT trace_id, command_sha FROM shadow WHERE rust_effective = 'deny'
),
rust_any AS (
    -- The strongest Rust answer for that command in that execution, for
    -- the rows below: deny > ask > allow.
    SELECT trace_id, command_sha,
           argMax(rust_rule, rust_effective != 'allow') AS rust_rule,
           max(multiIf(rust_effective = 'deny', 3, rust_effective = 'ask', 2, 1)) AS rust_rank
    FROM shadow
    GROUP BY trace_id, command_sha
)
SELECT b.ts AS denied_at,
       b.trace_id AS trace_id,
       b.command_sha AS command_sha,
       b.bash_rule AS bash_rule,
       b.repo AS repo,
       b.role AS role,
       b.runtime AS runtime,
       b.sweep_id AS sweep_id,
       multiIf(a.trace_id = '', 'no shadow row',
               a.rust_rank = 2, 'Rust asked',
               'Rust allowed') AS outcome,
       if(a.trace_id = '', '', a.rust_rule) AS rust_rule
FROM bash AS b
LEFT JOIN rust_deny AS d ON b.trace_id = d.trace_id AND b.command_sha = d.command_sha
LEFT JOIN rust_any AS a ON b.trace_id = a.trace_id AND b.command_sha = a.command_sha
WHERE d.trace_id = ''
ORDER BY denied_at, trace_id, command_sha;

-- 6. Latency of the Rust evaluation, `loom.guard.eval_us` (the guard's own
--    timing of `evaluate_with`, not process start, which #17242 measures on
--    a crew host outside the span): p50, p99 and max over the RECORDED calls
--    that carry a timing; `missing_timing` counts the recorded calls that do
--    not, and they stay out of the quantiles. Recorded calls are the unusual
--    ones (header note 3), so this is the tail over calls that fired a rule
--    or disagreed, not the fleet distribution: it can show a slow
--    evaluation, and cannot show the gate's p99 over all evaluated calls
--    until #17568 lands.
SELECT count() AS calls,
       countIf(eval_us = 0) AS missing_timing,
       quantileExactIf(0.5)(eval_us, eval_us > 0) AS eval_p50_us,
       quantileExactIf(0.99)(eval_us, eval_us > 0) AS eval_p99_us,
       max(eval_us) AS eval_max_us
FROM (
    SELECT trace_id, span_id,
           any(toUInt64OrZero(attributes_string['loom.guard.eval_us'])) AS eval_us
    FROM signoz_traces.signoz_index_v3
    WHERE name = 'guard.shadow'
      AND timestamp >= {since:DateTime}
      AND timestamp < {until:DateTime}
    GROUP BY trace_id, span_id
);

-- 7. Parse status of the RECORDED calls: `understood`, `unresolved` (a
--    construct the parser could not resolve) and `failed`. Counts, not
--    shares: the "under 1% of evaluated calls" gate needs the number of
--    evaluated calls, which the store does not have until #17568 lands, and
--    a share of recorded rows would read as a near-100% failure rate simply
--    because clean allows are not recorded. `hashes` is how many distinct
--    commands stand behind each status.
SELECT parse,
       count() AS calls,
       uniqExact(command_sha) AS hashes,
       min(ts) AS first_seen,
       max(ts) AS last_seen
FROM (
    SELECT trace_id, span_id,
           any(timestamp) AS ts,
           any(attributes_string['loom.guard.parse']) AS parse,
           any(attributes_string['loom.guard.command_sha']) AS command_sha
    FROM signoz_traces.signoz_index_v3
    WHERE name = 'guard.shadow'
      AND timestamp >= {since:DateTime}
      AND timestamp < {until:DateTime}
    GROUP BY trace_id, span_id
)
GROUP BY parse
ORDER BY calls DESC, parse;

-- 8. The constructs behind non-`understood` rows, by frequency: the
--    triage list for "every failure has been triaged". `unresolved` carries
--    the crate's construct classes comma-separated, and a `failed` parse
--    carries `parse-error`; a call with two unresolved classes counts once
--    under each, so the rows here sum to more than section 7's non-
--    `understood` calls.
SELECT parse,
       construct_class,
       count() AS calls,
       uniqExact(command_sha) AS hashes,
       min(ts) AS first_seen,
       max(ts) AS last_seen
FROM (
    SELECT trace_id, span_id,
           any(timestamp) AS ts,
           any(attributes_string['loom.guard.parse']) AS parse,
           any(attributes_string['loom.guard.unresolved']) AS unresolved,
           any(attributes_string['loom.guard.command_sha']) AS command_sha
    FROM signoz_traces.signoz_index_v3
    WHERE name = 'guard.shadow'
      AND timestamp >= {since:DateTime}
      AND timestamp < {until:DateTime}
    GROUP BY trace_id, span_id
)
ARRAY JOIN splitByChar(',', unresolved) AS construct_class
WHERE construct_class != ''
GROUP BY parse, construct_class
ORDER BY calls DESC, construct_class;

-- 9. Bash rules per week (addendum item 4, the enforcing side): for each
--    `guard.verdict` rule and ISO week (Monday, UTC), how often it fired and
--    how it decided, then the share of steps that FAILED after one of its
--    denies. A step is one `loom.sweep_id`; its close is the step's
--    `loom.sweep` span, joined on repository and `loom.sweep_id`, and it
--    failed when `loom.result` is `failure`. `steps_closed` is the honest
--    denominator: a step still running or not yet exported has no close in
--    the store and is left out (`steps_with_deny - steps_closed`), and a
--    share over no closed step is NULL. A step denied by two rules counts
--    under both. `sample_hashes` is up to ten command hashes to inspect.
--    There is no workaround column: the workaround signal (addendum item 2)
--    is not recorded yet.
WITH bash AS (
    SELECT toStartOfWeek(ts, 1, 'UTC') AS week,
           verdict, rule, category, command_sha, repo, sweep_id
    FROM (
        SELECT trace_id, span_id,
               any(timestamp) AS ts,
               any(attributes_string['loom.guard.verdict']) AS verdict,
               any(attributes_string['loom.guard.rule']) AS rule,
               any(attributes_string['loom.guard.category']) AS category,
               any(attributes_string['loom.guard.command_sha']) AS command_sha,
               any(attributes_string['loom.repo']) AS repo,
               any(attributes_string['loom.sweep_id']) AS sweep_id
        FROM signoz_traces.signoz_index_v3
        WHERE name = 'guard.verdict'
          AND timestamp >= {since:DateTime}
          AND timestamp < {until:DateTime}
        GROUP BY trace_id, span_id
    )
),
step_close AS (
    -- A step denied inside the window may have started before it, so the
    -- close is looked up from two days before `since` with no upper bound.
    SELECT repo, sweep_id,
           any(result) AS result
    FROM (
        SELECT trace_id, span_id,
               any(attributes_string['loom.repo']) AS repo,
               any(attributes_string['loom.sweep_id']) AS sweep_id,
               any(attributes_string['loom.result']) AS result
        FROM signoz_traces.signoz_index_v3
        WHERE name = 'loom.sweep'
          AND timestamp >= {since:DateTime} - INTERVAL 2 DAY
        GROUP BY trace_id, span_id
    )
    WHERE repo != '' AND sweep_id != ''
    GROUP BY repo, sweep_id
),
denied_steps AS (
    SELECT week, rule, repo, sweep_id
    FROM bash
    WHERE verdict = 'deny' AND sweep_id != ''
    GROUP BY week, rule, repo, sweep_id
),
step_outcomes AS (
    SELECT week, rule,
           count() AS steps_with_deny,
           countIf(c.result != '') AS steps_closed,
           countIf(c.result = 'failure') AS steps_failed
    FROM denied_steps AS d
    LEFT JOIN step_close AS c ON d.repo = c.repo AND d.sweep_id = c.sweep_id
    GROUP BY week, rule
)
SELECT week,
       rule AS bash_rule,
       any(category) AS category,
       count() AS fires,
       countIf(verdict = 'ask') AS asks,
       countIf(verdict = 'deny') AS denies,
       uniqExact(command_sha) AS hashes,
       uniqExactIf(sweep_id, sweep_id != '') AS steps,
       coalesce(o.steps_with_deny, 0) AS steps_with_deny,
       coalesce(o.steps_closed, 0) AS steps_closed,
       coalesce(o.steps_failed, 0) AS steps_failed,
       round(coalesce(o.steps_failed, 0) / nullIf(o.steps_closed, 0), 3) AS failed_share,
       arraySort(groupUniqArray(10)(command_sha)) AS sample_hashes
FROM bash
LEFT JOIN step_outcomes AS o ON bash.week = o.week AND bash.rule = o.rule
GROUP BY week, rule, o.steps_with_deny, o.steps_closed, o.steps_failed
ORDER BY week, fires DESC, rule;

-- 10. Rust rules per week (addendum item 4, the shadow side): for each rule
--    that fired on a shadow row, how often, what Rust enforces today
--    (`enforced_asks`, `enforced_denies`), what a log-mode firing would do
--    (`would_asks`, `would_denies`), and whether bash's verdict on the same
--    call equals Rust's effective decision (`agreed` / `disagreed`, the
--    daemon's `loom.guard.agree`). `bash_rules` is how bash tagged the same
--    calls when it acted -- the only mapping between the two engines' rule
--    ids the store carries. A rule with many `would_denies` and many
--    `disagreed` is one bash does not catch: promoting it is new friction,
--    and section 3 lists its hashes. Rows without a rule (a bare parse
--    problem or disagreement) are not a rule's and are not here.
SELECT toStartOfWeek(ts, 1, 'UTC') AS week,
       rust_rule,
       any(category) AS category,
       count() AS fires,
       countIf(verdict = 'ask') AS enforced_asks,
       countIf(verdict = 'deny') AS enforced_denies,
       countIf(would = 'ask') AS would_asks,
       countIf(would = 'deny') AS would_denies,
       countIf(agree = 'true') AS agreed,
       countIf(agree = 'false') AS disagreed,
       uniqExact(command_sha) AS hashes,
       arraySort(groupUniqArray(10)(command_sha)) AS sample_hashes,
       arraySort(groupUniqArrayIf(10)(bash_rule, bash_rule != '')) AS bash_rules
FROM (
    SELECT trace_id, span_id,
           any(timestamp) AS ts,
           any(attributes_string['loom.guard.verdict']) AS verdict,
           any(attributes_string['loom.guard.rule']) AS rust_rule,
           any(attributes_string['loom.guard.category']) AS category,
           any(attributes_string['loom.guard.would']) AS would,
           any(attributes_string['loom.guard.bash_rule']) AS bash_rule,
           any(attributes_string['loom.guard.agree']) AS agree,
           any(attributes_string['loom.guard.command_sha']) AS command_sha
    FROM signoz_traces.signoz_index_v3
    WHERE name = 'guard.shadow'
      AND timestamp >= {since:DateTime}
      AND timestamp < {until:DateTime}
    GROUP BY trace_id, span_id
)
WHERE rust_rule != ''
GROUP BY week, rust_rule
ORDER BY week, fires DESC, rust_rule;
