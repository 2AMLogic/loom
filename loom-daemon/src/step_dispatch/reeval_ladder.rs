//! The Champion re-evaluation ladder, stored on the forge (#11900; design:
//! #11894 §5).
//!
//! A Champion re-evaluation that leaves an item as it was (`--pr` `held`, or
//! `--issue` `blocked`) would be drawn again on the next tick: the classifier
//! still calls for a hold re-evaluation or a re-evaluate. So each such outcome
//! advances a ladder, **1 h, 1 h, 1 h, 2 h, 4 h, 8 h, 24 h, 48 h, 96 h, then
//! 7 d** for every later rung ([`rung_delay`]; operator ruling, #12513), and
//! the item is not re-evaluated before the rung's due time.
//!
//! # Markers from an older, longer ladder
//!
//! Until #12513 the ladder ran 6 h doubled per rung (6 h → 7 d), so a marker
//! written then can hold its item for days past what its rung now allows. A
//! stored `next=` further from now than [`rung_delay`] of its rung (plus
//! [`SKEW_GRACE`] for clock skew between hosts) is read as due now
//! ([`Reeval::due_at`], applied by [`due`], which the cutover reads). The
//! Champion's next verdict on the item rewrites the marker on this ladder
//! (`next` = verdict time + the new rung's delay), which is within the delay,
//! so the rule fires once per stale marker. A `next=` within the delay is
//! honoured unchanged.
//!
//! # Where it lives
//!
//! In the item's body, beside its park record (`<!-- loom:park … -->`) or under
//! its Champion hold marker, as one line:
//!
//! ```text
//! <!-- loom:reeval step=champion_merge rung=2 next=2026-10-16T12:00:00Z -->
//! ```
//!
//! On the forge and nowhere else past a day: a rung is days long, longer than
//! anything the peer broadcast may carry (24 h), and it must survive a restart
//! and a host change. The registry mirrors the due time locally, capped at
//! 24 h, only so the next tick does not redraw the item before the listing
//! shows the new body. The park itself is untouched: after a rollback it
//! stays parked until a role or a human clears it (nothing releases
//! `loom:blocked` automatically since #11301), and the marker is inert
//! to every other reader (it is not a `loom:park` record).
//!
//! A Champion verdict that moves the item (`merged`, `rejected`, `promoted`,
//! …) removes the marker ([`clear`]), so a later hold starts again at 1 h.
//!
//! # A cleared dependency park (#18137)
//!
//! An issue rung carries the release Champion evaluated. Gather supplies
//! one only for a confirmed resolution of every named blocker or a return
//! to ordinary promotion. A `blocked` outcome stamps that release, so it
//! lifts the timer only once, including on another host. Label changes and
//! partial resolutions can end a captain hold but never lift a park's rung.
//!
//! # A rung is written against a head (#16798)
//!
//! The ladder spaces re-evaluations of an item that stays as it were. A PR
//! does not stay as it was when its head moves: the hold on record was
//! written against a tree that is gone, and what is on the PR now — a new
//! approval, an operator's release — has not been looked at. So a PR's rung
//! records the head it was written at ([`Reeval::head`]) and holds the PR
//! while both the head and the observed release evidence match
//! ([`Reeval::binds_for_draw`]). A run that ends `held` again records the
//! release evidence it evaluated, so the same release lifts the rung once. On a merge-queue repo this
//! ladder was the only brake between an operator's release and a merge
//! Champion alone can hand off. In #16798 a PR stayed on rung 7 for 16 more
//! hours after approval at a new head and an operator release.
//!
//! A marker written before this carries no head. It keeps the time-only rule
//! until the step after it rewrites it.
//!
//! # Which release (#17697)
//!
//! A release is not only "the label is gone at this head". An operator can
//! release a hold, watch the run hold the PR again, and release it once more
//! at the same head; the label's removal leaves nothing the tick can read, so
//! an ordinary merge also records the trusted thread around the release
//! ([`HoldObservation::thread`]): Champion's hold notices and the trusted
//! comments that are not Champion's own output. A new notice or a new
//! comment makes the next removal a new release; Champion's acknowledgement
//! of a release does not, so one release buys one run. A side that did not
//! read the thread has no `thread`, and nothing is concluded from it: the
//! release is then decided by `release` and the input hash alone, as
//! before.
//!
//! # A held PR's rung does not read the base (#17692)
//!
//! The evidence a rung records ([`HoldObservation`]) ends with a hash of
//! every input the step's kind compares. For a hold re-evaluation that no
//! longer includes the base SHA: a merge to the base branch is not a release
//! of a Champion hold, and while it counted, each one lifted the rung of a
//! held PR whose thread had ever been answered, however long the rung. The
//! ordinary merge drawn after an operator takes the hold label off still
//! hashes the base. The hash is written under a name that changes with its
//! fields ([`INPUTS_KEY`]), so a daemon from before this and one from after
//! it never compare hashes of different fields.

