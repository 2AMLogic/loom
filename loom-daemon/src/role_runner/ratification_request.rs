//! The operator's request to run the ratification keys at a PR's head
//! (#17493), on the shape of the Doctor cycle grant
//! (`champion_hold::doctor_grant`).
//!
//! # Why a request
//!
//! The keys are dispatched only by the lane, on its own selection, and
//! selection can miss a PR: a head the hold's predicate does not hold, a key
//! at its attempt cap, a backoff. An operator who rules "run both keys at
//! this head" could write the ruling on the PR and nothing acted on it. A
//! request is the instrument: a current-head request **selects** the PR for
//! the keys it names, ahead of the predicate, and **lifts the attempt cap**
//! for one dispatch per key. It lifts nothing else. The independence rule
//! still refuses the session that built the PR, the trust model is
//! unchanged, and the review is still run by the lane's sessions and posted
//! by the daemon.
//!
//! # The record
//!
//! The request is one PR comment by an **operator**
//! ([`crate::comment_trust::TrustPolicy::is_operator`]: a human account with
//! authority over the repository — never an App or bot, however trusted its
//! markers are), whose first line is the marker:
//!
//! ```text
//! <!-- loom:ratification-key-request head=<sha> -->
//! ```
//!
//! or, for one key only, `<!-- loom:ratification-key-request head=<sha>
//! key=ee -->` (`ee` | `market`). The head is the PR's current head as the
//! operator writes it (`gh pr view <N> --json headRefOid`), in full and in
//! lowercase hex. A request naming any other head is ignored.
//!
//! The complete, trusted comment listing is the journal. For each request
//! comment and key, the first reservation in forge order wins. A claimant
//! must observe its own winning reservation before launching. Only a release
//! or consumption naming that reservation can change its state.

use super::ratification_attempts::{lock, LaneMemory};
use super::ratification_lane::{
    key_marked_with, reread_class, reviews_for, CommentSink, Key, KeyPost, PrSource, ReviewApps,
};
use std::sync::Mutex;

/// The request marker's opening (`<!-- loom:ratification-key-request
/// head=`): a trusted comment by an operator whose **first line** is
/// `<!-- loom:ratification-key-request head=<sha> -->` or
/// `<!-- loom:ratification-key-request head=<sha> key=<ee|market> -->` is a
/// request.
pub const REQUEST_MARKER: &str = "<!-- loom:ratification-key-request head=";

/// The consumption record's opening line (`<!-- loom:ratification-key-request
/// consumed head=<sha> keys=<k,k> by=<login> -->`).
pub const CONSUMED_PREFIX: &str = "<!-- loom:ratification-key-request consumed ";

/// One request or consumption record in the thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Marked {
    /// ID of the original request (absent from legacy receipts).
    pub request_id: Option<u64>,
    /// The comment's index among the comments read, oldest first.
    pub at: usize,
    /// The keys it names, in dispatch order (EE, then market). For a
    /// standing request: the keys of it not yet consumed.
    pub keys: Vec<Key>,
    /// The `by=` login a consumption record cites.
    pub by: Option<String>,
}

/// What the PR's trusted thread says about operator requests at one head.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Reading {
    /// The keys a standing request names, in dispatch order: the keys the
    /// attempt cap does not hold this pass.
    pub lifted: Vec<Key>,
    /// Standing requests at the head, oldest first.
    pub standing: Vec<Marked>,
    /// Consumption records at the head, oldest first.
    pub consumed: Vec<Marked>,
    /// Active reservations, including a launch whose outcome is unknown.
    pub reserved: Vec<Reservation>,
    /// Requests naming another head: the head each names. Dispatch nothing.
    pub stale: Vec<(Marked, String)>,
    /// Well-formed request markers whose author is not an operator. Prose.
    pub untrusted: Vec<Marked>,
}

