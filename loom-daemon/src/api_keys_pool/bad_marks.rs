//! Exhaustion / rate-limit bad-marking for the API-key pool (issues #8401,
//! #8424).
//!
//! A provider-neutral analogue of [`crate::tokens_pool::bad_tokens`]: one JSON
//! file per provider (`<pool>/<provider>/.bad_accounts.json`) holding marks
//! with an optional reset horizon. [`super::classify`] recognises a harness's
//! own quota/rate-limit error text and produces the
//! [`super::classify::Classification`] a caller passes to [`mark_bad`];
//! nothing in this module parses provider HTTP responses itself.
//!
//! # Model-class scoping (#8424 item 3, reusing #8058's rule)
//!
//! A mark may name a **model class** ([`BadMark::model_class`]). The rule is
//! [`crate::tokens_pool::bad_tokens`]'s, verbatim, because the whole point is
//! that the two pools behave the same way:
//!
//! * A **class-less** mark blocks *every* class. Every mark written before
//!   #8424, and every mark an operator records without `--model-class`, is
//!   class-less, so nothing here ever narrows an existing mark.
//! * A **class-scoped** mark blocks only the class it names — and only for a
//!   caller that asked about a class ([`active_mark_for_class`] /
//!   [`is_bad_for_class`]). [`active_mark`]'s class-less question keeps its
//!   account-wide meaning: "is this account marked at all".
//! * Each class-scoped mark is its own entry with its own horizon, so it ages
//!   out independently of any account-wide mark on the same account.
//!
//! What counts as a class here is *not*
//! [`crate::tokens_pool::bad_tokens::model_class_of`]'s Claude taxonomy
//! (`haiku`/`sonnet`/`opus`/`fable`) — this pool is provider-neutral and no
//! cross-provider tier taxonomy exists. The class is the **model id** the
//! spawn asked for, normalized by [`normalize_model_class`]
//! (`glm-5.3-flash#high` -> `glm-5.3-flash`), which is exactly what #8424
//! asks for: an exhausted `glm-5.3-flash` allowance must not bad-mark the same
//! account's `glm-5` allowance. A provider whose plan pools several model ids
//! under one allowance should record the class-less (account-wide) mark
//! instead — that is what class-less *means*.
//!
//! # Automatic marking is now wired, post-hoc
//!
//! #8401 left [`mark_bad`] as an operator/tooling-invoked verb because native
//! harness spawns run under Unix `exec` (`worker_spawn::exec`), so the
//! selecting process becomes the harness and has no in-process hook left to
//! watch the child's output. #8424 resolves that by **not** trying to keep a
//! supervisor alive across the exec: [`super::ingest`] classifies the launch's
//! own retained log after the fact and calls in here. See that module for the
//! design decision and its live call sites.
//!
//! # Releases (#16597)
//!
//! An automatic mark is evidence with a timestamp ([`BadMark::observed_at`]),
//! and evidence is ordered against every later fact about its scope. A
//! [`Release`] — a provider's success on the key, or an operator's `unblock` —
//! is that later fact: [`release_for_class`] drops the automatic marks a
//! success proves over and records the release, [`MarkWrite::Superseded`]
//! refuses automatic evidence that was seen before one, and
//! [`failure_covers`]/[`recovery_covers`] are the two scope rules (a failure
//! on the account holds every class; a success on a class proves the account
//! and that class, never another class). An operator's mark carries no
//! timestamp and is never weighed. [`super::fleet`] is where releases travel
//! between hosts.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::tokens_pool::locking::MkdirLock;

use super::paths::{list_account_files, provider_dir, validate_account, validate_provider};
use super::registry::{restrict_dir, write_secret};

/// Per-provider file holding every recorded mark (expired ones included; the
/// selection ladder filters on [`active_mark`] at read time).
pub const BAD_MARKS_FILE: &str = ".bad_accounts.json";

/// Per-provider file holding the latest [`Release`] of each scope this host
/// has let go (#16597), one entry per `(account, class)`.
pub const RELEASES_FILE: &str = ".released_accounts.json";

/// Longest accepted model class. Generous — provider model ids are long — but
/// bounded, so a pasted error body can never become a class.
const MAX_MODEL_CLASS_LEN: usize = 64;

/// One exhaustion/rate-limit record against a single account.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BadMark {
    pub name: String,
    /// Newline-sanitized (embedded `\n`/`\r` collapsed to spaces), the same
    /// convention `tokens_pool::bad_tokens::mark_bad` uses, so one entry is
    /// always exactly one JSON string with no embedded record separators.
    pub reason: String,
    pub marked_at: u64,
    /// Unix seconds after which the account is selectable again. `None`
    /// means "until an explicit [`unmark`]".
    pub resets_at: Option<u64>,
    /// The model class this mark is scoped to (#8424 item 3). `None` — the
    /// pre-#8424 shape, and what `serde` fills in for every mark written
    /// before this field existed — blocks the account for **every** class.
    ///
    /// Skipped when absent, so a class-less mark serialises byte-identically
    /// to the pre-#8424 file format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_class: Option<String>,
    /// When the provider's failing answer was **seen**, Unix seconds. Set by
    /// the automatic writers only — the launch-log ingest, the in-run watcher
    /// and the egress proxy; `None` is an operator's `mark-bad` (and every
    /// mark written before the field existed).
    ///
    /// Two things follow (#16597). Only a mark with an instant is cleared by a
    /// later success on its scope: an operator's hold stands until its
    /// horizon or an explicit [`unmark`]. And the instant, never `marked_at`,
    /// orders the mark against those successes — a success seen after it
    /// proves it over, one seen before it proves nothing, however much later
    /// either is delivered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<u64>,
    /// The operator's hold this automatic mark replaced (#16597), kept so a
    /// recovery gives the operator's deadline back instead of dropping it
    /// with the automatic mark. Only ever an operator's mark
    /// ([`BadMark::observed_at`] `None`), and only while it was active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator: Option<Box<BadMark>>,
}