use std::sync::OnceLock;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use regex::Regex;

use crate::step_role::StepRole;

/// The opening sentinel.
/// Spelled with `concat!` so no bare label-namespace literal sits in source
/// (`tests/label_literal_guard.rs`): this is a marker, not a label.
pub const MARKER_OPEN: &str = concat!("<!-- loom", ":reeval ");

/// The rungs' delays in hours, rung 0 first (operator ruling, #12513). Every
/// rung past the table is [`LAST_RUNG`].
const RUNG_HOURS: [u64; 9] = [1, 1, 1, 2, 4, 8, 24, 48, 96];

/// The first rung: 1 h.
pub const FIRST_RUNG: Duration = Duration::from_secs(RUNG_HOURS[0] * 3600);

/// The last rung: 7 d. Every rung past the table stays at 7 d.
pub const LAST_RUNG: Duration = Duration::from_secs(7 * 24 * 3600);

/// How far a stored `next=` may sit past its rung's delay before it is read as
/// written under an older ladder: room for clock skew between the host that
/// wrote it and the host reading it.
pub const SKEW_GRACE: Duration = Duration::from_secs(5 * 60);

/// The delay of rung `rung` (0-based): 1, 1, 1, 2, 4, 8, 24, 48, 96 h, then
/// 7 d.
#[must_use]
pub fn rung_delay(rung: u32) -> Duration {
    usize::try_from(rung)
        .ok()
        .and_then(|i| RUNG_HOURS.get(i))
        .map_or(LAST_RUNG, |h| Duration::from_secs(h * 3600))
}

/// The name `HoldObservation::inputs` travels under, in the marker and on
/// the wire (#17692). The hash is only comparable between daemons that hash
/// the same fields, and the marker is shared through the PR body, so the name
/// changes whenever the fields a kind compares do
/// ([`super::input_fingerprint::InputFingerprint::revision`]). A daemon
/// reading another version's name reads no hash at all, which leaves the
/// rung on its timer; under one name the two would read each other's hash as
/// a change and lift each other's rungs for as long as both ran. `inputs`
/// was the name while a hold re-evaluation hashed the base SHA.
pub const INPUTS_KEY: &str = "inputs2";

/// The release evidence a hold re-evaluation saw when it was drawn. It can
/// observe an operator release even when CI is unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct HoldObservation {
    pub release: u64,
    /// A trusted formal review that may postdate the hold, independently of
    /// comments or a label release. A failed read supplies no revision.
    pub reviews: Option<u64>,
    /// The revision of every input the step's kind compares, when all were
    /// read. Spelled [`INPUTS_KEY`] outside this process.
    #[serde(rename = "inputs2")]
    pub inputs: Option<u64>,
    /// Which release of the hold an ordinary merge saw: the identity of the
    /// trusted thread around it (#17697). `None` when the thread was not
    /// read, on a hold re-evaluation (whose `release` already carries its
    /// thread), and on a marker written before #17697.
    #[serde(default)]
    pub thread: Option<u64>,
}

