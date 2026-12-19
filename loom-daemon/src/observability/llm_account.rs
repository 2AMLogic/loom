//! Which pool seat a run used (Issues #15291, #15418): `llm.account` on
//! `loom.runtime.run`, `loom.runtime.preflight` and `loom.runtime.usage`.
//!
//! Without it, "why is this seat not taking work?" cannot be answered from
//! traces: runs and usage per seat cannot be counted. The key is
//! **provider-neutral** — a Claude token seat, a Codex seat and an API-key
//! pool seat (Z.ai and the like) all ride it — and the value is the seat's
//! account name, emitted only when it passes [`is_account_name`] (the same
//! conservative charset the egress proxy accepts), so no raw string ever
//! reaches an exported span. A launch that resolved no seat — a harness on its
//! own auth store, a gateway route, an unresolved runtime — carries none.
//!
//! Codex also keeps [`CODEX_KEY`], #15291's original key, as a transition
//! alias carrying the identical value.
//!
//! [`POOL_KEY`] (#16598) is narrower: the API-key pool's own selection, which
//! a subscription launch never carries, so a provider-exhausted attempt can
//! be counted per API account.
//!
//! The seat is the account **resolved for the child**, never the launcher's
//! own environment: a name the launcher merely inherited may name a seat the
//! pool is about to refuse. Most launches resolve before their spans open (the
//! launcher's own Codex draw, or the API-key pool's selection). A seat the
//! adapter draws later — `spawn-claude.sh` running `tokens select` — is carried
//! back to the still-open run span by [`record_drawn_seat`]; a preflight closed
//! before that draw stays without one.
//!
//! This is its own key, not part of [`super::llm_billing`]: that module's rule
//! is that its attributes never carry an account name.

use crate::telemetry::trace::{SpanName, TraceAttributes};
use crate::worker_spawn::egress_proxy::rotation::is_account_name;
use std::path::Path;

/// The span attribute naming the pool seat a run used.
pub const KEY: &str = "llm.account";
/// #15291's original Codex-only key, kept beside [`KEY`] on Codex spans with
/// the same value while consumers move over.
pub const CODEX_KEY: &str = "loom.codex.account";
/// `loom.pool.key` (#16598): the label of the API-key pool account a launch
/// selected. [`KEY`] names whichever seat the launch resolved — a Claude or
/// Codex subscription seat included — so it cannot group provider-exhausted
/// attempts by API account; this key names the API-key pool's selection
/// alone, and is absent for every other credential source. The launcher
/// stamps it on the `loom.runtime.run` span; the journal copies it onto the
/// `loom.role_attempt` above at the close (`trace::journal::role_model`).
pub const POOL_KEY: &str = "loom.pool.key";

/// The seat for a launch, when `account` is a valid name.
#[must_use]
pub fn seat(account: Option<&str>) -> Option<String> {
    account
        .filter(|name| is_account_name(name))
        .map(str::to_owned)
}

/// Stamp [`KEY`] on a launch's attributes, and [`CODEX_KEY`] beside it on a
/// Codex launch. No-op for an invalid or empty name.
pub fn stamp(attributes: &mut TraceAttributes, runtime: &str, account: Option<&str>) {
    if let Some(name) = seat(account) {
        attributes.insert(KEY.into(), name.clone());
        if runtime == "codex" {
            attributes.insert(CODEX_KEY.into(), name);
        }
    }
}

/// Stamp [`POOL_KEY`] on a launch's attributes: the API-key pool label the
/// launch selected, and nothing else. No-op for an invalid or empty name.
pub fn stamp_pool_key(attributes: &mut TraceAttributes, account: Option<&str>) {
    if let Some(label) = seat(account) {
        attributes.insert(POOL_KEY.into(), label);
    }
}

/// The seat every one of `launches` names under `key`, for usage that cannot
/// be split between them. No launch carrying it, or two different values, is
/// `None` — never one launch's seat for all of them.
#[must_use]
fn agreed_under<'a>(
    launches: impl IntoIterator<Item = &'a TraceAttributes>,
    key: &str,
) -> Option<String> {
    let mut agreed: Option<String> = None;
    let mut any = false;
    for launch in launches {
        let seat = launch.get(key).cloned();
        if any && seat != agreed {
            return None;
        }
        any = true;
        agreed = seat;
    }
    agreed
}

/// The seat every one of `launches` agrees on under [`KEY`].
#[must_use]
pub fn agreed<'a>(launches: impl IntoIterator<Item = &'a TraceAttributes>) -> Option<String> {
    agreed_under(launches, KEY)
}

/// Whether `tokens.cacheAffinity` matched its preferred account (`"true"` /
/// `"false"`), stamped on `loom.runtime.run` at seat draw and propagated to
/// `loom.runtime.usage`. Absent when affinity was disabled or pinned.
pub const CACHE_AFFINITY_HIT_KEY: &str = "loom.tokens.cache_affinity_hit";

/// Stamp [`CACHE_AFFINITY_HIT_KEY`] on a launch's attributes (`"true"` /
/// `"false"`). No-op when prompt-cache affinity was inactive or bypassed.
pub fn stamp_cache_affinity_hit(attributes: &mut TraceAttributes, hit: Option<bool>) {
    if let Some(hit) = hit {
        attributes.insert(CACHE_AFFINITY_HIT_KEY.into(), if hit { "true" } else { "false" }.into());
    }
}

/// Stamp the seats `launches` agree on onto a usage span's attributes, each
/// key on its own terms.
pub fn stamp_agreed<'a>(
    attributes: &mut TraceAttributes,
    launches: impl IntoIterator<Item = &'a TraceAttributes>,
) {
    let launches: Vec<&TraceAttributes> = launches.into_iter().collect();
    for key in [KEY, CODEX_KEY, CACHE_AFFINITY_HIT_KEY] {
        if let Some(name) = agreed_under(launches.iter().copied(), key) {
            attributes.insert(key.into(), name);
        }
    }
}

/// Carry a seat drawn inside the adapter back to the launch's open
/// `loom.runtime.run` span (#15418). `tokens select` runs after the launcher
/// accepted the preflight and opened the run span, so this is the first point
/// at which the seat the child will use is known. The span is found through
/// the launch's own inherited context, so only the run span this process was
/// launched under is annotated. Best-effort: an untraced launch, a span that
/// is already closed or an unreadable journal leaves the seat unstamped.
pub fn record_drawn_seat(root: &Path, runtime: &str, account: &str) {
    record_drawn_seat_with_affinity(root, runtime, account, None);
}

/// Same as [`record_drawn_seat`], also stamping `loom.tokens.cache_affinity_hit`
/// when prompt-cache affinity was active for this draw.
pub fn record_drawn_seat_with_affinity(
    root: &Path,
    runtime: &str,
    account: &str,
    cache_affinity_hit: Option<bool>,
) {
    let Some((journal, _, launch)) = super::lifecycle::inherited_context(root) else {
        return;
    };
    let mut attributes = TraceAttributes::new();
    stamp(&mut attributes, runtime, Some(account));
    stamp_cache_affinity_hit(&mut attributes, cache_affinity_hit);
    if attributes.is_empty() {
        return;
    }
    if let Err(error) = journal.annotate_active(&launch, SpanName::RuntimeRun, &attributes) {
        log::warn!("observability: drawn seat not recorded on the run span: {error}");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "llm_account_tests.rs"]
mod tests;
