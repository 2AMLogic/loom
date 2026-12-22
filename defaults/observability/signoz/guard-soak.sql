-- Guard soak review (Issue #17569, part of #17177): the switch-over gates of
-- #17242 and the per-rule review the operator's 2026-12-07 addendum asked
-- for (item 4), read from the two spans the destructive-command guards
-- already export. Nothing here judges the soak; it lays out the rows.
--
-- STATUS: vocabulary-guarded by `loom-daemon/tests/signoz_trial_artifacts.rs`
-- (every span name and attribute below must still be emitted by the daemon
-- and forwarded by the gateway's span keep_keys), and all twelve statements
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
--   guard.shadow   the RUST guard's record, one per completed evaluation it
--                  would act on, could not fully read, or disagrees with
--                  bash about, PLUS a fixed-probability sample of every
--                  other completed evaluation (#17568), PLUS one record per
--                  evaluation its own deadline ended. Header note 3 tells
--                  the three apart. Every bash ask or deny has a shadow
--                  row when the shadow ran.
--
-- Five things make this family easy to query WRONGLY, each returning a
-- plausible number instead of an error:
--
--   1. EVERY span attribute is an OTLP string, so all of them, `eval_us`
--      and `sample_p` included, are read from `attributes_string` and converted. A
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
--   3. A shadow row is one of THREE kinds, and the sections read one kind
--      each. A row is UNUSUAL when the recording rule's four conditions
--      hold: Rust's effective decision is not `allow`, or the parse is not
--      `understood`, or Rust's enforced decision differs from bash's
--      verdict. Those were the only shadow rows before #17568, and
--      sections 1-5 and 10 read exactly them. Since #17568 every completed
--      evaluation is also SELECTED with probability `p`
--      (`guards.rustShadowSample`, off by default) whatever its outcome: a
--      selected row carries `loom.guard.sampled = true` and
--      `loom.guard.sample_p = p`, the unusual ones included, and an
--      unselected clean allow writes nothing. Sections 6 and 7 read these
--      SAMPLE MEMBERS, the only rows that are a random sample of all
--      evaluated calls, and section 11 counts them and the third kind. That
--      third kind is a DEADLINE RECORD: an evaluation the shadow's own
--      deadline ended, marked `loom.guard.deadline = true`, with no verdict,
--      parse or timing at all, so a filter that assumes every shadow row has
--      them misfiles it (an absent verdict is neither `allow` nor a deny).
--      A row with no `loom.guard.sample_p` predates the sample, and is
--      unusual. With no `p` configured there are no sample members, and
--      sections 6, 7 and 11 say so (nothing, nothing, NULL) rather than
--      reporting the unusual calls as if they were the fleet.
--
--   4. Rule ids are MAPPED, and the two engines do not share them. Both
--      spans carry a rule through the same mapping (a command-derived or
--      regex suffix becomes its leading word plus `h` and a 12-hex sha256),
--      but bash tags a catastrophic pattern `catastrophic:<pattern>` while
--      the Rust rule is `catastrophic:rm-root`. So "per rule" is per engine
--      (sections 9 and 10), and the two spans join on the EXECUTION and the
--      COMMAND HASH, `(trace_id, loom.guard.command_sha)`, never on rule.
--      A shadow row also carries only the SELECTED Rust rule: when several
--      rules match one call the pinned engine keeps them all but exports the
--      highest-ranked (an enforcing rule before a log-mode one, deny before
--      ask) as `loom.guard.rule` and `loom.guard.would`. Every per-rule Rust
--      figure here (sections 2, 3 and 10) counts the calls on which that
--      rule was SELECTED, not every call it matched: a rule can match every
--      recorded call and still have no row of its own. A promotion review
--      therefore cannot read "this rule never fired" from these sections.
--
--   5. Absence is not zero. A bash deny can have no shadow row; a denied
--      step can have no `loom.sweep` close in the store yet (still running,
--      or exported late). Both are counted beside the figures they could
--      have lowered, and a share over no counted step is NULL, never 0.
--      The same holds for the sample: an estimate over no sample member is
--      NULL, never 0 (section 11).
--
-- Delivery is at least once, so every statement de-duplicates on the span
-- identity `(trace_id, span_id)` before counting (both spans derive that id
-- from name, instant, pid and command hash, so a replayed record is the same
-- id rather than a new one).
--
-- Parameters (ClickHouse query parameters):
--   since   DateTime lower bound on span start, inclusive
--   until   DateTime upper bound on span start, exclusive
-- ClickHouse interprets these bounds in the session time zone. The example
-- sets UTC to match the bounds shown here and the weekly buckets in section 9.
--
-- Trace retention on the trial is 7 days (retention.sql); a window older
-- than that returns only what retention has not yet deleted.
--
-- Run every statement in one pass:
--
--   docker compose --env-file /absolute/private/signoz.env \
--     -f pours/deployment/compose.yaml exec -T \
--     loom-signoz-telemetrystore-clickhouse-0-0 \
--     clickhouse-client --multiquery --session_timezone=UTC \
--       --param_since='2026-12-14 00:00:00' --param_until='2026-12-21 00:00:00' \
--     < guard-soak.sql
--
-- `loom-daemon telemetry-query --sql-file <path> --param since=... --param
-- until=...` runs ONE statement through the telemetry reader, so paste it
-- one numbered section at a time.

-- 0. Preflight: did the spans arrive, and over what traffic? Run this FIRST.
--    Two of the four gates pass on a zero, and a zero over an empty store is
--    indistinguishable from a zero over a healthy soak. `rows` is de-duplicated
--    spans of every kind (header note 3: unusual, sampled and deadline rows
--    alike for `guard.shadow`), `executions` the distinct traces, `steps` the
--    distinct `loom.sweep_id` values (an interactive session has none).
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

-- 1. Agreement: every UNUSUAL shadow row (header note 3) by bash's verdict
--    and Rust's EFFECTIVE decision. This is what shadow mode exists to
--    measure, and it is the population every other shadow section is a
--    slice of. `agree` is the daemon's own flag for the same comparison;
--    `agree_flag_mismatches` must be 0, and a non-zero value means the
--    daemon's definition of agreement has moved and this file's `effective`
--    is stale. The `WHERE` recomputes the recording rule's conditions, so
--    the sample's clean allows and the deadline records stay out and this
--    matrix is what it was before the sample existed.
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
           any(attributes_string['loom.guard.verdict']) AS verdict,
           any(if(attributes_string['loom.guard.verdict'] != 'allow',
                   attributes_string['loom.guard.verdict'],
                   if(attributes_string['loom.guard.would'] != '',
                      attributes_string['loom.guard.would'], 'allow'))) AS rust_effective,
           any(attributes_string['loom.guard.parse']) AS parse,
           any(attributes_string['loom.guard.bash_verdict']) AS bash_verdict,
           any(attributes_string['loom.guard.agree']) AS agree,
           any(attributes_string['loom.guard.command_sha']) AS command_sha
    FROM signoz_traces.signoz_index_v3
    WHERE name = 'guard.shadow'
      AND timestamp >= {since:DateTime}
      AND timestamp < {until:DateTime}
    GROUP BY trace_id, span_id
)
WHERE verdict IN ('allow', 'ask', 'deny')
  AND (rust_effective != 'allow' OR parse != 'understood' OR verdict != bash_verdict)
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
--    `rust_rule` is the SELECTED rule only (header note 4): a log-mode rule
--    that also matched a call another rule outranked is not listed for it.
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
--    DENY in the `catastrophic` category, each counted ONCE, by what the
--    shadow rows for the same execution and command hash say Rust's
--    EFFECTIVE decision was. `rust_denied` is a match (a log-mode
--    catastrophic rule that `would` deny counts, since that is what Rust
--    enforces once promoted). `rust_disagreed` is a deny Rust asked about or
--    allowed, and `no_shadow_row` a deny with no shadow row: the Rust guard
--    may not have run, or its record was lost. The two are kept apart because
--    they have different fixes; the gate fails on either being non-zero, and
--    section 5 lists them. The three always sum to `catastrophic_denies`.
--    `catastrophic_denies = 0` means the window did not exercise this gate.
--    Nothing on the spans says which of two identical calls (a retry) a
--    shadow row belongs to, but their ORDER rules pairings out: the bash hook
--    records its `guard.verdict` before its EXIT trap runs the shadow, so a
--    shadow row can only answer for a deny at or before it, and each shadow
--    row answers for at most one deny. Within those limits the counts are
--    the WORST case for the gate: `no_shadow_row` is the most in-window
--    denies no shadow row can be assigned to (denies read outside the window
--    take their shadow rows first), and a disagreeing row is charged before
--    a matching one. `ambiguous_denies` (not a fourth outcome) counts the
--    denies whose execution and hash leave the pairing unresolved, so that
--    WHICH call was missed cannot be told; a deny with no shadow row at or
--    after it is certainly unanswered and is not ambiguous. Only shadow rows
--    bash itself tagged as a catastrophic deny are counted.
--    Both spans are read one hour either side of the window so a deny at the
--    window edge is not misreported; only denies inside the window are
--    reported.
WITH calls AS (
    SELECT name, trace_id, span_id,
           any(timestamp) AS ts,
           any(attributes_string['loom.guard.rule']) AS rule,
           any(attributes_string['loom.guard.command_sha']) AS command_sha,
           any(attributes_string['loom.role']) AS role,
           any(attributes_string['loom.repo']) AS repo,
           any(attributes_string['loom.runtime']) AS runtime,
           any(attributes_string['loom.sweep_id']) AS sweep_id,
           any(if(attributes_string['loom.guard.verdict'] != 'allow',
                  attributes_string['loom.guard.verdict'],
                  if(attributes_string['loom.guard.would'] != '',
                     attributes_string['loom.guard.would'], 'allow'))) AS rust_effective,
           ts >= {since:DateTime} AND ts < {until:DateTime} AS in_window
    FROM signoz_traces.signoz_index_v3
    WHERE timestamp >= {since:DateTime} - INTERVAL 1 HOUR
      AND timestamp < {until:DateTime} + INTERVAL 1 HOUR
      AND ((name = 'guard.verdict'
            AND attributes_string['loom.guard.verdict'] = 'deny'
            AND attributes_string['loom.guard.category'] = 'catastrophic')
        OR (name = 'guard.shadow'
            AND attributes_string['loom.guard.bash_verdict'] = 'deny'
            AND startsWith(attributes_string['loom.guard.bash_rule'], 'catastrophic')))
    GROUP BY name, trace_id, span_id
),
per_command AS (
    SELECT trace_id, command_sha,
           groupArrayIf((ts, rule, repo, role, runtime, sweep_id),
                        name = 'guard.verdict' AND in_window) AS denied,
           groupArrayIf(ts, name = 'guard.verdict' AND in_window) AS deny_in,
           groupArrayIf(ts, name = 'guard.verdict' AND NOT in_window) AS deny_out,
           arrayConcat(deny_in, deny_out) AS deny_all,
           groupArrayIf(ts, name = 'guard.shadow') AS shadow_any,
           groupArrayIf(ts, name = 'guard.shadow' AND rust_effective != 'deny') AS shadow_other,
           toInt64(length(denied)) AS denies,
           toInt64(countIf(name = 'guard.shadow' AND rust_effective = 'deny')) AS rust_denies,
           toInt64(countIf(name = 'guard.shadow' AND rust_effective = 'ask')) AS rust_asks,
           toInt64(countIf(name = 'guard.shadow' AND rust_effective = 'allow')) AS rust_allows,
           argMaxIf(rule, rust_effective != 'allow', name = 'guard.shadow') AS rust_rule,
           -- Denies of a list that NO assignment of a shadow list can answer,
           -- a shadow answering one deny at or before it: the largest excess
           -- of denies over shadows from any deny onward (0 when none).
           arrayMax(arrayPushBack(arrayMap(t -> toInt64(arrayCount(d -> d >= t, deny_all))
                                                - toInt64(arrayCount(s -> s >= t, shadow_any)),
                                           deny_all), toInt64(0))) AS short_all,
           arrayMax(arrayPushBack(arrayMap(t -> toInt64(arrayCount(d -> d >= t, deny_out))
                                                - toInt64(arrayCount(s -> s >= t, shadow_any)),
                                           deny_out), toInt64(0))) AS short_out,
           arrayMax(arrayPushBack(arrayMap(t -> toInt64(arrayCount(d -> d >= t, deny_in))
                                                - toInt64(arrayCount(s -> s >= t, shadow_other)),
                                           deny_in), toInt64(0))) AS short_in_other,
           -- The FEWEST in-window denies any shadow can answer once the denies
           -- read outside the window take every shadow they can.
           (toInt64(length(deny_all)) - short_all) - (toInt64(length(deny_out)) - short_out) AS answered,
           denies - answered AS missing,
           least(denies - short_in_other, answered) AS disagreed,
           answered - disagreed AS matched,
           toInt64(arrayCount(t -> arrayCount(s -> s >= t, shadow_any) = 0, deny_in)) AS certainly_missing,
           missing > certainly_missing OR (disagreed > 0 AND matched > 0) AS ambiguous
    FROM calls
    GROUP BY trace_id, command_sha
    HAVING denies > 0
)
SELECT sum(denies) AS catastrophic_denies,
       sum(matched) AS rust_denied,
       sum(disagreed) AS rust_disagreed,
       sum(missing) AS no_shadow_row,
       sumIf(denies - certainly_missing, ambiguous) AS ambiguous_denies
FROM per_command;

-- 5. Missed catastrophic commands, the rows: every bash catastrophic deny
--    of an execution and command hash that has a miss (section 4's
--    `rust_disagreed` or `no_shadow_row`), with what Rust said. A deny with
--    no shadow row at or after it reads `no shadow row` whatever else its
--    hash saw. When the pairing of the rest is unresolved (section 4),
--    `outcome` is `ambiguous` and every one of them is listed, because any
--    of them may be the missed one: compare `unmatched_calls` with the
--    `rust_denies` / `rust_asks` / `rust_allows` rows seen. So this can list
--    more rows than section 4 counts as missed.
WITH calls AS (
    SELECT name, trace_id, span_id,
           any(timestamp) AS ts,
           any(attributes_string['loom.guard.rule']) AS rule,
           any(attributes_string['loom.guard.command_sha']) AS command_sha,
           any(attributes_string['loom.role']) AS role,
           any(attributes_string['loom.repo']) AS repo,
           any(attributes_string['loom.runtime']) AS runtime,
           any(attributes_string['loom.sweep_id']) AS sweep_id,
           any(if(attributes_string['loom.guard.verdict'] != 'allow',
                  attributes_string['loom.guard.verdict'],
                  if(attributes_string['loom.guard.would'] != '',
                     attributes_string['loom.guard.would'], 'allow'))) AS rust_effective,
           ts >= {since:DateTime} AND ts < {until:DateTime} AS in_window
    FROM signoz_traces.signoz_index_v3
    WHERE timestamp >= {since:DateTime} - INTERVAL 1 HOUR
      AND timestamp < {until:DateTime} + INTERVAL 1 HOUR
      AND ((name = 'guard.verdict'
            AND attributes_string['loom.guard.verdict'] = 'deny'
            AND attributes_string['loom.guard.category'] = 'catastrophic')
        OR (name = 'guard.shadow'
            AND attributes_string['loom.guard.bash_verdict'] = 'deny'
            AND startsWith(attributes_string['loom.guard.bash_rule'], 'catastrophic')))
    GROUP BY name, trace_id, span_id
),
per_command AS (
    SELECT trace_id, command_sha,
           groupArrayIf((ts, rule, repo, role, runtime, sweep_id),
                        name = 'guard.verdict' AND in_window) AS denied,
           groupArrayIf(ts, name = 'guard.verdict' AND in_window) AS deny_in,
           groupArrayIf(ts, name = 'guard.verdict' AND NOT in_window) AS deny_out,
           arrayConcat(deny_in, deny_out) AS deny_all,
           groupArrayIf(ts, name = 'guard.shadow') AS shadow_any,
           groupArrayIf(ts, name = 'guard.shadow' AND rust_effective != 'deny') AS shadow_other,
           toInt64(length(denied)) AS denies,
           toInt64(countIf(name = 'guard.shadow' AND rust_effective = 'deny')) AS rust_denies,
           toInt64(countIf(name = 'guard.shadow' AND rust_effective = 'ask')) AS rust_asks,
           toInt64(countIf(name = 'guard.shadow' AND rust_effective = 'allow')) AS rust_allows,
           argMaxIf(rule, rust_effective != 'allow', name = 'guard.shadow') AS rust_rule,
           -- Denies of a list that NO assignment of a shadow list can answer,
           -- a shadow answering one deny at or before it: the largest excess
           -- of denies over shadows from any deny onward (0 when none).
           arrayMax(arrayPushBack(arrayMap(t -> toInt64(arrayCount(d -> d >= t, deny_all))
                                                - toInt64(arrayCount(s -> s >= t, shadow_any)),
                                           deny_all), toInt64(0))) AS short_all,
           arrayMax(arrayPushBack(arrayMap(t -> toInt64(arrayCount(d -> d >= t, deny_out))
                                                - toInt64(arrayCount(s -> s >= t, shadow_any)),
                                           deny_out), toInt64(0))) AS short_out,
           arrayMax(arrayPushBack(arrayMap(t -> toInt64(arrayCount(d -> d >= t, deny_in))
                                                - toInt64(arrayCount(s -> s >= t, shadow_other)),
                                           deny_in), toInt64(0))) AS short_in_other,
           -- The FEWEST in-window denies any shadow can answer once the denies
           -- read outside the window take every shadow they can.
           (toInt64(length(deny_all)) - short_all) - (toInt64(length(deny_out)) - short_out) AS answered,
           denies - answered AS missing,
           least(denies - short_in_other, answered) AS disagreed,
           answered - disagreed AS matched,
           toInt64(arrayCount(t -> arrayCount(s -> s >= t, shadow_any) = 0, deny_in)) AS certainly_missing,
           missing > certainly_missing OR (disagreed > 0 AND matched > 0) AS ambiguous
    FROM calls
    GROUP BY trace_id, command_sha
    HAVING denies > 0
)
SELECT call.1 AS denied_at,
       trace_id,
       command_sha,
       call.2 AS bash_rule,
       call.3 AS repo,
       call.4 AS role,
       call.5 AS runtime,
       call.6 AS sweep_id,
       multiIf(arrayCount(s -> s >= call.1, shadow_any) = 0, 'no shadow row',
               ambiguous, 'ambiguous',
               disagreed = 0, 'matched',
               rust_asks > 0, 'Rust asked',
               'Rust allowed') AS outcome,
       rust_rule,
       disagreed + missing AS unmatched_calls,
       rust_denies,
       rust_asks,
       rust_allows
FROM per_command
ARRAY JOIN denied AS call
WHERE disagreed + missing > 0
  AND outcome != 'matched'
ORDER BY denied_at, trace_id, command_sha;

-- 6. Latency of the Rust evaluation, `loom.guard.eval_us` (the guard's own
--    timing of `evaluate_with`, not process start, which #17242 measures on
--    a crew host outside the span): p50, p99 and max over the SAMPLE MEMBERS
--    (header note 3) that carry a timing; `missing_timing` counts the
--    members that do not (absent or unparsable), and they stay out of the
--    quantiles. A measured 0 (under one microsecond) is a timing; with no
--    timed member the three statistics are NULL.
--    One row per `loom.guard.sample_p`. A window that straddles a change of
--    `p` holds two samples of two cohorts, and the pooled quantiles of those
--    describe neither, so each `p` is reported on its own: a row is the
--    fleet's p99 over the calls made while its `p` was in force, unusual
--    calls included. With no `p` configured there are no members and this
--    returns nothing: the unusual calls' timings are still in the store,
--    but they are a tail over calls that fired a rule or disagreed, not a
--    distribution, and the gate cannot be read from them.
--    `loom.guard.sampled` is filtered on the raw row, before the
--    de-duplicating GROUP BY.
SELECT sample_p,
       count() AS members,
       countIf(eval_us IS NULL) AS missing_timing,
       quantileExact(0.5)(eval_us) AS eval_p50_us,
       quantileExact(0.99)(eval_us) AS eval_p99_us,
       max(eval_us) AS eval_max_us
FROM (
    SELECT trace_id, span_id,
           any(attributes_string['loom.guard.sample_p']) AS sample_p,
           any(toUInt64OrNull(attributes_string['loom.guard.eval_us'])) AS eval_us
    FROM signoz_traces.signoz_index_v3
    WHERE name = 'guard.shadow'
      AND attributes_string['loom.guard.sampled'] = 'true'
      AND timestamp >= {since:DateTime}
      AND timestamp < {until:DateTime}
    GROUP BY trace_id, span_id
)
GROUP BY sample_p
ORDER BY sample_p;

-- 7. Parse status of the SAMPLE MEMBERS (header note 3): `understood`,
--    `unresolved` (a construct the parser could not resolve) and `failed`,
--    each as `member_share` of the members at the same `p`. The "under 1 %
--    of evaluated calls" gate is the `unresolved` and `failed` shares added,
--    on one `p`'s rows. The share is over the sample, so it is an estimate:
--    its precision is the realized `calls` (section 11 says how to size and
--    read it), and a share over no member is NULL, never 0. With no `p`
--    configured there are no members and this returns nothing; the unusual
--    non-`understood` rows are still triaged, construct by construct, in
--    section 8. `hashes` is how many distinct commands stand behind each
--    status. One row per `p` and status, as in section 6.
SELECT sample_p,
       parse,
       count() AS calls,
       uniqExact(command_sha) AS hashes,
       round(count() / nullIf(sum(count()) OVER (PARTITION BY sample_p), 0), 4) AS member_share,
       min(ts) AS first_seen,
       max(ts) AS last_seen
FROM (
    SELECT trace_id, span_id,
           any(timestamp) AS ts,
           any(attributes_string['loom.guard.sample_p']) AS sample_p,
           any(attributes_string['loom.guard.parse']) AS parse,
           any(attributes_string['loom.guard.command_sha']) AS command_sha
    FROM signoz_traces.signoz_index_v3
    WHERE name = 'guard.shadow'
      AND attributes_string['loom.guard.sampled'] = 'true'
      AND timestamp >= {since:DateTime}
      AND timestamp < {until:DateTime}
    GROUP BY trace_id, span_id
)
GROUP BY sample_p, parse
ORDER BY sample_p, calls DESC, parse;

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
--    `loom.sweep` span, joined on the execution (`trace_id`) and
--    `loom.sweep_id` (not `loom.repo`, which the guard spans carry only when
--    the hook's environment names it). `steps_closed` counts closes with a
--    recorded `loom.result`. As specified in defaults/docs/tracing.md,
--    `interrupted_by_roll` (`steps_rolled`) and `interrupted_by_host_loss`
--    (`steps_host_lost`) are excluded from the failure rate. `steps_failed`
--    counts `failure` and `process_lost` (a step that died unobserved).
--    `steps_counted` adds those failures to `success` closes. Steps without
--    a recorded result (`steps_with_deny - steps_closed`) also stay out of
--    the share, which is NULL when no step is counted. A step denied by two
--    rules counts under both. `sample_hashes` is up to ten command hashes
--    to inspect.
--    There is no workaround column: the workaround signal (addendum item 2)
--    is not recorded yet.
WITH bash AS (
    SELECT toStartOfWeek(ts, 1, 'UTC') AS week,
           trace_id, verdict, rule, category, command_sha, sweep_id
    FROM (
        SELECT trace_id, span_id,
               any(timestamp) AS ts,
               any(attributes_string['loom.guard.verdict']) AS verdict,
               any(attributes_string['loom.guard.rule']) AS rule,
               any(attributes_string['loom.guard.category']) AS category,
               any(attributes_string['loom.guard.command_sha']) AS command_sha,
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
    SELECT trace_id, sweep_id,
           any(result) AS result
    FROM (
        SELECT trace_id, span_id,
               any(attributes_string['loom.sweep_id']) AS sweep_id,
               any(attributes_string['loom.result']) AS result
        FROM signoz_traces.signoz_index_v3
        WHERE name = 'loom.sweep'
          AND timestamp >= {since:DateTime} - INTERVAL 2 DAY
        GROUP BY trace_id, span_id
    )
    WHERE sweep_id != ''
    GROUP BY trace_id, sweep_id
),
denied_steps AS (
    SELECT week, rule, trace_id, sweep_id
    FROM bash
    WHERE verdict = 'deny' AND sweep_id != ''
    GROUP BY week, rule, trace_id, sweep_id
),
step_outcomes AS (
    SELECT week, rule,
           count() AS steps_with_deny,
           countIf(c.result != '') AS steps_closed,
           countIf(c.result = 'interrupted_by_roll') AS steps_rolled,
           countIf(c.result = 'interrupted_by_host_loss') AS steps_host_lost,
           countIf(c.result IN ('failure', 'process_lost')) AS steps_failed,
           countIf(c.result = 'success') + steps_failed AS steps_counted
    FROM denied_steps AS d
    LEFT JOIN step_close AS c ON d.trace_id = c.trace_id AND d.sweep_id = c.sweep_id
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
       coalesce(o.steps_rolled, 0) AS steps_rolled,
       coalesce(o.steps_host_lost, 0) AS steps_host_lost,
       coalesce(o.steps_counted, 0) AS steps_counted,
       coalesce(o.steps_failed, 0) AS steps_failed,
       round(coalesce(o.steps_failed, 0) / nullIf(o.steps_counted, 0), 3) AS failed_share,
       arraySort(groupUniqArray(10)(command_sha)) AS sample_hashes
FROM bash
LEFT JOIN step_outcomes AS o ON bash.week = o.week AND bash.rule = o.rule
GROUP BY week, rule, o.steps_with_deny, o.steps_closed, o.steps_rolled, o.steps_host_lost,
         o.steps_counted, o.steps_failed
ORDER BY week, fires DESC, rule;

-- 10. Rust rules per week (addendum item 4, the shadow side): for each rule
--    SELECTED on a shadow row (header note 4: one rule per call, the
--    highest-ranked match; a rule that matched but was outranked is not
--    counted), on how many calls (`selected_calls`), what Rust enforces today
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
       count() AS selected_calls,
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
ORDER BY week, selected_calls DESC, rust_rule;

-- 11. Coverage: the evaluated-call population behind the sample, and the
--     sample's limits (header note 3). `sampled_completions` is the sample
--     members in the window, unusual calls included; `estimated_completions`
--     is that count divided by `p`, the completed shadow evaluations the
--     members stand for. One row per `p`: a window that straddles a change
--     of `p` sums its rows, and never divides a mixed count by one
--     probability. A `p` with no member estimates NULL, never 0: no sample,
--     no estimate -- and the row with no `p` at all is the shadow traffic
--     from before the sample existed.
--     `deadline_records` counts the evaluations the shadow's own deadline
--     ended: an evaluation that started and completed nothing, so it is in
--     neither count above. It is the coverage limit on the sample. Those are
--     the slowest evaluations by construction, and no quantile over
--     completed evaluations (section 6) can include them, so read the count
--     against the population: while it is far below 1 % of
--     `deadline_records + estimated_completions`, the sample's p99 is the
--     fleet's; at or above it, more than 1 % of evaluations ran past the
--     deadline, the p99 of all of them is past it too, and section 6 cannot
--     show that. `deadline_hashes` is how many distinct commands they are,
--     and `deadline_sample_hashes` up to ten to inspect.
--     Every count here is of shadow-enabled, traced Bash calls. An opted-out
--     or untraced session writes nothing and is not visible as a gap.
--     Sizing `p` for a soak, and the precision to expect from a realized
--     `sampled_completions`, is `defaults/docs/guard-hooks.md`, "Rollout
--     sizing".
SELECT sample_p,
       countIf(sampled) AS sampled_completions,
       if(countIf(sampled) = 0,
          NULL,
          countIf(sampled) / nullIf(toFloat64OrNull(sample_p), 0)) AS estimated_completions,
       countIf(deadline) AS deadline_records,
       uniqExactIf(command_sha, deadline) AS deadline_hashes,
       arraySort(groupUniqArrayIf(10)(command_sha, deadline)) AS deadline_sample_hashes
FROM (
    SELECT trace_id, span_id,
           any(attributes_string['loom.guard.sample_p']) AS sample_p,
           any(attributes_string['loom.guard.sampled'] = 'true') AS sampled,
           any(attributes_string['loom.guard.deadline'] = 'true') AS deadline,
           any(attributes_string['loom.guard.command_sha']) AS command_sha
    FROM signoz_traces.signoz_index_v3
    WHERE name = 'guard.shadow'
      AND timestamp >= {since:DateTime}
      AND timestamp < {until:DateTime}
    GROUP BY trace_id, span_id
)
GROUP BY sample_p
ORDER BY sample_p;