impl HoldObservation {
    /// Issues have no head, reviews or PR thread. Only the identity of
    /// the release matters to their rung.
    pub(crate) fn issue(release: u64) -> Self {
        Self {
            release,
            reviews: None,
            inputs: None,
            thread: None,
        }
    }

    /// A head-only rung predates input-aware evaluations. A verified release
    /// gets one look, after which the new rung carries what that run saw.
    /// An `inputs` hash missing on either side (inputs unread, or a marker
    /// under another version's [`INPUTS_KEY`]) decides nothing, and so does
    /// an unread thread on either side.
    #[must_use]
    pub fn changed_since(self, previous: Option<Self>) -> bool {
        previous.is_none_or(|old| {
            old.release != self.release
                || (self.reviews.is_some() && self.reviews != old.reviews)
                || old.inputs.zip(self.inputs).is_some_and(|(a, b)| a != b)
                || old.thread.zip(self.thread).is_some_and(|(a, b)| a != b)
        })
    }
}

/// One ladder record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reeval {
    pub step: StepRole,
    pub rung: u32,
    /// Not re-evaluated before this.
    pub next: DateTime<Utc>,
    /// The PR head the rung was written against (#16798): `None` for an
    /// issue's rung, an outcome without an evaluated head, or a marker written
    /// before rungs were head-scoped.
    pub head: Option<String>,
    pub observation: Option<HoldObservation>,
}

impl Reeval {
    /// When this record is due, read at `now`: its `next`, unless that lies
    /// further from `now` than its rung's delay plus [`SKEW_GRACE`]. Such a
    /// record was written under an older, longer ladder (#12513), and is due
    /// now.
    #[must_use]
    pub fn due_at(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        let allowed = chrono::Duration::from_std(rung_delay(self.rung).saturating_add(SKEW_GRACE))
            .unwrap_or_else(|_| chrono::Duration::days(7));
        if self.next - now > allowed {
            now
        } else {
            self.next
        }
    }

    /// A verified release lifts the rung until a re-evaluation records
    /// the same evidence. A PR also needs a known current head.
    #[must_use]
    pub fn binds_for_draw(&self, head: Option<&str>, seen: Option<HoldObservation>) -> bool {
        self.binds_at(head)
            && !((self.step == StepRole::ChampionPromote
                || (self.step == StepRole::ChampionMerge && head.is_some()))
                && seen.is_some_and(|current| current.changed_since(self.observation)))
    }

    /// Whether this rung still holds a PR whose head is `head` now (#16798):
    /// it does while the PR is at the head it was written against, and not
    /// at another. A rung with no recorded head, an unreadable one (`None`)
    /// and a stamped value that is not a SHA are held, like
    /// `gather::hold_at_recorded_head` reads them; an abbreviated
    /// SHA on either side matches by prefix.
    #[must_use]
    pub fn binds_at(&self, head: Option<&str>) -> bool {
        !self.step.acts_on_pr() || head_matches(self.head.as_deref(), head)
    }
}

pub(super) fn head_matches(written: Option<&str>, current: Option<&str>) -> bool {
    match (written, current) {
        (Some(a), Some(b)) if valid_sha(a) && valid_sha(b) => crate::verdict_gate::same_sha(a, b),
        _ => true,
    }
}

/// Whether a marker can carry this SHA (7 to 40 hex digits).
/// The marker is a wire format written into a body, so nothing else is ever
/// put there.
pub(super) fn valid_sha(v: &str) -> bool {
    (7..=40).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_hexdigit())
}

fn marker_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(concat!(r"<!--\s*loom", r":reeval\s+([^>]*?)\s*-->"))
            .expect("static reeval-marker pattern")
    })
}