/// Identifies one attempt to exercise one key of a particular request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reservation {
    pub request_id: u64,
    pub key: Key,
    claim: uuid::Uuid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Event {
    Reserved,
    Released,
    Consumed,
}

impl Event {
    fn wire(self) -> &'static str {
        match self {
            Self::Reserved => "reserved",
            Self::Released => "released",
            Self::Consumed => "consumed",
        }
    }
}

impl Reservation {
    pub(super) fn new(request_id: u64, key: Key) -> Self {
        Self {
            request_id,
            key,
            claim: uuid::Uuid::new_v4(),
        }
    }

    pub(super) fn record(&self, event: Event, head: &str) -> String {
        let state = event.wire();
        format!(
            "<!-- loom:ratification-key-request {state} head={head} request={} key={} claim={} -->\n\
             [Operator request](#issuecomment-{}) · {} at {head} · {state}.",
            self.request_id, self.key.wire(), self.claim, self.request_id, self.key.wire()
        )
    }

    fn parse(body: &str, head: &str) -> Option<(Event, Self)> {
        let mut fields = body
            .lines()
            .next()?
            .trim()
            .strip_prefix("<!-- loom:ratification-key-request ")?
            .strip_suffix(" -->")?
            .split(' ');
        let event = match fields.next()? {
            "reserved" => Event::Reserved,
            "released" => Event::Released,
            "consumed" => Event::Consumed,
            _ => return None,
        };
        if !fields
            .next()?
            .strip_prefix("head=")?
            .eq_ignore_ascii_case(head)
        {
            return None;
        }
        let request_id = fields.next()?.strip_prefix("request=")?.parse().ok()?;
        let key = key_named(fields.next()?.strip_prefix("key=")?)?;
        let claim = fields.next()?.strip_prefix("claim=")?.parse().ok()?;
        (request_id != 0 && fields.next().is_none()).then_some((
            event,
            Self {
                request_id,
                key,
                claim,
            },
        ))
    }
}

impl Reading {
    fn reserved_key(&self, id: u64, key: Key) -> bool {
        self.reserved
            .iter()
            .any(|r| r.request_id == id && r.key == key)
    }

    pub(super) fn available(&self, key: Key) -> Option<u64> {
        self.standing.iter().find_map(|s| {
            let id = s.request_id?;
            (s.keys.contains(&key) && !self.reserved_key(id, key)).then_some(id)
        })
    }

    fn apply(&mut self, at: usize, event: Event, reservation: Reservation) {
        let id = Some(reservation.request_id);
        let key = reservation.key;
        let Some(request) = self
            .standing
            .iter_mut()
            .find(|s| s.request_id == id && s.keys.contains(&key))
        else {
            return;
        };
        if event == Event::Reserved {
            if !self.reserved_key(reservation.request_id, key) {
                self.reserved.push(reservation);
            }
            return;
        }
        // A losing claim is never queued. Its release cannot free a winner,
        // nor can a duplicate completion spend a later operator's request.
        let Some(index) = self.reserved.iter().position(|r| r == &reservation) else {
            return;
        };
        self.reserved.remove(index);
        if event == Event::Consumed {
            request.keys.retain(|k| *k != key);
            self.consumed.push(Marked {
                at,
                request_id: id,
                keys: vec![key],
                by: None,
            });
        }
    }
}

/// Retrying a terminal record must never retry the launch. A failed write
/// is kept until the forge acknowledges it or the PR leaves this head.
pub(super) struct Journal<'a> {
    pub repo: &'a str,
    pub sink: &'a dyn CommentSink,
    pub memory: &'a Mutex<LaneMemory>,
    /// Which forms of a key's review count (#17858): a reservation finds
    /// the requested key already satisfied by the same rule as selection.
    pub apps: &'a ReviewApps,
}