impl BadMark {
    /// Whether this mark blocks a caller asking about `model_class`.
    ///
    /// `None` for `model_class` is the account-wide question and is blocked by
    /// *any* mark — see the module docs for why that is not narrowed.
    #[must_use]
    pub fn blocks_class(&self, model_class: Option<&str>) -> bool {
        match (self.model_class.as_deref(), model_class) {
            // A class-less mark is account-wide: it blocks every class.
            (None, _) => true,
            // The class-less (account-wide) question: any mark answers yes.
            (Some(_), None) => true,
            (Some(marked), Some(asked)) => marked.eq_ignore_ascii_case(asked),
        }
    }

    /// `true` when this mark has not yet reached its reset horizon at `now`.
    #[must_use]
    pub fn is_active_at(&self, now: u64) -> bool {
        self.resets_at.is_none_or(|resets_at| resets_at > now)
    }

    /// Operator-facing suffix naming the mark's class, or `""` when it is
    /// account-wide. Used by `list`/`health` detail strings.
    #[must_use]
    pub fn class_suffix(&self) -> String {
        self.model_class
            .as_deref()
            .map_or_else(String::new, |class| format!(" [model-class:{class}]"))
    }

    /// `true` when a success on `scope`, seen at `released_at`, proves this
    /// mark over (#16597): the same account, an automatic mark (an operator's
    /// hold is never proved over), seen before the success, and on a scope
    /// the success speaks for ([`recovery_covers`]).
    #[must_use]
    pub fn released_by(&self, name: &str, scope: Option<&str>, released_at: u64) -> bool {
        self.name == name
            && self.observed_at.is_some_and(|seen| seen < released_at)
            && recovery_covers(scope, self.model_class.as_deref())
    }

    /// `true` when an automatic writer recorded this mark (it carries the
    /// instant it was seen), as opposed to an operator's `mark-bad`.
    #[must_use]
    pub fn is_automatic(&self) -> bool {
        self.observed_at.is_some()
    }
}

/// Whether a **failure** seen on `scope` holds the allowance a caller asks
/// about (`asked`): [`BadMark::blocks_class`]'s rule for evidence that is not
/// a local mark. An account-wide failure holds every class; a class-scoped
/// one holds only its own class, but still answers the account-wide question
/// ("is this account held at all"). Both scopes are normalized model classes.
#[must_use]
pub fn failure_covers(scope: Option<&str>, asked: Option<&str>) -> bool {
    scope.is_none() || asked.is_none() || scope == asked
}

/// Whether a **success** seen on `scope` proves a mark on `marked` over
/// (#16597). A success on one class proves that class's allowance is back
/// and — an account-wide allowance is every class's — the account's own.
/// A success with no known class proves only the account-wide scope: it ran
/// on *some* class, and cannot vouch for a named one.
#[must_use]
pub fn recovery_covers(scope: Option<&str>, marked: Option<&str>) -> bool {
    (scope.is_some() && marked.is_none()) || scope == marked
}

/// One scope of one account this host has let go (#16597): the instant it
/// last learned the key is usable again, from a provider's success on that
/// scope ([`release_for_class`]) or from an operator's `unblock`.
///
/// A release is what keeps a released key released. It is the local half of
/// the evidence a later failure is weighed against: automatic evidence seen
/// *before* it is refused ([`MarkWrite::Superseded`]), so a delayed re-read of
/// a stale launch log cannot resurrect the mark, and a fleet observation seen
/// before it does not hold the account.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Release {
    pub name: String,
    /// The class the release speaks for. `None` is the account as a whole —
    /// for a success, one with no known class; for `unblock`, every mark.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_class: Option<String>,
    /// When this host learned the scope is usable again, Unix seconds.
    pub released_at: u64,
}

/// Normalize a model id into the class a mark is scoped to, or `None` when
/// there is nothing usable to scope by (#8424 item 3).
///
/// Lowercases, trims, and drops an `#effort` suffix (`glm-5.3-flash#high` and
/// `glm-5.3-flash` are one allowance). Rejects anything that is not a plain
/// model-id shape — an empty string, something over [`MAX_MODEL_CLASS_LEN`],
/// or a value with whitespace/quotes/control characters — because `None`
/// degrades safely to today's account-wide behaviour, whereas accepting junk
/// would silently split one allowance into two unreachable halves.
/// **Unrecognised is `None`, never an error**, the same contract
/// [`crate::tokens_pool::bad_tokens::model_class_of`] states.
#[must_use]
pub fn normalize_model_class(raw: &str) -> Option<String> {
    let base = raw
        .split('#')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if base.is_empty() || base.len() > MAX_MODEL_CLASS_LEN {
        return None;
    }
    let ok = base.bytes().all(|b| {
        b.is_ascii_lowercase()
            || b.is_ascii_digit()
            || matches!(b, b'-' | b'_' | b'.' | b':' | b'/')
    });
    ok.then_some(base)
}

#[must_use]
pub fn epoch_now() -> u64 {
    epoch_now_ms() / 1000
}