fn parse_inner(inner: &str) -> Option<Reeval> {
    let mut step = None;
    let mut rung = None;
    let mut next = None;
    let mut head = None;
    let mut release = None;
    let mut reviews = None;
    let mut inputs = None;
    let mut thread = None;
    for kv in inner.split_whitespace() {
        match kv.split_once('=') {
            Some(("step", v)) => step = v.parse::<StepRole>().ok(),
            Some(("rung", v)) => rung = v.parse::<u32>().ok(),
            Some(("next", v)) => {
                next = DateTime::parse_from_rfc3339(v)
                    .ok()
                    .map(|t| t.with_timezone(&Utc));
            }
            Some(("release", v)) => release = u64::from_str_radix(v, 16).ok(),
            Some(("reviews", v)) => reviews = u64::from_str_radix(v, 16).ok(),
            Some((INPUTS_KEY, v)) => inputs = u64::from_str_radix(v, 16).ok(),
            Some(("thread", v)) => thread = u64::from_str_radix(v, 16).ok(),
            Some(("head", v)) => head = valid_sha(v).then(|| v.to_string()),
            _ => {}
        }
    }
    Some(Reeval {
        step: step?,
        rung: rung?,
        next: next?,
        head,
        observation: release.map(|release| HoldObservation {
            release,
            reviews,
            inputs,
            thread,
        }),
    })
}

/// Every well-formed ladder record in `body`, in document order.
#[must_use]
pub fn parse(body: &str) -> Vec<Reeval> {
    marker_re()
        .captures_iter(body)
        .filter_map(|c| parse_inner(c.get(1)?.as_str()))
        .collect()
}

/// When `step` on the item whose body is `body` is next due, read at `now`,
/// if a ladder record for it exists: each record's [`Reeval::due_at`], so a
/// marker from the pre-#12513 ladder is due `now`. The cutover feeds this
/// into the draw's [`super::outcome_ledger::StepCooldowns`].
#[must_use]
pub fn due(body: &str, step: StepRole, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    parse(body)
        .into_iter()
        .filter(|r| r.step == step)
        .map(|r| r.due_at(now))
        .max()
}

/// Render one record as its body line.
#[must_use]
pub fn render(r: &Reeval) -> String {
    let head = r
        .head
        .as_deref()
        .map(|h| format!(" head={h}"))
        .unwrap_or_default();
    let mut observation = String::new();
    if let Some(seen) = r.observation {
        use std::fmt::Write;
        observation = format!(" release={:016x}", seen.release);
        if let Some(reviews) = seen.reviews {
            let _ = write!(observation, " reviews={reviews:016x}");
        }
        if let Some(inputs) = seen.inputs {
            let _ = write!(observation, " {INPUTS_KEY}={inputs:016x}");
        }
        if let Some(thread) = seen.thread {
            let _ = write!(observation, " thread={thread:016x}");
        }
    }
    format!(
        "{MARKER_OPEN}step={} rung={} next={}{head}{observation} -->",
        r.step.as_str(),
        r.rung,
        r.next.to_rfc3339_opts(SecondsFormat::Secs, true)
    )
}

/// `body` with `step`'s ladder markers removed (with their line when they
/// stood alone), or `None` when it has none. Another step's marker, and a
/// malformed one, are left alone: the same scope [`due`] reads.
#[must_use]
pub fn strip(body: &str, step: StepRole) -> Option<String> {
    let is_step = |c: &regex::Captures<'_>| {
        c.get(1)
            .and_then(|m| parse_inner(m.as_str()))
            .is_some_and(|r| r.step == step)
    };
    if !marker_re().captures_iter(body).any(|c| is_step(&c)) {
        return None;
    }
    let drop_markers = |text: &str| -> String {
        marker_re()
            .replace_all(text, |c: &regex::Captures<'_>| {
                if is_step(c) {
                    String::new()
                } else {
                    c.get(0).map_or(String::new(), |m| m.as_str().to_string())
                }
            })
            .into_owned()
    };
    let kept: Vec<&str> = body
        .split('\n')
        .filter(|line| !(drop_markers(line) != *line && drop_markers(line).trim().is_empty()))
        .collect();
    let out = drop_markers(&kept.join("\n"));
    Some(out.trim_end_matches('\n').to_string())
}

