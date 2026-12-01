//! The role-tick analogue of `sweep_registry`'s provider-health bridge:
//! after a **codex**-runtime role tick exits, parse the tick's own
//! `LOOM_TERMINAL_RESULT` record out of its own per-role log and persist it
//! as account health (issue #8443).
//!
//! Before this module, a codex-pinned role (`runtimes.roles.<role> =
//! "codex"`) never fed anything back into `.loom/account-health.json`: the
//! adapter (`spawn-codex.sh`) prints the record on every exit, but
//! `sweep_registry::provider_health_feedback`'s doc comment names itself
//! "the only production caller of `tokens_pool::record_terminal_for_model_with_reset`"
//! — and it is keyed on a `sweep_id=` anchor that only exists in a sweep's
//! own log. A role tick's own child never had anything reading its
//! terminal line back into health, so #8408's pre-spawn codex gate
//! (`role_runner::runtime_preflight::codex_gate`) had no holds to read on a
//! host where codex is used only by role ticks: every enabled account
//! looked spawnable no matter how many times it had already died on
//! `TOKEN_EXHAUSTED`.
//!
//! The account, terminal record and the sandbox hold's evidence — the
//! refusal that arms a seat, the command that releases it — come from the
//! same bounded tick section. The sweep path uses the same account and
//! terminal-record parsers, and arms and releases the seat hold at its own
//! seam the same way (`sweep_registry::provider_health_feedback`).

use super::*;
use crate::tokens_pool::{self, AccountId, AccountProvider};