/// Milliseconds retain the response order when concurrent launches share a key.
pub(crate) fn epoch_now_ms() -> u64 {
    #[cfg(test)]
    if let Some(pinned) = test_clock::pinned() {
        return pinned.saturating_mul(1000);
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// A per-thread override of [`epoch_now`] for tests (#10955). Marks carry
/// whole seconds, so a test that compares two writes is only deterministic
/// when it decides which second each one lands in. The fleet-dispatch
/// captain's wall clock reads the same pin (#16596), so a test can drive a
/// pool and its captain through one controlled Unix time.
#[cfg(test)]
pub(crate) mod test_clock {
    use std::cell::Cell;

    thread_local! {
        static PINNED: Cell<Option<u64>> = const { Cell::new(None) };
    }

    pub(crate) fn pinned() -> Option<u64> {
        PINNED.with(Cell::get)
    }

    /// Pins this thread's clock to `now` until the returned guard is dropped.
    #[must_use]
    pub(crate) fn pin(now: u64) -> Pin {
        PINNED.with(|c| c.set(Some(now)));
        Pin
    }

    pub(crate) struct Pin;

    impl Pin {
        /// Move the pinned clock to `now`.
        pub(crate) fn set(&self, now: u64) {
            PINNED.with(|c| c.set(Some(now)));
        }
    }

    impl Drop for Pin {
        fn drop(&mut self) {
            PINNED.with(|c| c.set(None));
        }
    }
}

fn marks_path(root: &Path, provider: &str) -> PathBuf {
    provider_dir(root, provider).join(BAD_MARKS_FILE)
}

fn lock_path(root: &Path, provider: &str) -> PathBuf {
    provider_dir(root, provider).join(".bad_accounts.lock")
}

mod backoff;
#[cfg(test)]
pub(crate) use backoff::observe_zai;
pub(crate) use backoff::ZaiResponse;
pub(super) use backoff::{
    apply_proxy_response, prepare_proxy_response, replay_responses, selection_marks,
    AppliedResponse, PreparedResponse,
};
pub(super) use backoff::{
    stage_launch_responses, try_observe_zai_launch, LaunchSource, RefusalObservation,
    ZaiObservation,
};
#[cfg(test)]
pub(in crate::api_keys_pool) use store::BACKOFF_FILE;

fn releases_path(root: &Path, provider: &str) -> PathBuf {
    provider_dir(root, provider).join(RELEASES_FILE)
}

/// Every recorded mark for `provider`, expired or not. Callers that need only
/// the currently-active one should use [`active_mark`].
///
/// # Errors
/// *Absent* and *unusable* are different answers. No file means no marks. A
/// file that exists but cannot be read, is empty, or does not parse is an
/// error — it must never read as "no marks", because that silently returns an
/// exhausted account to selection, and a writer that started from that empty
/// read would then erase the real marks for good. Writes are atomic
/// ([`write_secret`]), so this module never produces such a file itself; one
/// on disk means a crash predating that, a full disk, or a hand edit.
///
/// The message names the path and the *shape* of the failure only — `reason`
/// is free text, and a parse error's own rendering can quote file contents.
pub fn read_marks(root: &Path, provider: &str) -> Result<Vec<BadMark>, String> {
    if provider == "zai" {
        return store::read_zai_marks(root);
    }
    Ok(read_json(&marks_path(root, provider), "bad-marks file")?.unwrap_or_default())
}

mod store;
use store::MarksStore;

/// One scope's change, used to replace a projection without overwriting
/// an intervening edit by an operator or an older daemon.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Change {
    before: Option<BadMark>,
    after: Option<BadMark>,
}

impl Change {
    fn mark(&self) -> Option<&BadMark> {
        self.after.as_ref().or(self.before.as_ref())
    }

    fn class(&self) -> Option<&str> {
        self.mark().and_then(|m| m.model_class.as_deref())
    }

    /// v0.20.59 rewrites exactly the original five mark fields. Only the
    /// recorded owner of that same row can restore its missing metadata.
    fn matches_stored(stored: &BadMark, expected: &BadMark) -> bool {
        stored == expected
            || (stored.observed_at.is_none()
                && stored.operator.is_none()
                && expected.is_automatic()
                && stored.name == expected.name
                && stored.model_class == expected.model_class
                && stored.reason == expected.reason
                && stored.marked_at == expected.marked_at
                && stored.resets_at == expected.resets_at)
    }

    fn restore(&self, marks: &mut Vec<BadMark>, name: &str) -> bool {
        self.replace(marks, name, &self.after, &self.before)
    }

    fn install(&self, marks: &mut Vec<BadMark>) -> bool {
        self.mark()
            .is_some_and(|m| self.replace(marks, &m.name, &self.before, &self.after))
    }

    fn replace(
        &self,
        marks: &mut Vec<BadMark>,
        name: &str,
        expected: &Option<BadMark>,
        replacement: &Option<BadMark>,
    ) -> bool {
        let index = marks
            .iter()
            .position(|mark| mark.name == name && mark.model_class.as_deref() == self.class());
        match (index, expected) {
            (Some(i), Some(expected)) if Self::matches_stored(&marks[i], expected) => {}
            (None, None) => {}
            _ => return false,
        }
        match (index, replacement) {
            (Some(i), Some(mark)) => marks[i] = mark.clone(),
            (Some(i), None) => {
                marks.remove(i);
            }
            (None, Some(mark)) => marks.push(mark.clone()),
            (None, None) => return false,
        }
        true
    }
}

fn changes(before: &[BadMark], after: &[BadMark]) -> Vec<Change> {
    let scope = |mark: &BadMark| (mark.name.clone(), mark.model_class.clone());
    let before: std::collections::BTreeMap<_, _> =
        before.iter().map(|mark| (scope(mark), mark)).collect();
    let after: std::collections::BTreeMap<_, _> =
        after.iter().map(|mark| (scope(mark), mark)).collect();
    let scopes: std::collections::BTreeSet<_> = before.keys().chain(after.keys()).collect();
    scopes
        .into_iter()
        .filter_map(|scope| {
            let before = before.get(scope).copied();
            let after = after.get(scope).copied();
            (before != after).then(|| Change {
                before: before.cloned(),
                after: after.cloned(),
            })
        })
        .collect()
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path, kind: &str) -> Result<Option<T>, String> {
    let Some(body) = read_state_file(path)? else {
        return Ok(None);
    };
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|e| invalid_state(path, kind, e))
}