/// Advance `step`'s ladder in `body` at `now`: the next rung after the one
/// recorded (rung 0 when none is), due `now + rung_delay(rung)`. A PR's rung
/// records `head`, the head Champion evaluated (#16798); anything that is not
/// a SHA records none. Returns the new body and the record written.
#[must_use]
pub fn advance(
    body: &str,
    step: StepRole,
    now: DateTime<Utc>,
    head: Option<&str>,
    observation: Option<HoldObservation>,
) -> (String, Reeval) {
    let rung = parse(body)
        .into_iter()
        .filter(|r| r.step == step)
        .map(|r| r.rung.saturating_add(1))
        .max()
        .unwrap_or(0);
    let delay =
        chrono::Duration::from_std(rung_delay(rung)).unwrap_or_else(|_| chrono::Duration::days(7));
    let record = Reeval {
        step,
        rung,
        next: now + delay,
        head: head.filter(|v| valid_sha(v)).map(str::to_owned),
        observation,
    };
    let base = strip(body, step).unwrap_or_else(|| body.to_string());
    let base = base.trim_end_matches('\n');
    let out = if base.is_empty() {
        render(&record)
    } else {
        format!("{base}\n\n{}", render(&record))
    };
    (out, record)
}

/// The two forge operations the ladder needs: read and rewrite an item's body
/// (an issue or a PR: the issues API serves both).
pub trait BodyForge {
    fn body(&mut self, number: u64) -> Result<String, String>;
    fn set_body(&mut self, number: u64, body: &str) -> Result<(), String>;
}

impl<F: crate::operator_decision::cli::Forge> BodyForge for F {
    fn body(&mut self, number: u64) -> Result<String, String> {
        self.view(number).map(|s| s.body)
    }
    fn set_body(&mut self, number: u64, body: &str) -> Result<(), String> {
        crate::operator_decision::cli::Forge::set_body(self, number, body)
    }
}

/// A failed [`record`]: the forge's error, and the record it tried to write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordError {
    /// The next rung after the stored one, due `now + rung_delay(rung)`: what
    /// the marker would have said. When the read itself failed the stored
    /// rung is unknown, and this is rung 0. Boxed: it rides as the `Err` of
    /// [`record`], which `clippy::result_large_err` bounds in size.
    pub attempted: Box<Reeval>,
    pub error: String,
}

impl std::fmt::Display for RecordError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.error)
    }
}

/// Advance the ladder on the forge: read `item`'s body fresh, write the next
/// rung using the head reported by the hold decision. A later push can
/// change the PR before settlement, so only that decision supplies a SHA.
///
/// # Errors
///
/// A failed read or write, as the forge reported it, with the record that was
/// not written (#12516: the caller holds the item locally until its due time).
pub fn record<F: BodyForge + ?Sized>(
    forge: &mut F,
    item: u32,
    step: StepRole,
    now: DateTime<Utc>,
    evaluated_head: Option<&str>,
    observation: Option<HoldObservation>,
) -> Result<Reeval, RecordError> {
    let head = if step.acts_on_pr() {
        evaluated_head
    } else {
        None
    };
    let body = forge.body(u64::from(item)).map_err(|error| RecordError {
        attempted: Box::new(advance("", step, now, head, observation).1),
        error,
    })?;
    let (new_body, rec) = advance(&body, step, now, head, observation);
    forge
        .set_body(u64::from(item), &new_body)
        .map_err(|error| RecordError {
            attempted: Box::new(rec.clone()),
            error,
        })?;
    Ok(rec)
}

/// Remove `step`'s ladder from `item`'s body on the forge. Returns whether a marker
/// was there (no write when none was).
///
/// # Errors
///
/// A failed read or write, as the forge reported it.
pub fn clear<F: BodyForge + ?Sized>(
    forge: &mut F,
    item: u32,
    step: StepRole,
) -> Result<bool, String> {
    let body = forge.body(u64::from(item))?;
    match strip(&body, step) {
        Some(new_body) => forge.set_body(u64::from(item), &new_body).map(|()| true),
        None => Ok(false),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "reeval_ladder_tests.rs"]
mod tests;