/// After a role tick exits, feed its own retained log back into the health
/// state of whichever account pool the tick actually spawned against —
/// scoped to this tick's own dispatch region via `tick_anchor` (a string
/// unique to this tick, appearing in the header line
/// `run_role_with_timeout` writes before spawning; mirrors the sweep path's
/// `sweep_id=` anchor).
///
/// **One seam per dispatch surface**, by runtime:
///
/// | Runtime | Reads | Writes |
/// |---|---|---|
/// | `codex` | `LOOM_TERMINAL_RESULT` and command results | workspace credential health and the shared profile hold |
/// | native (`pi`/`opencode`) | `# LOOM_LAUNCH` + the harness's error events | the API-key pool's bad marks (#8424 item 1) |
///
/// Both are post-hoc readers of text a launch already wrote — the only
/// option once a native launch `exec`s (see
/// [`crate::api_keys_pool::ingest`]'s design note) — so they belong behind
/// one call rather than two competing hooks in the tick loop. A
/// Claude-runtime tick, or a test invocation that opted out of admission
/// entirely (a `spawn_bin` override, which leaves `admission` as `None`),
/// reaches neither.
pub(super) fn apply_role_tick_provider_health_feedback(
    workspace_root: &Path,
    log_path: &Path,
    admission: Option<&crate::runtime_admission::ResolvedRuntime>,
    tick_anchor: &str,
    exit_code: Option<i32>,
) {
    let Some(admission) = admission else {
        return;
    };
    if crate::worker_spawn::is_native(&admission.runtime) {
        apply_role_tick_api_key_feedback(
            workspace_root,
            log_path,
            admission,
            tick_anchor,
            exit_code,
        );
        return;
    }
    if admission.runtime != "codex" {
        return;
    }
    let Ok(contents) = std::fs::read_to_string(log_path) else {
        return;
    };
    // The account the real spawn selected, captured the same way the sweep
    // path captures `SweepInfo::token_name` (from the adapter's own
    // `# LOOM_ACCOUNT name=…` log line) — independent of the terminal
    // record's own self-reported `account=`, so a stale or malformed
    // terminal line can never claim a hold for an account this tick did not
    // actually use.
    let Some(region) = model_resolution::role_log_section(&contents, tick_anchor) else {
        return;
    };
    let Some(expected_account) = sweep_registry::parse_token_name_in(region) else {
        return;
    };
    let Some(result) = sweep_registry::parse_terminal_result_in(region) else {
        return;
    };
    if result.provider != AccountProvider::Codex
        || result.account != expected_account
        || exit_code.is_some_and(|code| code != result.exit_code)
    {
        log::warn!(
            "role_runner: ignored mismatched Codex terminal feedback for role={}",
            admission.role
        );
        return;
    }
    // #14121: a v3 terminal record names the pinned model the adapter dropped
    // before exec (spawn-codex.sh's ChatGPT-plan guard). Surface it here so a
    // configured-but-ignored model is visible in the daemon log without
    // reading the adapter's own WARN lines.
    if let Some(requested) = &result.requested_model {
        log::warn!(
            "role_runner: spawn-codex dropped the pinned model '{requested}' before exec (issue #14121); the step ran on the profile's default model"
        );
    }
    // #14141: a v4 record names the effort and service tier the adapter
    // actually applied; log them so a configured-but-ignored speed setting is
    // visible next to the account-health outcome. Informational only.
    if result.effort.is_some() || result.tier.is_some() {
        log::info!(
            "role_runner: spawn-codex applied effort={} tier={} for role={}",
            result.effort.as_deref().unwrap_or("none"),
            result.tier.as_deref().unwrap_or("none"),
            admission.role
        );
    }
    let id = AccountId {
        provider: result.provider,
        name: result.account,
    };
    // #8539: the provider's own reset horizon, when its refusal named one —
    // the same gate the sweep path applies, from the one function that owns it.
    let reset_at = tokens_pool::codex_reset::exhaustion_reset_horizon_in(region, result.category);
    // #14455/#14500: a sandbox that ran nothing holds THIS seat, as a sweep's
    // does — not the account's credentials. The host-wide hold `sandbox_noop`
    // arms only routes the preference walk, which a Codex-pinned role never
    // reaches, so without the seat hold its next tick could draw the same
    // broken seat again. The next draw passes the seat over (in-process walk
    // and the `tokens select` child alike, through the shared profile) until
    // the hold ages out, a tick on it succeeds, or an operator restarts its
    // session. `id` is the account the guards above verified, so a stale or
    // mismatched record can never hold a seat this tick did not use.
    if result.category == tokens_pool::TerminalClassification::SandboxUnavailable {
        let secs = crate::runtime_preference::sandbox_hold::hold_secs();
        let now = crate::script_helpers::now_epoch_secs();
        match tokens_pool::sandbox_seat_hold::hold_seat(workspace_root, &id, secs, now) {
            Ok(true) => log::warn!(
                "role_runner: role={} ran no tool call on Codex seat {}: sandbox unavailable, \
                 seat held {secs}s (#14455)",
                admission.role,
                id.name
            ),
            Ok(false) => {}
            Err(error) => log::warn!(
                "role_runner: failed to hold Codex seat {} after role={}'s sandbox refused every \
                 command: {error} (#14455)",
                id.name,
                admission.role
            ),
        }
    }
    tokens_pool::sandbox_seat_hold::observe_terminal(workspace_root, &id, result.category, region);
    // #9013 item 4: captured *before* the persist call — see
    // `pool_marks::record_codex` for why the sticky `ReauthRequired` hold
    // makes this ordering matter.
    let already_reauth_required = tokens_pool::account_health(workspace_root, &id)
        .ok()
        .flatten()
        .is_some_and(|health| health.reason == tokens_pool::HealthReason::ReauthRequired);
    match tokens_pool::record_terminal_for_model_with_reset(
        workspace_root,
        &id,
        result.category,
        result.model.as_deref(),
        reset_at,
        "spawn-codex:v1",
    ) {
        // #8931: the reason-classified mark, emitted only once persisted.
        Ok(()) => crate::observability::ops::pool_marks::record_codex(
            result.category,
            already_reauth_required,
        ),
        Err(error) => log::warn!(
            "role_runner: failed to persist Codex terminal feedback for role={}: {error}",
            admission.role
        ),
    }
}

/// The native-runtime half (#8424 item 1): ingest this tick's own region of
/// the role log and let [`crate::api_keys_pool::ingest`] decide whether the
/// account it spawned against should be bad-marked.
///
/// Every safety decision lives in that module (pool-selected credentials
/// only, never an exit-0 run, auth failures surfaced without a mark), so this
/// is a call site and a log line — nothing here decides anything about an
/// account.
fn apply_role_tick_api_key_feedback(
    workspace_root: &Path,
    log_path: &Path,
    admission: &crate::runtime_admission::ResolvedRuntime,
    tick_anchor: &str,
    exit_code: Option<i32>,
) {
    let Some(feedback) = crate::api_keys_pool::ingest::ingest_launch_log_at(
        workspace_root,
        log_path,
        tick_anchor,
        exit_code,
    ) else {
        return;
    };
    crate::observability::ops::pool_marks::record_api_key(&feedback);
    log::warn!("role_runner: role={} {}", admission.role, feedback.detail);
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