impl Journal<'_> {
    fn finish(&self, pr: u64, head: &str, body: String) {
        if let Err(why) = self.sink.post(pr, &body) {
            log::warn!(
                "ratification_lane: {}#{pr}: request receipt will be retried: {why}",
                self.repo
            );
            lock(self.memory)
                .request_receipts
                .entry((self.repo.to_owned(), pr, head.to_owned()))
                .or_default()
                .push(body);
        }
    }

    pub fn retry(&self, listed: &std::collections::HashSet<(u64, String)>) {
        let pending: Vec<_> = {
            let mut memory = lock(self.memory);
            memory
                .request_receipts
                .extract_if(|(repo, pr, head), _| {
                    repo == self.repo && listed.contains(&(*pr, head.clone()))
                })
                .collect()
        };
        for ((_, pr, head), bodies) in pending {
            for body in bodies {
                self.finish(pr, &head, body);
            }
        }
    }
}

impl Reservation {
    /// Observe the winner on the complete, forge-ordered thread. Seeing an
    /// older snapshot (even one with no competitor) never grants admission:
    /// our exact nonce must be the active claim for the operator's comment.
    pub(super) fn acquire(
        &self,
        pr: u64,
        head: &str,
        block: &str,
        prs: &dyn PrSource,
        journal: &Journal<'_>,
    ) -> Result<(), KeyPost> {
        // A read the router shed is not the forge's refusal (#17855): it
        // withholds the key as `read_shed` and counts no attempt.
        let failed = |why: String| KeyPost::Withheld(reread_class(&why), why);
        let check_head = || match prs.live_head(pr) {
            Ok(live) if live.eq_ignore_ascii_case(head) => Ok(()),
            Ok(live) => {
                Err(KeyPost::Superseded(format!("request names {head}, live head is {live}")))
            }
            Err(why) => Err(failed(format!("live head unreadable: {why}"))),
        };
        if lock(journal.memory).request_receipts.contains_key(&(
            journal.repo.to_owned(),
            pr,
            head.to_owned(),
        )) {
            return Err(failed("waiting for a prior request receipt to reach the forge".into()));
        }
        check_head()?;
        let admission = (|| {
            journal
                .sink
                .post(pr, &self.record(Event::Reserved, head))
                .map_err(failed)?;
            let comments = prs.trusted_comments(pr).map_err(failed)?;
            let reviews = reviews_for(journal.apps, prs, pr).map_err(failed)?;
            if !on_thread(&comments, head).reserved.contains(self) {
                return Err(KeyPost::Superseded(
                    "this reservation did not win the requested key".into(),
                ));
            }
            if key_marked_with(journal.apps, &comments, &reviews, self.key, head, block).is_some() {
                return Err(KeyPost::Superseded(
                    "the requested key already has a current-head marker".into(),
                ));
            }
            check_head()
        })();
        if admission.is_err() {
            // Even a POST with a lost response may have landed. A release
            // names only this nonce; it cannot release another host's claim.
            self.finish(pr, head, Event::Released, journal);
        }
        admission
    }

    pub(super) fn finish(&self, pr: u64, head: &str, event: Event, journal: &Journal<'_>) {
        journal.finish(pr, head, self.record(event, head));
    }
}