fn read_state_file(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::read(path) {
        Ok(body) => Ok(Some(body)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {} ({:?})", path.display(), e.kind())),
    }
}

fn invalid_state(path: &Path, kind: &str, e: serde_json::Error) -> String {
    format!(
        "{} is not a valid {kind} ({:?} error at line {}, column {}); repair the JSON",
        path.display(),
        e.classify(),
        e.line(),
        e.column()
    )
}

fn write_records<T: serde::Serialize>(
    root: &Path,
    provider: &str,
    rows: &[T],
) -> Result<(), String> {
    let dir = provider_dir(root, provider);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    restrict_dir(&dir);
    let body = serde_json::to_string_pretty(rows).map_err(|e| e.to_string())?;
    write_secret(&marks_path(root, provider), &body)
}

/// Every release recorded for `provider`, whether current or not. No file
/// means none.
///
/// Unlike [`read_marks`], a file that exists but cannot be read or parsed is
/// something a caller that only *reads* degrades on — to "nothing released",
/// never an error that withholds or frees an account. A release never holds
/// an account; it only lets one go, so unknown releases cannot free anything
/// and every reader falls back to holding. A caller that would rewrite the
/// file must propagate the error instead, so a torn file is never replaced by
/// a shorter one.
///
/// The message names the path and the shape of the failure only.
pub fn read_releases(root: &Path, provider: &str) -> Result<Vec<Release>, String> {
    let path = releases_path(root, provider);
    let body = match std::fs::read_to_string(&path) {
        Ok(body) => body,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot read {} ({:?})", path.display(), e.kind())),
    };
    serde_json::from_str(&body).map_err(|e| {
        format!(
            "{} is not a valid releases file ({:?} error at line {}, column {}); the releases \
             for provider {provider:?} are unknown. Repair the JSON, or delete the file to \
             forget every release for this provider",
            path.display(),
            e.classify(),
            e.line(),
            e.column()
        )
    })
}

pub(super) fn selection_releases(root: &Path, provider: &str) -> Result<Vec<Release>, String> {
    let mut releases = read_releases(root, provider)?;
    if provider == "zai" {
        releases.extend(store::recovery_releases(root)?);
    }
    Ok(releases)
}

fn write_releases(root: &Path, provider: &str, releases: &[Release]) -> Result<(), String> {
    let body = serde_json::to_string_pretty(releases).map_err(|e| e.to_string())?;
    write_secret(&releases_path(root, provider), &body)
}

/// Keep `release` as its scope's release, unless the scope already carries a
/// newer one.
fn record_release(releases: &mut Vec<Release>, release: Release) {
    match releases
        .iter_mut()
        .find(|r| r.name == release.name && r.model_class == release.model_class)
    {
        Some(existing) => existing.released_at = existing.released_at.max(release.released_at),
        None => {
            releases.push(release);
            releases.sort_by(|a, b| {
                a.name
                    .cmp(&b.name)
                    .then_with(|| a.model_class.cmp(&b.model_class))
            });
        }
    }
}

/// Record (or replace) an account-wide bad mark for `name`.
///
/// `cooldown_secs = None` marks the account until an explicit [`unmark`];
/// `Some(0)` is rejected (use [`unmark`] to clear immediately instead of a
/// mark that expires the instant it is written).
pub fn mark_bad(
    root: &Path,
    provider: &str,
    name: &str,
    reason: &str,
    cooldown_secs: Option<u64>,
) -> Result<BadMark, String> {
    mark_bad_for_class(root, provider, name, reason, cooldown_secs, None)
}

/// [`mark_bad`], scoped to one model class (#8424 item 3).
///
/// `model_class = None` is exactly [`mark_bad`] — an account-wide mark. A
/// class-scoped mark replaces only the previous mark for *that* class, so an
/// account may hold one account-wide mark plus one per class, each with its
/// own horizon.
///
/// The class is normalized through [`normalize_model_class`]; a value that
/// normalizes to `None` is **rejected** rather than silently widened to an
/// account-wide mark, because quietly marking a whole account when the caller
/// asked to scope is the failure this pair exists to prevent.
pub fn mark_bad_for_class(
    root: &Path,
    provider: &str,
    name: &str,
    reason: &str,
    cooldown_secs: Option<u64>,
    model_class: Option<&str>,
) -> Result<BadMark, String> {
    let horizon = Horizon::Cooldown(cooldown_secs);
    match write_mark(root, provider, name, reason, horizon, model_class, Writer::Operator)? {
        MarkWrite::Written(mark) | MarkWrite::AlreadyCovered(mark) => Ok(mark),
        // Only an automatic signal can be superseded by a release.
        MarkWrite::Superseded(_) => unreachable!("an operator's mark is never superseded"),
    }
}

/// Outcome of [`escalate_bad_for_class`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MarkWrite {
    /// A new mark was written (nothing active covered its horizon).
    Written(BadMark),
    /// An already-active mark blocks the same `(account, class)` scope at
    /// least as long as the requested mark would; nothing was written.
    AlreadyCovered(BadMark),
    /// The signal was seen before this host released its scope — a provider's
    /// later success, or an operator's `unblock` ([`release_for_class`]) — so
    /// writing it would bring back a mark the host has let go. Nothing was
    /// written (#16597). A delayed re-read of old evidence keeps its place:
    /// the release it predates is the newer fact.
    Superseded(Release),
}

/// Who a [`write_mark`] is for, which decides how it is weighed.
#[derive(Clone, Copy)]
enum Writer {
    /// An operator's explicit `mark-bad`: plain replace semantics.
    Operator,
    /// An automatic signal, with the instant the provider's answer was seen
    /// ([`BadMark::observed_at`] is the field it fills).
    Automatic { observed_at: u64 },
}

/// [`mark_bad_for_class`] for **automatic** signals (the egress proxy and the
/// launch-log ingest, #8699): it never shortens a horizon.
///
/// Compares the deadline and the latest observation against the active mark
/// for the same account and scope. For a replay of the same observation or
/// an operator hold, a prior cooldown of at least this strength with at least
/// three quarters of the requested cooldown left also covers it (#9847).
/// A weaker existing mark — e.g. the
/// proxy's 60s `rate-limited` from a bare 429 — is replaced by a stronger one
/// (a 6h `exhausted`), and a weaker mark arriving after a stronger one never
/// downgrades it. The check runs under the same lock as
/// the write, so two concurrent launches cannot race past it.
///
/// `observed_at` is when the provider gave this answer. It is what the mark
/// is ordered by against the scope's releases ([`MarkWrite::Superseded`]) and
/// what the fleet orders it by (#16597), so a caller re-reading old evidence
/// passes the instant that evidence was first seen, not now.
///
/// An operator's explicit `mark` keeps [`mark_bad_for_class`]'s plain
/// replace semantics — shortening a horizon on purpose is their call.
pub fn escalate_bad_for_class(
    root: &Path,
    provider: &str,
    name: &str,
    reason: &str,
    cooldown_secs: Option<u64>,
    model_class: Option<&str>,
    observed_at: u64,
) -> Result<MarkWrite, String> {
    let horizon = Horizon::Cooldown(cooldown_secs);
    write_mark(
        root,
        provider,
        name,
        reason,
        horizon,
        model_class,
        Writer::Automatic { observed_at },
    )
}

/// [`escalate_bad_for_class`] with an **absolute** reset instant (#11286).
///
/// For a caller that already resolved *when* the evidence it holds ends —
/// the launch-log ingest anchors a relative horizon (configured window,
/// default cooldown, provider `retry-after`) on the instant the evidence was
/// first seen, so re-reading the same evidence later (the in-run watcher,
/// then the exit-time pass) asks for the same deadline instead of pushing it
/// out by however long the run took to exit. A deadline at or before `now`
/// is refused: replaying lapsed evidence must not create a fresh hold.
///
/// `observed_at` is as on [`escalate_bad_for_class`]: the instant the
/// evidence was first seen.
pub fn escalate_bad_until_for_class(
    root: &Path,
    provider: &str,
    name: &str,
    reason: &str,
    resets_at: u64,
    model_class: Option<&str>,
    observed_at: u64,
) -> Result<MarkWrite, String> {
    let horizon = Horizon::Until(resets_at);
    write_mark(
        root,
        provider,
        name,
        reason,
        horizon,
        model_class,
        Writer::Automatic { observed_at },
    )
}

/// How long a [`write_mark`] holds the seat.
#[derive(Clone, Copy)]
enum Horizon {
    /// Seconds from the write's `now` (`None`: until an explicit unmark).
    Cooldown(Option<u64>),
    /// An absolute Unix-seconds reset instant.
    Until(u64),
}

/// Whether an active mark resetting at `have` is a duplicate of a new
/// automatic signal asking for `want_secs` at `now` (#9847).
///
/// Judging purely by horizon (`have >= now + want_secs`) made an equally
/// strong mark "weaker than itself" as soon as one wall-clock second passed:
/// the egress proxy marks at request time and the exit-code pass runs after
/// the process exits, seconds to minutes later, so every exhausted launch was
/// double-marked — the reason rewritten and the horizon slid. A mark written
/// with at least the requested cooldown *strength* covers instead, provided it
/// still holds at least three quarters of the requested cooldown. That bound
/// keeps a fresh signal re-arming a same-strength mark that has mostly run
/// out (an hours-old 6h `exhausted` mark must not let a just-re-exhausted
/// account back into rotation minutes later).
fn duplicate_covers(mark: &BadMark, have: u64, want_secs: u64, now: u64) -> bool {
    let strength = have.saturating_sub(mark.marked_at);
    strength >= want_secs && have >= now.saturating_add(want_secs - want_secs / 4)
}

fn write_mark(
    root: &Path,
    provider: &str,
    name: &str,
    reason: &str,
    horizon: Horizon,
    model_class: Option<&str>,
    writer: Writer,
) -> Result<MarkWrite, String> {
    validate_provider(provider)?;
    validate_account(name)?;
    if matches!(horizon, Horizon::Cooldown(Some(0))) {
        return Err(
            "cooldown_secs must be > 0 (use `api-keys unblock` to clear a mark immediately)"
                .to_string(),
        );
    }
    let model_class = match model_class {
        None => None,
        Some(raw) => Some(normalize_model_class(raw).ok_or_else(|| {
            "model class must be a model id such as glm-5.3-flash (lowercase, no spaces); omit \
             it for an account-wide mark"
                .to_string()
        })?),
    };
    // Only a registered account can be marked. Marking a name that does not
    // exist used to `mkdir` the provider directory as a side effect, leaving a
    // phantom `0/0` provider in `health` — and a typo'd name silently marked
    // nothing the operator meant. This also guarantees the lock's parent
    // directory exists (the lock is itself a `mkdir`).
    let _lock = lock_registered(root, provider, name)?;
    let now = epoch_now();
    let wanted = match horizon {
        Horizon::Cooldown(cooldown_secs) => cooldown_secs.map(|secs| now + secs),
        Horizon::Until(at) if at > now => Some(at),
        Horizon::Until(at) => {
            return Err(format!(
                "reset instant {at} is not after now ({now}); the evidence's hold has lapsed"
            ));
        }
    };
    // `?`: refuse to rewrite an unusable file from an empty read, which would
    // permanently drop every other account's mark.
    let mut store = MarksStore::read(root, provider)?;
    let releases = read_releases(root, provider).unwrap_or_default();
    let mark = BadMark {
        name: name.to_owned(),
        reason: reason.replace(['\n', '\r'], " "),
        marked_at: now,
        resets_at: wanted,
        model_class,
        observed_at: match writer {
            Writer::Operator => None,
            Writer::Automatic { observed_at } => Some(observed_at),
        },
        operator: None,
    };
    let (result, changed) = store.record_mark(mark, &releases, now);
    if changed {
        store.save(root, provider)?;
    }
    Ok(result)
}