/// A full head as a request names it: 40 lowercase hex characters. The
/// canonical key marker's own rule — an uppercase SHA is no head here.
#[must_use]
pub fn is_lower_head(head: &str) -> bool {
    head.len() == 40
        && head
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The key a request names: `ee` or `market`; anything else is no key.
#[must_use]
pub fn key_named(name: &str) -> Option<Key> {
    match name {
        "ee" => Some(Key::Ee),
        "market" => Some(Key::Market),
        _ => None,
    }
}

fn in_dispatch_order(keys: Vec<Key>) -> Vec<Key> {
    [Key::Ee, Key::Market]
        .into_iter()
        .filter(|k| keys.contains(k))
        .collect()
}

/// The request a comment body carries: `Some` only when its first line is
/// the marker with a well-formed lowercase head and, at most, one
/// well-formed `key=`. Anything else on the line — a short, uppercase or
/// non-hex head, an unknown key, a second field — is not a request.
#[must_use]
pub fn parse(body: &str) -> Option<(String, Vec<Key>)> {
    let first = body.lines().next()?.trim();
    let rest = first.strip_prefix(REQUEST_MARKER)?.strip_suffix(" -->")?;
    let (head, key) = match rest.split_once(' ') {
        None => (rest, None),
        Some((head, field)) => (head, Some(field.strip_prefix("key=")?)),
    };
    if !is_lower_head(head) {
        return None;
    }
    let keys = match key {
        None => vec![Key::Ee, Key::Market],
        Some(name) => vec![key_named(name)?],
    };
    Some((head.to_owned(), keys))
}

/// The consumption record a comment body carries: the head, the keys spent
/// and the `by=` login it cites. `keys=` is one or both keys, in dispatch
/// order.
#[must_use]
pub fn parse_consumed(body: &str) -> Option<(String, Vec<Key>, Option<String>)> {
    let first = body.lines().next()?.trim();
    let rest = first.strip_prefix(CONSUMED_PREFIX)?.strip_suffix(" -->")?;
    let mut fields = rest.split(' ');
    let head = fields.next()?.strip_prefix("head=")?;
    if !is_lower_head(head) {
        return None;
    }
    let keys: Vec<Key> = fields
        .next()?
        .strip_prefix("keys=")?
        .split(',')
        .map(key_named)
        .collect::<Option<Vec<_>>>()?;
    if keys.is_empty() || keys.len() > 2 || in_dispatch_order(keys.clone()) != keys {
        return None;
    }
    let by = match fields.next() {
        None => None,
        Some(by) => Some(by.strip_prefix("by=")?.to_owned()),
    };
    (fields.next().is_none()).then_some((head.to_owned(), keys, by))
}

/// The request comment's body for `keys` at `head` (#17493): the marker
/// first, then one line for humans. What [`parse`] reads back.
#[must_use]
pub fn request_body(head: &str, keys: &[Key]) -> String {
    let names: Vec<&str> = keys.iter().map(|k| k.wire()).collect();
    let key = match keys {
        [one] => format!(" key={}", one.wire()),
        _ => String::new(),
    };
    let short: String = head.chars().take(12).collect();
    format!(
        "{REQUEST_MARKER}{head}{key} -->\n\
         Operator request: run the {} key{} at `{short}` (#17493).",
        names.join(" and "),
        if names.len() == 1 { "" } else { "s" },
    )
}

/// `keys` as a record's `keys=` field: `ee`, `market` or `ee,market`.
#[must_use]
pub fn keys_wire(keys: &[Key]) -> String {
    keys.iter().map(|k| k.wire()).collect::<Vec<_>>().join(",")
}

/// Fixture for a receipt from a version predating per-request reservations.
#[cfg(test)]
pub(crate) fn consumed_body(head: &str, keys: &[Key], by: &str) -> String {
    format!("{CONSUMED_PREFIX}head={head} keys={} by={by} -->", keys_wire(keys))
}

/// Read the requests off a PR's **trusted** thread: `comments` oldest first,
/// each with whether its author is an operator, and the PR's current
/// `head`.
///
/// - A request counts only when an operator wrote it: anyone else's marker —
///   an outsider's, or a trusted App's — is prose ([`Reading::untrusted`]).
/// - A request naming another head is ignored ([`Reading::stale`]).
/// - A reservation holds a key on the specific request it cites. Releasing or
///   consuming it requires the winning nonce. Historical receipts without an
///   ID spend the oldest matching request, as they did when issued.
/// - A key is **lifted** ([`Reading::lifted`]) while some standing request
///   names it. The oldest request is spent first, so a later request by the
///   same operator at the same head lifts the key again once the first is
///   consumed.
#[must_use]
pub fn read<'a>(
    comments: impl IntoIterator<Item = (Option<u64>, bool, &'a str)>,
    head: &str,
) -> Reading {
    let mut reading = Reading::default();
    for (at, (request_id, operator, body)) in comments.into_iter().enumerate() {
        if let Some((named, keys)) = parse(body) {
            let marked = Marked {
                at,
                request_id,
                keys,
                by: None,
            };
            if !operator {
                reading.untrusted.push(marked);
            } else if named.eq_ignore_ascii_case(head) {
                reading.standing.push(marked);
            } else {
                reading.stale.push((marked, named));
            }
            continue;
        }
        if let Some((event, reservation)) = Reservation::parse(body, head) {
            reading.apply(at, event, reservation);
            continue;
        }
        // Older versions wrote a receipt without either a request or a claim ID.
        let Some((named, keys, by)) = parse_consumed(body) else {
            continue;
        };
        if !named.eq_ignore_ascii_case(head) {
            continue;
        }
        for key in &keys {
            if let Some(spent) = reading.standing.iter_mut().find(|s| s.keys.contains(key)) {
                spent.keys.retain(|k| k != key);
            }
        }
        reading.standing.retain(|s| !s.keys.is_empty());
        reading.consumed.push(Marked {
            at,
            request_id: None,
            keys,
            by,
        });
    }
    reading.standing.retain(|s| !s.keys.is_empty());
    reading.lifted = [Key::Ee, Key::Market]
        .into_iter()
        .filter(|key| reading.available(*key).is_some())
        .collect();
    reading
}

/// The keys of `comments` a standing operator request names at `head_sha`:
/// what selection and the lane's re-check ask.
#[must_use]
pub fn lifted_keys(
    comments: &[crate::champion_hold::ratification::Comment],
    head_sha: &str,
) -> Vec<Key> {
    on_thread(comments, head_sha).lifted
}

pub(super) fn on_thread(
    comments: &[crate::champion_hold::ratification::Comment],
    head_sha: &str,
) -> Reading {
    read(comments.iter().map(|c| (c.id, c.operator, c.body.as_str())), head_sha)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::champion_hold::ratification::Comment;

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
    const OTHER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn marker(head: &str) -> String {
        format!("<!-- loom:ratification-key-request head={head} -->")
    }

    fn thread(comments: &[Comment], head: &str) -> Reading {
        on_thread(comments, head)
    }

    #[test]
    fn the_marker_takes_a_full_lowercase_head_and_at_most_one_key() {
        assert_eq!(parse(&marker(HEAD)), Some((HEAD.to_owned(), vec![Key::Ee, Key::Market])));
        assert_eq!(
            parse(&format!("<!-- loom:ratification-key-request head={HEAD} key=market -->")),
            Some((HEAD.to_owned(), vec![Key::Market]))
        );
        assert_eq!(
            parse(&format!(
                "<!-- loom:ratification-key-request head={HEAD} key=ee -->\nPlease run it \
                 before the release cut."
            )),
            Some((HEAD.to_owned(), vec![Key::Ee])),
            "the rest of the comment is the operator's note"
        );
        // A web-UI body ends its lines with CRLF.
        assert_eq!(
            parse(&format!("<!-- loom:ratification-key-request head={HEAD} -->\r\nthanks")),
            Some((HEAD.to_owned(), vec![Key::Ee, Key::Market]))
        );
    }

    #[test]
    fn the_marker_rejects_a_malformed_head_and_anything_else_on_its_line() {
        for not_a_request in [
            format!("<!-- loom:ratification-key-request head={} -->", &HEAD[..12]),
            format!("<!-- loom:ratification-key-request head={HEAD}{HEAD} -->"),
            format!("<!-- loom:ratification-key-request head={} -->", HEAD.to_uppercase()),
            format!(
                "<!-- loom:ratification-key-request head={} -->",
                HEAD.replace('0', "g")
            ),
            format!("<!-- loom:ratification-key-request head={HEAD} key=EE -->"),
            format!("<!-- loom:ratification-key-request head={HEAD} key=both -->"),
            format!("<!-- loom:ratification-key-request head={HEAD} key=ee key=market -->"),
            format!("<!-- loom:ratification-key-request head={HEAD} keys=ee -->"),
            format!("<!-- loom:ratification-key-request head={HEAD} --> <!-- loom:ratification-key-request head={HEAD} -->"),
            format!("Run both keys.\n{}", marker(HEAD)),
            format!("> {}", marker(HEAD)),
            format!("<!-- loom:ratification-key-request  head={HEAD} -->"),
            "<!-- loom:ratification-key-request -->".to_string(),
            String::new(),
        ] {
            assert_eq!(parse(&not_a_request), None, "{not_a_request}");
        }
    }

    #[test]
    fn the_request_comment_composed_for_an_operator_reads_back_as_the_request() {
        for keys in [vec![Key::Ee, Key::Market], vec![Key::Ee], vec![Key::Market]] {
            let body = request_body(HEAD, &keys);
            assert_eq!(parse(&body), Some((HEAD.to_owned(), keys.clone())), "{body}");
        }
        assert_eq!(
            request_body(HEAD, &[Key::Market]),
            format!(
                "<!-- loom:ratification-key-request head={HEAD} key=market -->\n\
                 Operator request: run the market key at `0123456789ab` (#17493)."
            )
        );
        assert!(request_body(HEAD, &[Key::Ee, Key::Market])
            .contains("Operator request: run the ee and market keys at `0123456789ab` (#17493)."));
        assert_eq!(key_named("ee"), Some(Key::Ee));
        assert_eq!(key_named("EE"), None);
    }

    #[test]
    fn a_consumption_record_round_trips_and_rejects_a_drifted_line() {
        let body = consumed_body(HEAD, &[Key::Ee, Key::Market], "alice");
        assert_eq!(
            body.lines().next(),
            Some(
                &format!(
                    "<!-- loom:ratification-key-request consumed head={HEAD} keys=ee,market \
                 by=alice -->"
                )[..]
            )
        );
        assert_eq!(
            parse_consumed(&body),
            Some((HEAD.to_owned(), vec![Key::Ee, Key::Market], Some("alice".to_owned())))
        );
        let one = consumed_body(HEAD, &[Key::Market], "bob");
        assert_eq!(parse_consumed(&one).unwrap().1, vec![Key::Market]);
        for drifted in [
            format!("<-- loom:ratification-key-request consumed head={HEAD} keys=ee by=x -->"),
            format!("<!-- loom:ratification-key-request consumed head={HEAD} keys= by=x -->"),
            format!(
                "<!-- loom:ratification-key-request consumed head={HEAD} keys=market,ee by=x -->"
            ),
            format!("<!-- loom:ratification-key-request consumed head={HEAD} by=x -->"),
            format!("<!-- loom:ratification-key-request consumed head={HEAD} keys=ee,ee by=x -->"),
            format!("<!-- loom:ratification-key-request consumed keys=ee head={HEAD} by=x -->"),
            format!(
                "<!-- loom:ratification-key-request consumed head={HEAD} keys=ee by=x extra=1 -->"
            ),
            format!(
                "<!-- loom:ratification-key-request consumed head={} keys=ee -->",
                OTHER.to_uppercase()
            ),
        ] {
            assert_eq!(parse_consumed(&drifted), None, "{drifted}");
        }
        // A request marker is not a record, nor the reverse.
        assert_eq!(parse_consumed(&marker(HEAD)), None);
        assert_eq!(parse(&body), None);
    }

    #[test]
    fn an_operator_request_at_the_current_head_lifts_its_keys() {
        let comments = vec![Comment::by_operator(1, "alice", &marker(HEAD))];
        let reading = thread(&comments, HEAD);
        assert_eq!(reading.lifted, vec![Key::Ee, Key::Market]);
        assert_eq!(reading.standing.len(), 1);
        assert!(reading.consumed.is_empty() && reading.stale.is_empty());
        assert_eq!(
            reading.standing[0],
            Marked {
                request_id: Some(1),
                at: 0,
                keys: vec![Key::Ee, Key::Market],
                by: None
            }
        );
        // The head is matched without regard to case, like every head rule.
        assert_eq!(thread(&comments, &HEAD.to_uppercase()).lifted, vec![Key::Ee, Key::Market]);
    }

    #[test]
    fn a_request_by_anyone_but_an_operator_is_prose() {
        for author in ["outsider", "loom-fleet-dispatch[bot]", "alice"] {
            let comments = vec![Comment::new(author, &marker(HEAD))];
            let reading = thread(&comments, HEAD);
            assert!(reading.lifted.is_empty(), "{author}");
            assert!(reading.standing.is_empty(), "{author}");
            assert_eq!(reading.untrusted.len(), 1, "{author}: named, so reportable");
        }
    }

    #[test]
    fn a_request_for_another_head_lifts_nothing() {
        let comments = vec![Comment::by_operator(1, "alice", &marker(OTHER))];
        let reading = thread(&comments, HEAD);
        assert!(reading.lifted.is_empty() && reading.standing.is_empty());
        assert_eq!(reading.stale.len(), 1);
        assert_eq!(reading.stale[0].1, OTHER);
        // At the head it names it stands.
        assert_eq!(thread(&comments, OTHER).lifted, vec![Key::Ee, Key::Market]);
    }

    #[test]
    fn a_record_spends_the_oldest_request_naming_each_of_its_keys() {
        let record = consumed_body(HEAD, &[Key::Market], "alice");
        let comments = vec![
            Comment::new("bob", "an unrelated trusted comment"),
            Comment::by_operator(1, "alice", &marker(HEAD)),
            Comment::new("loom[bot]", &record),
        ];
        let reading = thread(&comments, HEAD);
        assert_eq!(reading.lifted, vec![Key::Ee], "the market key is spent");
        assert_eq!(reading.standing[0].keys, vec![Key::Ee]);
        assert_eq!(reading.consumed[0].by.as_deref(), Some("alice"));
        assert!(reading.untrusted.is_empty() && reading.stale.is_empty());

        // A second request after the record stands whole again.
        let comments = vec![
            Comment::by_operator(1, "alice", &marker(HEAD)),
            Comment::new("loom[bot]", &record),
            Comment::by_operator(1, "alice", &marker(HEAD)),
        ];
        assert_eq!(
            thread(&comments, HEAD).lifted,
            vec![Key::Ee, Key::Market],
            "a spent request never consumes a later one"
        );

        // Both keys spent: nothing stands.
        let both = consumed_body(HEAD, &[Key::Ee, Key::Market], "alice");
        let comments = vec![
            Comment::by_operator(1, "alice", &marker(HEAD)),
            Comment::new("loom[bot]", &both),
        ];
        let reading = thread(&comments, HEAD);
        assert!(reading.lifted.is_empty() && reading.standing.is_empty());
        assert_eq!(reading.consumed.len(), 1);
    }

    #[test]
    fn a_record_for_another_head_spends_nothing() {
        let comments = vec![
            Comment::by_operator(1, "alice", &marker(HEAD)),
            Comment::new("loom[bot]", &consumed_body(OTHER, &[Key::Ee, Key::Market], "alice")),
        ];
        assert_eq!(thread(&comments, HEAD).lifted, vec![Key::Ee, Key::Market]);
    }

    #[test]
    fn lifted_keys_is_the_lane_shortcut_for_the_reading() {
        let comments = vec![Comment::by_operator(
            1,
            "alice",
            &format!("<!-- loom:ratification-key-request head={HEAD} key=market -->"),
        )];
        assert_eq!(lifted_keys(&comments, HEAD), vec![Key::Market]);
        assert!(lifted_keys(&[], HEAD).is_empty());
    }
}