fn lock_registered(root: &Path, provider: &str, name: &str) -> Result<MkdirLock, String> {
    if !is_registered(root, provider, name)? {
        return Err(format!("no such account {provider}/{name}"));
    }
    let lock = lock_store(root, provider)?;
    if provider == "zai" && !is_registered(root, provider, name)? {
        return Err(format!("no such account {provider}/{name}"));
    }
    Ok(lock)
}

fn is_registered(root: &Path, provider: &str, name: &str) -> Result<bool, String> {
    let dir = provider_dir(root, provider);
    let registered = list_account_files(&dir).map_err(|e| e.to_string())?;
    let account = registered
        .iter()
        .find(|p| p.file_stem().and_then(|s| s.to_str()) == Some(name));
    match account {
        Some(path) if provider == "zai" => Ok(!super::registry::is_retiring(path)?),
        Some(_) => Ok(true),
        None => Ok(false),
    }
}

fn current_zai_registration(
    root: &Path,
    name: &str,
    generation: uuid::Uuid,
) -> Result<bool, String> {
    validate_account(name)?;
    Ok(is_registered(root, "zai", name)?
        && super::registry::zai_generation(root, name)? == generation)
}

/// Check under the store or account lock before attributing a response.
pub(crate) fn check_zai_registration(
    root: &Path,
    name: &str,
    generation: uuid::Uuid,
) -> Result<(), String> {
    if current_zai_registration(root, name, generation)? {
        Ok(())
    } else {
        Err(format!("no such account zai/{name} at the selected registration"))
    }
}

pub(super) fn lock_store(root: &Path, provider: &str) -> Result<MkdirLock, String> {
    MkdirLock::acquire(&lock_path(root, provider))
        .map_err(|e| format!("cannot lock bad-marks file: {e}"))
}

#[derive(Clone, Copy)]
enum Evidence {
    // A generic writer may see the same response in both the proxy and the log.
    PossiblyRepeated,
    // A response already identified in the per-key backoff history.
    Distinct,
}

fn update_mark(
    marks: &mut Vec<BadMark>,
    releases: &[Release],
    mut mark: BadMark,
    now: u64,
    evidence: Evidence,
) -> MarkWrite {
    if let Some(seen) = mark.observed_at {
        if let Some(release) = releases
            .iter()
            .find(|r| mark.released_by(&r.name, r.model_class.as_deref(), r.released_at))
        {
            return MarkWrite::Superseded(release.clone());
        }
        if let Some(existing) = marks.iter_mut().find(|m| {
            m.name == mark.name && m.model_class == mark.model_class && m.is_active_at(now)
        }) {
            // A broader hold may hide this class for selection, but it has
            // its own deadline and can recover independently.
            let covers_deadline = match (existing.resets_at, mark.resets_at) {
                (None, _) => true,
                (Some(_), None) => false,
                (Some(have), Some(want)) => {
                    have >= want
                        || (matches!(evidence, Evidence::PossiblyRepeated)
                            && existing.observed_at.is_none_or(|previous| seen == previous)
                            && duplicate_covers(existing, have, want - now, now))
                }
            };
            if covers_deadline {
                let keeps_same_deadline = existing.resets_at == mark.resets_at;
                if (matches!(evidence, Evidence::PossiblyRepeated) || keeps_same_deadline)
                    && existing.observed_at.is_some_and(|previous| previous < seen)
                {
                    existing.observed_at = Some(seen);
                    return MarkWrite::Written(existing.clone());
                }
                return MarkWrite::AlreadyCovered(existing.clone());
            }
            // Delayed evidence can extend the deadline without moving the
            // observation back past a success that preceded a newer refusal.
            if matches!(evidence, Evidence::PossiblyRepeated) {
                mark.observed_at = Some(existing.observed_at.unwrap_or(seen).max(seen));
            }
            // A recovery must restore any operator hold displaced by the automatic mark.
            mark.operator = if existing.observed_at.is_none() {
                Some(Box::new(existing.clone()))
            } else {
                existing
                    .operator
                    .clone()
                    .filter(|held| held.is_active_at(now))
            };
        } else if let Some(existing) = marks
            .iter()
            .find(|m| m.name == mark.name && m.model_class == mark.model_class)
        {
            mark.operator = existing
                .operator
                .clone()
                .filter(|held| held.is_active_at(now));
        }
    }
    marks.retain(|m| !(m.name == mark.name && m.model_class == mark.model_class));
    marks.push(mark.clone());
    marks.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then_with(|| a.model_class.cmp(&b.model_class))
    });
    MarkWrite::Written(mark)
}

/// Clear every mark for `provider/name` (an operator override, or a successful
/// re-probe) — account-wide and class-scoped alike.
///
/// # Errors
/// Returns an error when no mark is currently recorded for `provider/name`.
pub fn unmark(root: &Path, provider: &str, name: &str) -> Result<(), String> {
    unmark_for_class(root, provider, name, None)
}

/// [`unmark`], optionally narrowed to one model class (#8424 item 3).
///
/// `model_class = None` clears **every** mark for the account (the widest,
/// safest operator action — an account can never be left stuck by a class the
/// operator forgot about). `Some(class)` clears only that class's mark and
/// leaves the account-wide one, and any other class's, in place.
///
/// # Errors
/// Returns an error when the narrowing found nothing to clear.
pub fn unmark_for_class(
    root: &Path,
    provider: &str,
    name: &str,
    model_class: Option<&str>,
) -> Result<(), String> {
    validate_provider(provider)?;
    validate_account(name)?;
    let model_class = match model_class {
        None => None,
        Some(raw) => Some(
            normalize_model_class(raw)
                .ok_or_else(|| format!("{raw:?} is not a usable model class"))?,
        ),
    };
    let dir = provider_dir(root, provider);
    if !dir.exists() {
        return Err(no_such_mark(provider, name, model_class.as_deref()));
    }
    let mut applied = Vec::new();
    let result = (|| {
        let _lock = lock_store(root, provider)?;
        if provider == "zai" {
            backoff::replay_account_locked(root, name, &mut applied)?;
        }
        unmark_locked(root, provider, name, model_class.as_deref())
    })();
    // The operator override is local. Publish the ordinary reports from
    // the committed receipts after dropping the pool lock.
    super::fleet::publish_zai_replays(root, None, applied);
    result
}

fn unmark_locked(
    root: &Path,
    provider: &str,
    name: &str,
    model_class: Option<&str>,
) -> Result<(), String> {
    let mut store = MarksStore::read(root, provider)?;
    let marks = &mut store.marks;
    // #16597: the unblock is this host's own word that the scope is usable,
    // and it must keep standing once the command returns. Every scope it
    // clears is recorded as released at `now`, so a later automatic signal
    // that was *seen before* this — the exit-time pass over a stale launch
    // log — cannot quietly bring the mark back, and a fleet observation from
    // before it does not hold the account here. Without a class, the release
    // also covers the account as a whole, which is what an unqualified
    // `unblock` means.
    let cleared: Vec<BadMark> = marks
        .iter()
        .filter(|m| {
            m.name == name && model_class.is_none_or(|c| m.model_class.as_deref() == Some(c))
        })
        .cloned()
        .collect();
    if cleared.is_empty() {
        return Err(no_such_mark(provider, name, model_class));
    }
    let released_at = epoch_now();
    let mut releases = read_releases(root, provider)?;
    for mark in &cleared {
        record_release(
            &mut releases,
            Release {
                name: name.to_string(),
                model_class: mark.model_class.clone(),
                released_at,
            },
        );
    }
    if model_class.is_none() {
        record_release(
            &mut releases,
            Release {
                name: name.to_string(),
                model_class: None,
                released_at,
            },
        );
    }
    marks.retain(|m| {
        m.name != name || model_class.is_some_and(|c| m.model_class.as_deref() != Some(c))
    });
    store.save(root, provider)?;
    write_releases(root, provider, &releases)?;
    Ok(())
}

fn no_such_mark(provider: &str, name: &str, model_class: Option<&str>) -> String {
    match model_class {
        Some(class) => {
            format!("no bad mark recorded for {provider}/{name} on model class {class:?}")
        }
        None => format!("no bad mark recorded for {provider}/{name}"),
    }
}

/// [`unmark`] for `registry::remove`: drop `name`'s marks and releases if it
/// has any, and treat "nothing recorded" as success.
pub(super) fn forget(root: &Path, provider: &str, name: &str) -> Result<(), String> {
    if !marks_path(root, provider).exists() && !releases_path(root, provider).exists() {
        return Ok(());
    }
    let _lock = lock_store(root, provider)?;
    forget_locked(root, provider, name)
}

pub(super) fn forget_locked(root: &Path, provider: &str, name: &str) -> Result<(), String> {
    if provider == "zai" {
        backoff::forget(root, name, false)?;
    } else if marks_path(root, provider).exists() {
        let mut store = MarksStore::read(root, provider)?;
        let marks = &mut store.marks;
        let before = marks.len();
        marks.retain(|m| m.name != name);
        if marks.len() != before {
            store.save(root, provider)?;
        }
    }
    forget_releases(root, provider, name)
}

pub(super) fn forget_zai_credential(root: &Path, name: &str) -> Result<(), String> {
    backoff::forget(root, name, true)?;
    forget_releases(root, "zai", name)
}

fn forget_releases(root: &Path, provider: &str, name: &str) -> Result<(), String> {
    if releases_path(root, provider)
        .try_exists()
        .map_err(|e| e.to_string())?
    {
        // An account registered later under the same name starts clean: a
        // release only ever lets a key go, but it is still the old key's.
        let mut releases = read_releases(root, provider)?;
        let before = releases.len();
        releases.retain(|r| r.name != name);
        if releases.len() != before {
            write_releases(root, provider, &releases)?;
        }
    }
    Ok(())
}

/// What [`release_for_class`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReleaseOutcome {
    /// These automatic marks were dropped, and the release recorded.
    Cleared(Vec<BadMark>),
    /// An automatic mark the release speaks for is still active, but it was
    /// seen at or after `released_at`: this release does not prove it over,
    /// and nothing was written. Evidence that contradicts itself within one
    /// second keeps its hold, as it does on the fleet's exchange.
    Outlived,
    /// No active automatic mark on the account speaks for this release's
    /// scope: nothing was written.
    Unmarked,
}

impl Release {
    fn speaks_for(&self, mark: &BadMark) -> bool {
        mark.name == self.name
            && mark.is_automatic()
            && recovery_covers(self.model_class.as_deref(), mark.model_class.as_deref())
    }

    fn clear_marks(&self, marks: &mut Vec<BadMark>, now: u64) {
        marks.retain_mut(|mark| {
            if !mark.is_active_at(now)
                || !mark.released_by(&self.name, self.model_class.as_deref(), self.released_at)
            {
                return true;
            }
            // Restore the operator's hold that the automatic mark displaced.
            let Some(operator) = mark.operator.take().filter(|mark| mark.is_active_at(now)) else {
                return false;
            };
            *mark = *operator;
            true
        });
    }

    fn outcome(&self, marks: &[BadMark], now: u64) -> ReleaseOutcome {
        let mut released = Vec::new();
        let mut outlived = false;
        for mark in marks
            .iter()
            .filter(|m| self.speaks_for(m) && m.is_active_at(now))
        {
            if mark.observed_at.is_some_and(|seen| seen < self.released_at) {
                released.push(mark.clone());
            } else {
                outlived = true;
            }
        }
        match (released.is_empty(), outlived) {
            (false, _) => ReleaseOutcome::Cleared(released),
            (true, true) => ReleaseOutcome::Outlived,
            (true, false) => ReleaseOutcome::Unmarked,
        }
    }
}

/// Let go of `name`'s automatic marks that a success seen at `released_at`
/// proves over (#16597), and record the release.
///
/// This is the local half of a recovery. `model_class` is the class the
/// success ran on (`None`: no known class, which speaks only for the account
/// as a whole). Every **automatic** mark of the account that
/// [`recovery_covers`] says the success speaks for, and that was seen
/// strictly before it, is dropped ([`BadMark::released_by`]); the scope's
/// [`Release`] is recorded so a delayed re-read of the older evidence is
/// refused afterwards. An operator's mark is never touched, and a mark seen
/// at or after the success stays: a request the provider admitted *before*
/// it refused a later one proves nothing.
///
/// The caller decides what the fleet hears; this only decides what this host
/// holds. It reads first and takes the lock only when something is there to
/// release, so a caller that asks after every successful request pays one
/// small read in the ordinary case.
///
/// # Errors
/// A marks or releases file that exists but cannot be read, or a write that
/// fails. Then nothing was released: a host that cannot record a release
/// keeps the mark, which only ever holds a key longer.
pub fn release_for_class(
    root: &Path,
    provider: &str,
    name: &str,
    model_class: Option<&str>,
    released_at: u64,
) -> Result<ReleaseOutcome, String> {
    validate_provider(provider)?;
    validate_account(name)?;
    let scope = match model_class {
        None => None,
        Some(raw) => Some(
            normalize_model_class(raw)
                .ok_or_else(|| format!("{raw:?} is not a usable model class"))?,
        ),
    };
    if !provider_dir(root, provider).exists() {
        return Ok(ReleaseOutcome::Unmarked);
    }
    // The speaking marks: the automatic ones the success's scope covers.
    let release = Release {
        name: name.to_owned(),
        model_class: scope,
        released_at,
    };
    if !read_marks(root, provider)?
        .iter()
        .any(|mark| release.speaks_for(mark))
    {
        return Ok(ReleaseOutcome::Unmarked);
    }
    let _lock = lock_store(root, provider)?;
    let now = epoch_now();
    let mut store = MarksStore::read(root, provider)?;
    let outcome = release.outcome(&store.marks, now);
    let ReleaseOutcome::Cleared(released) = outcome else {
        return Ok(outcome);
    };
    let mut releases = read_releases(root, provider)?;
    record_release(&mut releases, release.clone());
    if provider == "zai" {
        store.reconcile_release(&release, &releases, now);
        // A retry can finish projection if the release was saved first.
        write_releases(root, provider, &releases)?;
    } else {
        release.clear_marks(&mut store.marks, now);
    }
    store.marks.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then_with(|| a.model_class.cmp(&b.model_class))
    });
    store.save(root, provider)?;
    if provider != "zai" {
        write_releases(root, provider, &releases)?;
    }
    Ok(ReleaseOutcome::Cleared(released))
}

/// The active (not-yet-reset) mark for `name`, if any, at `now` — the
/// account-wide question: *any* mark answers it.
///
/// # Errors
/// Propagates [`read_marks`]'s "exists but unusable" error; the caller must
/// treat the account as ineligible rather than as unmarked.
pub fn active_mark(
    root: &Path,
    provider: &str,
    name: &str,
    now: u64,
) -> Result<Option<BadMark>, String> {
    active_mark_for_class(root, provider, name, None, now)
}

/// [`active_mark`], narrowed to the marks that block `model_class` (#8424
/// item 3). `None` for `model_class` is exactly [`active_mark`].
///
/// The asked-about class is normalized through [`normalize_model_class`], so a
/// caller may pass the raw model it resolved (`glm-5.3-flash#high`) without
/// pre-processing. A value that does not normalize degrades to the
/// account-wide question — the *stricter* of the two readings, so an
/// unrecognisable model can only ever withhold an account, never free one.
///
/// When both an account-wide and a matching class-scoped mark are active, the
/// account-wide one is returned — it is the stronger statement, and the one an
/// operator needs to clear.
///
/// # Errors
/// As [`active_mark`]: an unreadable/unparsable marks file is an error, never
/// "not marked".
pub fn active_mark_for_class(
    root: &Path,
    provider: &str,
    name: &str,
    model_class: Option<&str>,
    now: u64,
) -> Result<Option<BadMark>, String> {
    let asked = model_class.and_then(normalize_model_class);
    Ok(blocking_mark(&read_marks(root, provider)?, name, asked.as_deref(), now).cloned())
}

pub(super) fn blocking_mark<'a>(
    marks: &'a [BadMark],
    name: &str,
    normalized_class: Option<&str>,
    now: u64,
) -> Option<&'a BadMark> {
    marks
        .iter()
        .filter(|m| m.name == name && m.is_active_at(now) && m.blocks_class(normalized_class))
        .min_by(|a, b| a.model_class.cmp(&b.model_class))
}

/// `true` when `name` is currently bad-marked **for `model_class`** (#8424
/// item 3) — the boolean projection of [`active_mark_for_class`], mirroring
/// [`crate::tokens_pool::bad_tokens::is_bad_for_class`].
///
/// # Errors
/// Unlike the Claude pool's `is_bad_for_class` (which returns a bare `bool`
/// and degrades to "not bad" on an unreadable store), this pool **fails
/// closed** on an unusable marks file — the whole #8401 design rests on
/// "cannot read the state" never reading as "nothing is marked". Callers must
/// treat an error as ineligible.
pub fn is_bad_for_class(
    root: &Path,
    provider: &str,
    name: &str,
    model_class: Option<&str>,
    now: u64,
) -> Result<bool, String> {
    Ok(active_mark_for_class(root, provider, name, model_class, now)?.is_some())
}

#[cfg(test)]
#[path = "bad_marks_tests.rs"]
mod tests;
