//! The ratification reviewer lane's selection layer (#13187, step 1 of 3 of
//! #13186).
//!
//! Finds open PRs that need key reviews: exactly the PRs Champion's
//! ratification hold would hold ([`ratification::scan_complete`] is `Hold`; one shared
//! predicate, #13553). Selection is
//! [`find_candidates`]; [`run_lane`] (step 3, #13345) ties selection, the
//! step-2 dispatch and marker posting together. The forge is injected
//! ([`PrSource`], [`CommentSink`]) so every rule is unit-testable offline.
//!
//! # Fail closed
//!
//! A missing, disabled or malformed `ratificationLane` block yields
//! [`Config::disabled`]; [`find_candidates`] on a disabled config returns
//! nothing and never touches the source. A file list, a candidate file or a
//! comment history that cannot be read selects nothing and is counted
//! ([`find_candidates_counted`]): a failed read is never taken for an empty
//! answer (#15864).
//!
//! # What a tick reads
//!
//! [`run_lane_stats_with`] selects through [`super::ratification_settled`]
//! (#15864): what selection positively read about a PR at its head and base
//! is kept between ticks, so a PR that has not changed costs no forge read.
//!
//! Every forge read is booked under its inventoried operation (#15877,
//! #15912): the open-PR listing as `pr.list-open` (`ratification.pr_list`),
//! each changed files page as `pr.diff-and-files` (`ratification.pr_files`)
//! and each comment page as `comment.list` (`ratification.pr_comments`) — at
//! selection, again right before a candidate's dispatch and again right
//! before a marker is posted (#16859) — both through the shared conditional
//! reader, so an unchanged page answers `304` — the formal review history as
//! `review.list-formal`
//! (`ratification.pr_reviews`), each head-content read as `git.read-objects`
//! (`ratification.raw`), the PR's own record as `pr.view-state`
//! (`ratification.pr_head`) — at selection's file check and again right
//! before a [kept review](#kept-reviews-17855) is posted — an instruction
//! pin's commit resolution as `git.read-objects` (`ratification.pin_commit`)
//! and the target repo's visibility as `repo.view`
//! (`ratification.repo_private`).
//!
//! The PR's record and each page of its formal review history go out as
//! `gh api --include` (#17244): the facade reads a call's HTTP status and
//! rate-limit headers only from the status block that flag prints, so each
//! of those reads is booked measured — charged or failed, never
//! `unmeasured` — and the caller gets the body alone.
//!
//! # What a pass decided (#17492)
//!
//! Every open PR a pass's selection decides is one [`Decision`]
//! ([`find_candidates_decided`]) — the candidate no less than the PR passed
//! over: the detector's `Clear`, both keys marked, a failed read, the
//! independence rule. `decide_with_thread` is the one rule a tick and the read-only
//! status report both apply, and each decision is one
//! `ratification_lane.select` span ([`decision_span`]) when it changes and at
//! a refresh, so a `GATE: HOLD` the lane is not working on can be explained.
//!
//! # Read class (#15928)
//!
//! Every read a tick makes is a [`ReadClass::Hygiene`] read: the lane is a
//! background reviewer, so the router sheds its reads at the headroom
//! reserve (`forge.readPool.routing.shedPct`) before the last of a reader's
//! budget is spent, and that budget stays for the `Gate` reads a verdict or
//! a merge rests on. A shed read is an unread one: the pass selects nothing,
//! settles and posts nothing it did not positively read, and the next tick
//! reads again.
//! `ratification-lane status` reads the same endpoints as `Gate`
//! ([`GhPrSource::new`]): it is a report an operator acts on, not a pass.
//!
//! # Key marker (wire format, emitted by [`post_markers`], #15870)
//!
//! `<!-- RATIFY-KEY: <ee|market> verdict=<token> block=<owner/name#pr>
//! sha=<40-hex head> reviewer=<role> date=<ISO-8601> -->` — one line, in that
//! field order, the grammar of 2AMLogic/2am `ratification/protocol.md` §1.
//! It is the one shape the central `2am/ratification` gate and
//! `scripts/ratify-key.sh release` parse ([`scan_markers`] is its mirror), so
//! a verdict the lane posts is the verdict they read.
//!
//! A key is complete for a head when a trusted comment author (the source
//! returns trusted comments only; a marker from an untrusted author is prose,
//! `.loom/docs/comment-trust.md`) posted a marker for the **current** head —
//! whatever verdict it records. A PR is selected while any key is incomplete,
//! and a tick dispatches and posts **only the incomplete keys** (#14797): the
//! completed key consumes no instruction read, session or post and no
//! withheld count. A marker is posted only when the session's output parses
//! as that key's review ([`parse_review`], #13762): a session that stops
//! without a verdict posts nothing, so its head stays marker-less for that
//! key. A review that was written but gives no verdict is `no_verdict`
//! (#17687): the PR gets one fixed notice, and the key is held at that head
//! for the window rather than reviewed again.
//!
//! The market key may also rule that there is nothing for it to score:
//! `verdict=not-applicable` ([`Key::NOT_APPLICABLE`], #17857), for a PR that
//! changes nothing a buyer or a connected device could observe. The review
//! then lists every row the PR adds or changes with why each is out of
//! scope, and a review without that list is `verdict_invalid`, never
//! `no_verdict`: its verdict line was written. The marker completes the key
//! like any other; what clears it at the gate is
//! [`super::ratification_gate`].
//!
//! The lane's earlier `<!-- ratify:key=<k> sha=<sha> -->` line is **legacy**
//! ([`MarkerFormat::Legacy`]): still read, never written. It completes its
//! key (the review happened) but carries no verdict, so it never approves and
//! never supersedes a marker that carries one.
//!
//! # Duplicate mints (#16859)
//!
//! Selection's read of the comments and the post are minutes apart — a key's
//! session runs in between — and every host that manages a repo runs the lane
//! over it. So the lane re-reads the PR's trusted comments at both ends of
//! that session, through [`PrSource::trusted_comments`] under selection's own
//! eligibility rule ([`keys_marked`]):
//!
//! - **Before the dispatch** ([`run_lane_stats_with`]). A pass computes every
//!   selection up front and then runs its sessions one after another, so a
//!   candidate's missing keys can be a whole pass old by its turn. Right
//!   before [`super::ratification_dispatch::dispatch`] each key about to run
//!   is checked again: one already marked at the head is dropped, recorded
//!   [`KeyPost::Superseded`], and consumes no instruction read, session or
//!   post. A re-read the forge refused withholds the whole dispatch for that
//!   PR as [`WithheldClass::PostFailed`]; one the router shed withholds it as
//!   [`WithheldClass::ReadShed`], counted nowhere.
//! - **Before the post** ([`post_markers`]). A marker that lands while the
//!   session runs still makes the outcome [`KeyPost::Superseded`] and nothing
//!   is posted; a re-read the forge refused withholds the post as
//!   [`WithheldClass::PostFailed`], never minting blind, and one the router
//!   shed withholds it as [`WithheldClass::ReadShed`] and keeps the parsed
//!   review for a later pass.
//!
//! Together they narrow a duplicate mint to the window between the post-time
//! re-read and the post. They do not eliminate it, and no cross-host lock is
//! claimed.
//!
//! # Kept reviews (#17855)
//!
//! A shed read is not the forge's: no request was sent, and nothing about
//! the PR, the review or the forge was wrong. So a review that parsed and
//! whose post-time re-read was shed is not thrown away. It is kept on the
//! host ([`super::ratification_kept`], per workspace, written at once) and
//! the next pass posts it with no new session: the key is never dispatched
//! again while its review is kept — neither the attempt cap nor a backoff
//! holds it, since both bound sessions and this posts one — and the post is
//! made only after the head and the trusted comments were re-read
//! successfully ([`post_kept`]). The review is dropped when the PR has moved
//! to another head, when the key was marked meanwhile
//! ([`KeyPost::Superseded`]) or when the forge refused the post or a read
//! ([`WithheldClass::PostFailed`], a counted attempt as before). A shed read
//! is [`WithheldClass::ReadShed`]: one class on the tick, in the key span and
//! nowhere else — not in the ledger, so no cap ever holds a key for one.
//!
//! # Operator request (#17493)
//!
//! A human operator can ask for the keys at a PR's head
//! ([`super::ratification_request`]): one comment whose first line names the
//! head, and optionally one key. A current-head request by an operator
//! selects the PR for the named keys that are still missing there, ahead of
//! the predicate — a PR no file of which declares ratification-by-merge is
//! selected too — and the attempt cap does not hold those keys. It lifts
//! nothing else: a backoff still holds its key, the session that built the
//! PR is still refused, and the review is still this lane's own. Before the
//! requested keys' sessions launch the lane posts the request's consumption
//! record, so a host that reads it next dispatches nothing under the spent
//! request; the pre-dispatch re-check reads that record with the markers.
//!
//! A request can land on any PR, so a PR the predicate passed over has its
//! thread read once per change of the listing's `updated_at`
//! ([`PrSource::thread_moved`]) and not between changes: an idle tick still
//! costs nothing per PR.

use super::ratification_app::PostError;
use super::ratification_attempts::{self, LaneMemory};
use crate::champion_hold::ratification::{self, ChangedFile, Comment, Verdict};
use crate::forge_identity::ReadClass;
use crate::park_record::blank_block_code;
use crate::role_runner::ratification_settled::PrAt;
use regex::Regex;
use serde_json::Value;
use std::borrow::Cow;

/// Where an instruction set is pinned (fetched in step 2, only parsed here).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pin {
    pub repo: String,
    pub path: String,
    pub commit: String,
}

/// Which forms of a key's review count (#17858): `ratificationLane.reviewApps.counts`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Form {
    /// Only a trusted comment marker — the default, so Loom without the
    /// setting behaves as it did.
    #[default]
    Comments,
    /// A comment marker, or a qualifying review from the key's App
    /// ([`app_marker`]). When a key has both at a head, the App review
    /// decides ([`resolve_status_in_forms`]).
    Either,
    /// Only a qualifying review from the key's App: a comment marker marks
    /// nothing, whoever posted it.
    Reviews,
}

impl Form {
    /// The setting's value.
    #[must_use]
    pub fn wire(self) -> &'static str {
        match self {
            Form::Comments => "comments",
            Form::Either => "either",
            Form::Reviews => "reviews",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "comments" => Some(Self::Comments),
            "either" => Some(Self::Either),
            "reviews" => Some(Self::Reviews),
            _ => None,
        }
    }

    /// Whether a key can be completed by a review: `Either` and `Reviews`
    /// read the PR's formal review history, `Comments` never does.
    #[must_use]
    pub fn reads_reviews(self) -> bool {
        self != Self::Comments
    }
}

/// Where a key's finished review is sent, and whose formal reviews are that
/// key's (#17858): `ratificationLane.reviewApps.<ee|market>`. The endpoint
/// holds the App's keys ([`super::ratification_app`]); `account_id` is the
/// **account id of the App's bot** (`user.id` on a review it submitted — the
/// id of `my-app[bot]`, not the App's own numeric id), which is how a review
/// is matched to the key, never by a name in the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct App {
    /// The review-posting endpoint, `https://…` (or loopback `http`).
    pub endpoint: String,
    /// The App bot's account id: `user.id` on its reviews.
    pub account_id: u64,
    /// The owner-only file of the endpoint's credential headers
    /// ([`super::ratification_app`]); `None` sends none.
    pub headers_file: Option<std::path::PathBuf>,
}

/// The `ratificationLane.reviewApps` block: which forms count, and the App
/// of each key that posts as one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewApps {
    pub form: Form,
    pub ee: Option<App>,
    pub market: Option<App>,
}

impl ReviewApps {
    /// The block from the effective config document, wherever a reader of
    /// keys is, independently of whether a reviewer can run on this host.
    /// An explicit but invalid policy cannot establish any key verdict.
    pub fn from_effective(effective: &Value) -> Result<Self, String> {
        Self::from_block(&effective["ratificationLane"])
    }

    /// The inputs that decide which reviews count, independent of posting credentials.
    pub(crate) fn policy_key(&self) -> String {
        format!(
            "{}:{}:{}",
            self.form.wire(),
            self.ee.as_ref().map_or(0, |a| a.account_id),
            self.market.as_ref().map_or(0, |a| a.account_id)
        )
    }

    /// The App configured for `key`.
    #[must_use]
    pub fn app(&self, key: Key) -> Option<&App> {
        match key {
            Key::Ee => self.ee.as_ref(),
            Key::Market => self.market.as_ref(),
        }
    }

    /// Whether any read under this block needs the PR's formal reviews.
    #[must_use]
    pub fn reads_reviews(&self) -> bool {
        self.form.reads_reviews()
    }

    /// The form a key's review is posted in: an App review when the key has
    /// an endpoint, else a comment marker.
    #[must_use]
    pub fn posted_form(&self, key: Key) -> MarkerForm {
        if self.app(key).is_some() {
            MarkerForm::Review
        } else {
            MarkerForm::Comment
        }
    }

    /// The block from the effective config document. An invalid policy also turns the lane off
    /// ([`Config::from_effective`]): a key given an endpoint while only
    /// comments count could never complete, and `reviews` without an App
    /// for each key leaves a key nothing could ever clear. An absent block
    /// is the default.
    fn from_block(block: &Value) -> Result<Self, String> {
        let Some(apps) = block.get("reviewApps") else {
            return Ok(Self::default());
        };
        if apps.is_null() {
            return Ok(Self::default());
        }
        let refused = |why: &str| Err(why.to_string());
        if !apps.is_object() {
            return refused("reviewApps must be an object");
        }
        let form = match apps.get("counts") {
            None | Some(Value::Null) => Form::Comments,
            Some(v) => match v.as_str().and_then(Form::parse) {
                Some(form) => form,
                None => {
                    return refused("reviewApps.counts must be `comments`, `either` or `reviews`")
                }
            },
        };
        let app = |name: &str| -> Result<Option<App>, String> {
            let Some(v) = apps.get(name).filter(|v| !v.is_null()) else {
                return Ok(None);
            };
            let bad = |why: String| format!("reviewApps.{name}: {why}");
            if !v.is_object() {
                return Err(bad("must be an object".into()));
            }
            let field = |f: &str| {
                v.get(f)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            };
            let endpoint = field("endpoint")
                .ok_or_else(|| bad("`endpoint` is missing or blank".into()))?
                .to_string();
            let account_id = v
                .get("accountId")
                .and_then(Value::as_u64)
                .filter(|id| *id > 0)
                .ok_or_else(|| {
                    bad("`accountId` must be the App bot's positive account id".into())
                })?;
            let headers_file = match &v.get("headersFile") {
                None | Some(Value::Null) => None,
                Some(Value::String(p)) if !p.trim().is_empty() => {
                    Some(std::path::PathBuf::from(p.trim()))
                }
                Some(_) => return Err(bad("`headersFile` must be a path".into())),
            };
            Ok(Some(App {
                endpoint,
                account_id,
                headers_file,
            }))
        };
        let (ee, market) = (app("ee")?, app("market")?);
        if ee
            .as_ref()
            .zip(market.as_ref())
            .is_some_and(|(e, m)| e.account_id == m.account_id)
        {
            return refused("reviewApps.ee and reviewApps.market name the same accountId: each key needs its own App");
        }
        match form {
            Form::Comments if ee.is_some() || market.is_some() => {
                return refused(
                    "a key has an App while reviewApps.counts is `comments`: a review that \
                     posts as an App could never complete; set `counts` to `either` or `reviews`",
                );
            }
            Form::Reviews if ee.is_none() || market.is_none() => {
                return refused(
                    "reviewApps.counts is `reviews` but a key has no App: nothing could ever \
                     clear it",
                );
            }
            _ => {}
        }
        Ok(ReviewApps { form, ee, market })
    }
}

/// The formal reviews by the configured review Apps that a reader read
/// beside a PR's comments (#17858), with the config they were read under:
/// what the gather's thread and Champion's hold carry, so the keys are read
/// by the forms that count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppReviews {
    pub apps: ReviewApps,
    pub reviews: Vec<Review>,
}

impl AppReviews {
    /// Read the formal history only when this workspace counts it. The lane,
    /// gather and live write-boundary rechecks share this strict REST reader.
    pub(crate) fn read(
        apps: &ReviewApps,
        source: &GhPrSource<'_>,
        pr: u64,
    ) -> Result<Option<Self>, String> {
        if !apps.reads_reviews() {
            return Ok(None);
        }
        Ok(Some(Self {
            apps: apps.clone(),
            reviews: source.reviews(pr)?,
        }))
    }

    /// The chronological evidence for cap and grant decisions. Only the
    /// authenticated key marker of an App review has authority here. Grant
    /// identity, Judge verdicts and cap records remain the comments' own.
    pub(crate) fn verdict_records(&self, comments: &[Value], block: &str) -> Vec<Value> {
        let app_heads: std::collections::HashSet<_> = self
            .reviews
            .iter()
            .map(|review| (review.author_id, review.commit_id.as_str()))
            .collect();
        let mut comments = comments.to_vec();
        for comment in &mut comments {
            let Some(body) = comment["body"].as_str() else {
                continue;
            };
            let suppressed: std::collections::HashSet<_> = marker_lines(body)
                .into_iter()
                .filter(|(_, m)| {
                    self.apps.form == Form::Reviews
                        || !m.on_pr(block)
                        || self.apps.app(m.key).is_some_and(|app| {
                            app_heads.contains(&(app.account_id, m.sha.as_str()))
                        })
                })
                .map(|(index, _)| index)
                .collect();
            if !suppressed.is_empty() {
                // Retain line positions, including a non-marker first line.
                comment["body"] = Value::String(
                    body.lines()
                        .enumerate()
                        .map(|(i, line)| {
                            if suppressed.contains(&i) {
                                "[superseded key marker]"
                            } else {
                                line
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
            }
        }
        // Timestamps have one-second resolution. A review tied with a cap
        // record is read before it (the record stands); tied with anything
        // else, such as a grant receipt, it is read after (it counts).
        let dates = comments
            .iter()
            .map(|c| {
                let cap = c["body"].as_str().is_some_and(|body| {
                    body.starts_with(crate::champion_hold::DOCTOR_CYCLE_CAP_MARKER)
                });
                crate::comment_trust::records::created_at(c)
                    .map(|at| at + chrono::Duration::nanoseconds(i64::from(cap)))
            })
            .collect::<Vec<_>>();
        let markers = app_review_bodies(&self.apps, &self.reviews, block)
            .into_iter()
            .map(|(at, body)| (at, serde_json::json!({"body": body, "created_at": at})))
            .collect();
        crate::champion_hold::review_thrash::splice_by_time(comments, &dates, markers)
    }
}

/// The `ratificationLane` block of `.loom/config.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub enabled: bool,
    pub ee: Option<Pin>,
    pub market: Option<Pin>,
    /// The hold's detector config (`champion.ratificationPaths` / `Phrases`),
    /// so selection and Champion's hold read the same predicate.
    pub hold: ratification::Config,
    /// Which forms of a key's review count, and the App of each key that
    /// posts as one (#17858). The default counts comment markers only.
    pub apps: ReviewApps,
}

impl Config {
    /// The fail-closed value: the lane never runs.
    #[must_use]
    pub fn disabled() -> Self {
        Config {
            enabled: false,
            ee: None,
            market: None,
            hold: ratification::Config::default(),
            apps: ReviewApps::default(),
        }
    }

    /// From the effective config document. Anything but a well-formed block
    /// with `enabled: true` yields [`Config::disabled`].
    #[must_use]
    pub fn from_effective(effective: &Value) -> Self {
        let Some(block) = crate::config_resolver::get_path(effective, "ratificationLane")
            .filter(|v| v.is_object())
        else {
            return Self::disabled();
        };
        if block.get("enabled").and_then(Value::as_bool) != Some(true) {
            return Self::disabled();
        }
        let pin = |key: &str| -> Option<Pin> {
            let p = block.get(key)?;
            let field = |f: &str| {
                p.get(f)
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
            };
            Some(Pin {
                repo: field("repo")?,
                path: field("path")?,
                commit: field("commit")?,
            })
        };
        let (ee, market) = (pin("ee"), pin("market"));
        // Both instruction pins are required; a half-configured lane is off.
        if ee.is_none() || market.is_none() {
            return Self::disabled();
        }
        // A refused `reviewApps` block is off too (#17858): logged once per
        // reason, since nothing else says why an enabled lane stays dark.
        let apps = match ReviewApps::from_block(block) {
            Ok(apps) => apps,
            Err(why) => {
                if warn_once(0, "ratificationLane", "review-apps-refused", &why) {
                    log::warn!("ratification_lane: reviewApps refused; the lane is off: {why}");
                }
                return Self::disabled();
            }
        };
        Config {
            enabled: true,
            ee,
            market,
            hold: ratification::Config::from_effective(effective),
            apps,
        }
    }
}

/// An open PR as the lane sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenPr {
    pub number: u64,
    /// May be absent for a deleted account. Selection uses session identity.
    pub author: Option<String>,
    pub head_sha: String,
    /// The branch the PR targets (`base.ref`). `None` when the listing shows
    /// none: such a PR is still reviewed, fresh on every tick — it is only
    /// never answered from memory, since its file list is `base..head`
    /// (#15877).
    pub base_ref: Option<String>,
    /// The listing's `updated_at`: the one signal, read with the listing
    /// itself, that something was added to the PR's thread — an operator's
    /// request among it (#17493). `None` when the listing showed none: the
    /// thread is then read as if it always moved.
    pub updated_at: Option<String>,
}

impl OpenPr {
    pub(crate) fn at<'a>(&'a self, repo: &'a str) -> PrAt<'a> {
        PrAt {
            repo,
            pr: self.number,
            head_sha: &self.head_sha,
            base_ref: self.base_ref.as_deref(),
        }
    }
}

/// The forge, injected.
pub trait PrSource {
    fn open_prs(&self) -> Vec<OpenPr>;
    /// Fresh head for an operator-requested dispatch. A missing PR or failed
    /// read never authorizes a launch.
    fn live_head(&self, pr: u64) -> Result<String, String> {
        self.open_prs()
            .into_iter()
            .find(|p| p.number == pr)
            .map(|p| p.head_sha)
            .ok_or_else(|| format!("open PR #{pr} was not found"))
    }
    /// The PR's change list with head content, as the hold's [`ratification::scan`]
    /// reads it. `Err` when the list itself could not be read (#15864): an
    /// unread list is not an empty one, and [`ratification::scan`] of no
    /// files is `Clear`. The files must match the supplied revision.
    /// A successfully verified empty list is `Ok(vec![])`.
    fn files(&self, at: PrAt<'_>, hold: &ratification::Config) -> Result<Vec<ChangedFile>, String>;
    /// The PR's comments by trusted authors only. `Err` when the listing
    /// or any record is unreadable, so incomplete history cannot authorize
    /// a rerun (#14797). A successfully read empty list is `Ok(vec![])`.
    fn trusted_comments(&self, pr: u64) -> Result<Vec<Comment>, String>;
    /// The PR's complete formal review history ([`Review`]), oldest first,
    /// read only when App reviews count ([`Form::reads_reviews`], #17858).
    /// `Err` when the listing or any record is unreadable: an unread history
    /// is unknown, never empty, so it can never show a key complete. A
    /// successfully read empty history is `Ok(vec![])`. The default answers
    /// `Err`: a source that reads no reviews fails closed under a config
    /// that needs them.
    fn reviews(&self, _pr: u64) -> Result<Vec<Review>, String> {
        Err("this source reads no formal review history".to_string())
    }
    /// Whether the PR's thread can have gained an operator's request since
    /// the source last read its comments (#17493). Asked of a PR the
    /// predicate passed over, before that read; `false` only when the source
    /// knows the thread did not move, so such a PR costs no read on an idle
    /// tick. The default answers `true`: a source that cannot say reads.
    fn thread_moved(&self, _pr: u64) -> bool {
        true
    }
    /// The `owner/name` this source serves, when it knows it: with a PR
    /// number it is the identity a marker's `block=` must name
    /// ([`keys_marked`]).
    fn nwo(&self) -> Option<&str> {
        None
    }
    /// Why the head content of `path` on `pr` could not be read (the `gh`
    /// exit status and bounded stderr), when the last [`PrSource::files`] call
    /// recorded one.
    fn read_failure(&self, _pr: u64, _path: &str) -> Option<String> {
        None
    }
    /// What the last [`Self::files`] call for `pr` was answered from when it
    /// did not read the forge (#15864): `None` when it was read. Selection
    /// reads an empty list for a settled `Clear` and a settled `Complete`
    /// alike, so only this tells them apart (#17492). Just
    /// [`super::ratification_settled::Remembered`] answers `Some`.
    fn settled(&self, _pr: u64) -> Option<Settled> {
        None
    }
}

/// Log-once-per-change gate. A failure repeats on every tick; the WARN is
/// emitted once per `(pr, head_sha, kind)` and again only when its reason text
/// changes. In-memory: resets with the daemon.
#[derive(Debug, Default)]
pub struct WarnDedup {
    seen: std::collections::HashMap<(u64, String, &'static str), String>,
}

impl WarnDedup {
    /// True when this `(pr, head_sha, kind, reason)` has not been logged yet.
    pub fn should_log(
        &mut self,
        pr: u64,
        head_sha: &str,
        kind: &'static str,
        reason: &str,
    ) -> bool {
        let key = (pr, head_sha.to_string(), kind);
        if self.seen.get(&key).is_some_and(|r| r == reason) {
            return false;
        }
        self.seen.insert(key, reason.to_string());
        true
    }
}

/// The process-wide gate the real lane logs through.
fn warn_once(pr: u64, head_sha: &str, kind: &'static str, reason: &str) -> bool {
    static GATE: std::sync::OnceLock<std::sync::Mutex<WarnDedup>> = std::sync::OnceLock::new();
    GATE.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .should_log(pr, head_sha, kind, reason)
}

/// The two review keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Key {
    Ee,
    Market,
}

/// What the finder decided for one PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    /// Needs the key reviews in `missing` (empty never appears: a PR with
    /// both keys complete is not selected at all).
    Candidate {
        pr: u64,
        head_sha: String,
        /// The keys still missing a current-head marker, EE-first (#14797).
        missing: Vec<Key>,
        /// The missing keys a standing operator request names at this head
        /// (#17493): the attempt cap does not hold them. Always a subset of
        /// `missing`, in the same order.
        lifted: Vec<Key>,
        /// The predicate passed the PR over and a request alone selected it
        /// (#17493): a lifted key the re-check finds no longer lifted has
        /// no claim left to run. A held PR's missing keys are candidates
        /// with or without a request.
        passed_over: bool,
    },
    /// Matches but must not be reviewed; the reason is recorded.
    Refused { pr: u64, reason: String },
}

/// What selection decided for one open PR (#17492), and why. The gate can
/// hold for keys at a head the lane passes over, and neither the tick's
/// counts nor a key span said which PR was passed over or for what reason.
/// [`Self::token`] and [`Self::reason`] are the bounded values a span
/// carries; `files` and `why` are for the read-only report and never leave
/// the process as telemetry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub pr: u64,
    /// The head it was decided at.
    pub head_sha: String,
    pub outcome: Outcome,
    /// Answered from what an earlier pass settled, with no forge read
    /// (#15864); only a [`Outcome::Clear`] or an [`Outcome::Complete`] is.
    pub settled: bool,
    /// The files the decision names: those that declare ratification, or
    /// those whose head content could not be read.
    pub files: Vec<String>,
    /// Why an unreadable change list or comment history could not be read.
    pub why: String,
}

/// The decision itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Dispatchable keys and the subset whose operator request lifts the cap.
    Eligible { missing: Vec<Key>, lifted: Vec<Key> },
    /// All otherwise dispatchable keys have an outstanding reservation.
    Reserved,
    /// No changed candidate file declares ratification-by-merge: the hold's
    /// detector is `Clear`, so nothing here waits on a key.
    Clear,
    /// Both keys are marked at this head: nothing is left to dispatch.
    Complete,
    /// A read failed, so nothing is selected (fail closed).
    Unreadable(Unread),
    /// The lane session is the session that built the PR.
    Refused { session: String },
}

/// Which read of a PR failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unread {
    /// The PR's change list.
    Files,
    /// The head content of a candidate file.
    Content,
    /// The trusted comment history.
    Comments,
    /// Only the check for a request on a detector-clear PR failed.
    Requests,
    /// The formal review history, read only when App reviews count (#17858).
    Reviews,
}

impl Unread {
    /// What the read is, for the status report.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Unread::Files => "change list",
            Unread::Content => "head content",
            Unread::Comments | Unread::Requests => "trusted comment history",
            Unread::Reviews => "formal review history",
        }
    }
}

impl Decision {
    /// What a pass does with it: the candidate to dispatch, the refusal to
    /// count, or nothing.
    #[must_use]
    fn selection(&self) -> Option<Selection> {
        match &self.outcome {
            Outcome::Eligible { missing, lifted } => Some(Selection::Candidate {
                pr: self.pr,
                head_sha: self.head_sha.clone(),
                missing: missing.clone(),
                lifted: lifted.clone(),
                passed_over: self.files.is_empty(),
            }),
            Outcome::Refused { session } => Some(Selection::Refused {
                pr: self.pr,
                reason: format!("lane session {session} is the session that built the PR"),
            }),
            Outcome::Clear | Outcome::Complete | Outcome::Reserved | Outcome::Unreadable(_) => None,
        }
    }

    /// The decision token of a `ratification_lane.select` span.
    #[must_use]
    pub fn token(&self) -> &'static str {
        match &self.outcome {
            Outcome::Eligible { .. } => "eligible",
            Outcome::Reserved => "reserved",
            Outcome::Clear => "clear",
            Outcome::Complete => "complete",
            Outcome::Unreadable(_) => "unreadable",
            Outcome::Refused { .. } => "refused",
        }
    }

    /// What qualifies the token on the span: how a `complete` was reached or
    /// which read failed. `None` when the decision needs no qualification.
    #[must_use]
    pub fn reason(&self) -> Option<&'static str> {
        match (&self.outcome, self.settled) {
            (_, true) => Some("settled"),
            (Outcome::Complete, false) => Some("marked"),
            (Outcome::Unreadable(Unread::Files), false) => Some("files"),
            (Outcome::Unreadable(Unread::Content), false) => Some("content"),
            (Outcome::Unreadable(Unread::Comments), false) => Some("comments"),
            (Outcome::Refused { .. }, false) => Some("builder_session"),
            (Outcome::Unreadable(Unread::Requests), false) => Some("request_comments"),
            (Outcome::Unreadable(Unread::Reviews), false) => Some("reviews"),
            (Outcome::Eligible { lifted, .. }, false) if !lifted.is_empty() => {
                Some("operator_request")
            }
            (Outcome::Eligible { .. } | Outcome::Clear | Outcome::Reserved, false) => None,
        }
    }
}

/// What a pass had settled about a PR's files and answered without a forge
/// read (#15864).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settled {
    /// Nothing at this head declares ratification.
    Clear,
    /// Something does, and both keys are marked at this head.
    Complete,
}

/// Whether Champion's ratification hold would hold this PR. An unreadable
/// candidate file is not selected (fail closed: never marker an unread file)
/// and is logged.
#[must_use]
pub fn matches_pr(pr: u64, files: &[ChangedFile], hold: &ratification::Config) -> bool {
    !matches!(
        match_state(pr, "", files, hold, &|_| None),
        MatchState::Clear | MatchState::Unreadable(_)
    )
}

/// Selection's view of one PR.
#[derive(Debug, Clone, PartialEq, Eq)]
enum MatchState {
    /// The files that declare ratification.
    Hold(Vec<String>),
    Clear,
    /// The candidate files whose head content could not be read, each with
    /// its read failure where the source recorded one.
    Unreadable(String),
}

/// [`ratification::scan_complete`] plus the unreadable WARN, with each path's read
/// failure (`detail`) in the reason and the WARN deduplicated per head.
fn match_state(
    pr: u64,
    head_sha: &str,
    files: &[ChangedFile],
    hold: &ratification::Config,
    detail: &dyn Fn(&str) -> Option<String>,
) -> MatchState {
    match ratification::scan_complete(files, hold) {
        Verdict::Hold(paths) => MatchState::Hold(paths),
        Verdict::Clear => MatchState::Clear,
        Verdict::Unreadable(paths) => {
            let reason = paths
                .iter()
                .map(|p| match detail(p) {
                    Some(d) => format!("{p} ({d})"),
                    None => p.clone(),
                })
                .collect::<Vec<_>>()
                .join(", ");
            if warn_once(pr, head_sha, "unreadable", &reason) {
                log::warn!("ratification_lane: PR #{pr} not selected; unreadable: [{reason}]");
            }
            MatchState::Unreadable(reason)
        }
    }
}

/// The sweep ids of the builder sessions recorded in `comments` by PR-lease
/// records (`<!-- loom:pr-lease[-released] role=builder ... sweep=<id> ... -->`).
#[must_use]
pub fn builder_sessions(comments: &[Comment]) -> Vec<String> {
    let re =
        Regex::new(r"<!--\s*loom:pr-lease(?:-released)?\s+role=builder\b[^>]*?\bsweep=([^\s>]+)")
            .expect("static");
    comments
        .iter()
        .flat_map(|c| re.captures_iter(&c.body).map(|m| m[1].to_string()))
        .collect()
}

/// Which keys carry a marker for `head_sha` in `comments`, on the PR that
/// `block_id` (`owner/name#<pr>`) names. The parser and the eligibility rule
/// are [`marker_for`] — the same one the status report uses
/// ([`resolve_status`]), so selection and the report cannot disagree.
#[must_use]
pub fn keys_marked(comments: &[Comment], head_sha: &str, block_id: &str) -> Vec<Key> {
    let mut keys = Vec::new();
    for c in comments {
        for key in [Key::Ee, Key::Market] {
            if marker_for(&c.body, key, head_sha, block_id).is_some() && !keys.contains(&key) {
                keys.push(key);
            }
        }
    }
    keys
}

/// The keys still missing a current-head marker, in dispatch order (EE, then
/// market). A key is complete regardless of the verdict its marker records:
/// `escalate` and `request-changes` reviews were still performed (#14797).
#[must_use]
pub fn missing_keys(comments: &[Comment], head_sha: &str, block_id: &str) -> Vec<Key> {
    let marked = keys_marked(comments, head_sha, block_id);
    [Key::Ee, Key::Market]
        .into_iter()
        .filter(|k| !marked.contains(k))
        .collect()
}

/// One formal review on a PR, as the App-review reader judges it (#17858):
/// a row of `repos/{owner}/{repo}/pulls/{n}/reviews`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Review {
    /// The forge-assigned review id — the tie-breaker between equal
    /// submission times (newer ids are newer reviews). A separate id space
    /// from a comment's.
    pub id: u64,
    pub submitted_at: chrono::DateTime<chrono::Utc>,
    /// `user.id`: the account that submitted the review. An App is matched
    /// on this ([`App::account_id`]), never on its login or on any name in
    /// the text.
    pub author_id: u64,
    /// The author's login (an App is `x[bot]`), for the report.
    pub author: String,
    /// `commit_id`: the head the review was submitted at.
    pub commit_id: String,
    /// `state` as the forge reports it: `APPROVED`, `CHANGES_REQUESTED`,
    /// `COMMENTED`, `DISMISSED` or `PENDING`.
    pub state: String,
    pub body: String,
    /// `html_url`: the link the report prints.
    pub url: String,
}

impl Review {
    /// The state of a review an administrator dismissed: whatever verdict
    /// it carried no longer stands, and it shadows the App's older reviews
    /// at that head ([`app_marker`]).
    pub const DISMISSED: &str = "DISMISSED";

    /// From a REST review record. `None` when a field the gate judges on (id,
    /// submission time, author account, commit, state, body, link) is missing
    /// or malformed: the caller treats that as an unreadable history, the
    /// same fail-closed contract as a malformed record in
    /// [`PrSource::trusted_comments`].
    #[must_use]
    pub fn from_record(row: &Value) -> Option<Self> {
        Some(Review {
            id: row
                .get("id")
                .and_then(Value::as_u64)
                .filter(|id| *id != 0)?,
            submitted_at: row
                .get("submitted_at")
                .and_then(Value::as_str)
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())?
                .with_timezone(&chrono::Utc),
            author_id: row
                .pointer("/user/id")
                .and_then(Value::as_u64)
                .filter(|id| *id != 0)?,
            author: row
                .pointer("/user/login")
                .and_then(Value::as_str)
                .filter(|login| !login.trim().is_empty())?
                .to_string(),
            commit_id: row
                .get("commit_id")
                .and_then(Value::as_str)
                .filter(|sha| is_full_sha(sha))?
                .to_ascii_lowercase(),
            state: row
                .get("state")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())?
                .to_ascii_uppercase(),
            body: row.get("body").and_then(Value::as_str)?.to_string(),
            url: row
                .get("html_url")
                .and_then(Value::as_str)
                .filter(|u| !u.trim().is_empty())?
                .to_string(),
        })
    }

    /// Whether the review was dismissed.
    #[must_use]
    pub fn dismissed(&self) -> bool {
        self.state == Self::DISMISSED
    }

    /// The reviews of a REST listing, oldest first. A draft the forge lists
    /// as `PENDING` has not been submitted — no time, no word — and is left
    /// out; every other row is [`Self::from_record`], so a malformed one
    /// makes the whole listing `None`: an unreadable history is never an
    /// empty one.
    #[must_use]
    pub fn from_listing(rows: &[Value]) -> Option<Vec<Self>> {
        rows.iter()
            .filter(|row| row.get("state").and_then(Value::as_str) != Some("PENDING"))
            .map(Self::from_record)
            .collect()
    }

    /// The review as the marker readers see a comment: its body with the
    /// identity the report links by, so [`MarkerLink::of`] judges a review
    /// and a comment by one rule.
    fn as_comment(&self) -> MarkerComment {
        MarkerComment {
            id: self.id,
            created_at: self.submitted_at,
            url: self.url.clone(),
            author: self.author.clone(),
            body: self.body.clone(),
            operator: false,
        }
    }
}

/// Where a key's effective marker was read from (#17858): a trusted comment,
/// or a formal review by the key's App.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerForm {
    Comment,
    Review,
}

impl MarkerForm {
    /// The name the report prints beside a link, and the value the
    /// `loom.ratification.form` span attribute carries.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            MarkerForm::Comment => "comment",
            MarkerForm::Review => "App review",
        }
    }

    /// The token a span carries.
    #[must_use]
    pub fn wire(self) -> &'static str {
        match self {
            MarkerForm::Comment => "comment",
            MarkerForm::Review => "review",
        }
    }
}

/// The review that is `key`'s at `head_sha` from the App configured for it
/// (#17858) — the one rule every reader of App reviews applies, as
/// [`marker_for`] is for comments:
///
/// - the author's account is the App's ([`App::account_id`]), never a name
///   in the text: a review by the other key's App, or by the shared bot, is
///   no review of this key;
/// - `commit_id` is the head, and the review's marker names the same key,
///   head and PR;
/// - of the App's reviews at that head the **newest** decides, by submission
///   time then id. One that was dismissed decides that the key has no review
///   there: the older approval under it is never exposed, so dismissing a
///   review cannot turn a holding gate into a passing one.
#[must_use]
pub fn app_marker(
    app: &App,
    key: Key,
    reviews: &[Review],
    head_sha: &str,
    block_id: &str,
) -> Option<(MarkerFound, Review)> {
    app_word(app, key, reviews, head_sha, block_id).flatten()
}

/// The App's **word** for `key` at `head_sha`: `None` when the App posted no
/// review there, so another form may speak for the key ([`Form::Either`]);
/// `Some(None)` when it did and its newest review there qualifies for
/// nothing — dismissed, or carrying no marker for this key, head and PR — so
/// no other form may: the App's word is that the key has no review; and
/// `Some(Some(_))` when that review is the key's ([`app_marker`]). Under
/// [`Form::Either`] a dismissed or empty App review shadows a comment marker
/// at the same head as much as a rejecting one outranks it, so a dismissal
/// can never bring an older comment approval back.
#[must_use]
pub(crate) fn app_word(
    app: &App,
    key: Key,
    reviews: &[Review],
    head_sha: &str,
    block_id: &str,
) -> Option<Option<(MarkerFound, Review)>> {
    let newest = reviews
        .iter()
        .filter(|r| r.author_id == app.account_id && r.commit_id.eq_ignore_ascii_case(head_sha))
        .max_by_key(|r| (r.submitted_at, r.id))?;
    Some(review_marker(newest, key, block_id).map(|(_, marker)| (marker, newest.clone())))
}

fn review_marker(review: &Review, key: Key, block: &str) -> Option<(usize, MarkerFound)> {
    if review.dismissed() {
        return None;
    }
    marker_lines(&review.body).into_iter().find(|(_, m)| {
        m.format == MarkerFormat::RatifyKey
            && m.key == key
            && m.sha.eq_ignore_ascii_case(&review.commit_id)
            && m.on_pr(block)
    })
}

/// Whether `key` is marked at `head_sha` by the forms that count in `apps`
/// (#17858): [`marker_for`] over `comments` in `Comments`; and over the
/// App's reviews too in `Either`; the App's reviews alone in `Reviews`, so a
/// comment marker marks nothing there. `reviews` is the history
/// [`reviews_for`] read; it is not looked at in `Comments`.
#[must_use]
pub fn key_marked_with(
    apps: &ReviewApps,
    comments: &[Comment],
    reviews: &[Review],
    key: Key,
    head_sha: &str,
    block_id: &str,
) -> Option<MarkerFound> {
    let by_comment = || {
        comments
            .iter()
            .find_map(|c| marker_for(&c.body, key, head_sha, block_id))
    };
    let by_review = || {
        apps.app(key)
            .and_then(|app| app_word(app, key, reviews, head_sha, block_id))
    };
    match apps.form {
        Form::Comments => by_comment(),
        // The App's word decides whenever it has one at the head, including
        // the word that the key has no review ([`app_word`]).
        Form::Either => match by_review() {
            Some(word) => word.map(|(found, _)| found),
            None => by_comment(),
        },
        Form::Reviews => by_review().flatten().map(|(found, _)| found),
    }
}

/// [`keys_marked`] under the forms that count in `apps` (#17858).
#[must_use]
pub fn keys_marked_with(
    apps: &ReviewApps,
    comments: &[Comment],
    reviews: &[Review],
    head_sha: &str,
    block_id: &str,
) -> Vec<Key> {
    [Key::Ee, Key::Market]
        .into_iter()
        .filter(|key| key_marked_with(apps, comments, reviews, *key, head_sha, block_id).is_some())
        .collect()
}

/// [`missing_keys`] under the forms that count in `apps` (#17858). `reviews`
/// is the history [`reviews_for`] read: an unread one is `Err`, since it can
/// prove no key missing nor complete.
pub fn missing_keys_with(
    apps: &ReviewApps,
    comments: &[Comment],
    reviews: Result<&[Review], &str>,
    head_sha: &str,
    block_id: &str,
) -> Result<Vec<Key>, String> {
    let marked = match reviews {
        Ok(reviews) => keys_marked_with(apps, comments, reviews, head_sha, block_id),
        Err(why) if apps.reads_reviews() => return Err((*why).to_string()),
        Err(_) => keys_marked_with(apps, comments, &[], head_sha, block_id),
    };
    Ok([Key::Ee, Key::Market]
        .into_iter()
        .filter(|k| !marked.contains(k))
        .collect())
}

/// The formal review history a reader of `pr` needs under `apps` (#17858):
/// none at all in `Comments` — the source is never asked, so the default
/// mode adds no read — and the complete history, or why it could not be
/// read, otherwise.
pub fn reviews_for(apps: &ReviewApps, src: &dyn PrSource, pr: u64) -> Result<Vec<Review>, String> {
    if apps.reads_reviews() {
        src.reviews(pr)
    } else {
        Ok(Vec::new())
    }
}

/// The reviews behind each App's word at a head (#17858), oldest first
/// with when each was submitted. Where [`app_marker`] accepts the newest of
/// an App's reviews at a head, these are that review and the earlier ones
/// there that are not dismissed and carry the key's marker for the head and
/// the PR `block_id` names, so the reader sees when the verdict's run began.
/// Where it does not, the head contributes nothing. A reader that weighs verdicts over a PR's **thread**
/// ([`crate::champion_hold::review_thrash`]) reads these beside the trusted
/// comment bodies, so it counts what the gate counts and nothing else.
#[must_use]
pub fn app_review_bodies(
    apps: &ReviewApps,
    reviews: &[Review],
    block_id: &str,
) -> Vec<(chrono::DateTime<chrono::Utc>, String)> {
    let mut out = Vec::new();
    for key in [Key::Ee, Key::Market] {
        let Some(app) = apps.app(key) else { continue };
        let mut heads = std::collections::BTreeMap::<_, Vec<&Review>>::new();
        for row in reviews.iter().filter(|r| r.author_id == app.account_id) {
            heads.entry(&row.commit_id).or_default().push(row);
        }
        for mut rows in heads.into_values() {
            rows.sort_by_key(|r| (r.submitted_at, r.id));
            // The newest review is the App's word: when it qualifies for
            // nothing, nothing under it is read.
            if rows
                .last()
                .is_some_and(|r| review_marker(r, key, block_id).is_none())
            {
                continue;
            }
            // Earlier reviews are kept so that a restated rejection does not
            // move the start of its run, as with comment markers.
            for review in rows {
                if let Some(line) = review_marker(review, key, block_id)
                    .and_then(|(index, _)| review.body.lines().nth(index))
                {
                    out.push((review.submitted_at, line.to_owned()));
                }
            }
        }
    }
    out.sort_by_key(|(at, _)| *at);
    out
}

/// The `owner/name#<pr>` a marker's `block=` must name to count for `pr`
/// through the source that reads it. Selection reads this identity, and so
/// do both of the lane's re-checks (#16859), so a marker the next selection
/// would find complete is the marker that keeps the lane from posting.
#[must_use]
fn pr_block(nwo: Option<&str>, pr: u64) -> String {
    format!("{}#{}", nwo.unwrap_or(""), pr)
}

/// Select the PRs needing key reviews. Independence is by session, not author
/// login: in a fleet the Builder opens the PR as the same identity that
/// dispatches the lane. A PR is refused only when `lane_session` is the
/// session recorded as having built it.
#[must_use]
pub fn find_candidates(
    cfg: &Config,
    lane_session: Option<&str>,
    src: &dyn PrSource,
) -> Vec<Selection> {
    find_candidates_counted(cfg, lane_session, src).0
}

/// [`find_candidates`] plus the number of PRs not selected because their file
/// list, a candidate file or their comment history was unreadable.
#[must_use]
pub fn find_candidates_counted(
    cfg: &Config,
    lane_session: Option<&str>,
    src: &dyn PrSource,
) -> (Vec<Selection>, usize) {
    let found = find_candidates_decided(cfg, lane_session, src);
    (found.selections, found.unreadable)
}

/// What one run of selection found (#17492).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Found {
    /// The candidates to dispatch and the refusals, in listing order.
    pub selections: Vec<Selection>,
    /// PRs not selected because their file list, a candidate file or their
    /// comment history was unreadable.
    pub unreadable: usize,
    /// One [`Decision`] per open PR the listing served, in its order.
    pub decisions: Vec<Decision>,
}

/// [`find_candidates_counted`] with a [`Decision`] for every open PR the
/// listing served, passed over no less than selected. A disabled `cfg`
/// finds nothing and never touches the source.
#[must_use]
pub fn find_candidates_decided(
    cfg: &Config,
    lane_session: Option<&str>,
    src: &dyn PrSource,
) -> Found {
    let mut found = Found::default();
    if !cfg.enabled {
        return found;
    }
    for pr in src.open_prs() {
        let at = pr.at(src.nwo().unwrap_or_default());
        let decision = decide_with_thread_in(cfg, src, at, || {
            let comments = src
                .trusted_comments(pr.number)
                .map_err(ThreadUnread::Comments)?;
            // Read only when App reviews count (#17858): the default mode
            // asks the source for no review history.
            let reviews = reviews_for(&cfg.apps, src, pr.number).map_err(ThreadUnread::Reviews)?;
            Ok(HeadThread {
                builder_session: lane_session
                    .filter(|s| builder_sessions(&comments).iter().any(|b| b == s))
                    .map(str::to_owned),
                missing: missing_keys_with(
                    &cfg.apps,
                    &comments,
                    Ok(&reviews),
                    &pr.head_sha,
                    &pr_block(src.nwo(), pr.number),
                )
                .map_err(ThreadUnread::Comments)?,
                requests: super::ratification_request::on_thread(&comments, &pr.head_sha),
            })
        });
        // An unread request check on a detector-clear PR is reported, but
        // does not count as an unreadable ratification candidate (#17493).
        found.unreadable += usize::from(matches!(
            decision.outcome,
            Outcome::Unreadable(
                Unread::Files | Unread::Content | Unread::Comments | Unread::Reviews
            )
        ));
        found.selections.extend(decision.selection());
        found.decisions.push(decision);
    }
    found
}

/// Facts from the trusted comment history at this head. Status already
/// has these for its gate and operator-request rows.
pub(crate) struct HeadThread {
    pub missing: Vec<Key>,
    pub requests: super::ratification_request::Reading,
    pub builder_session: Option<String>,
}

impl HeadThread {
    fn outcome(self, detector_clear: bool) -> Outcome {
        let Self {
            builder_session,
            mut missing,
            requests,
        } = self;
        if let Some(session) = builder_session {
            return Outcome::Refused { session };
        }
        if missing.is_empty() {
            return Outcome::Complete;
        }
        let lifted: Vec<_> = requests
            .lifted
            .into_iter()
            .filter(|key| missing.contains(key))
            .collect();
        let reserved = |key: &Key| requests.reserved.iter().any(|r| r.key == *key);
        // A detector-clear PR needs a request even to be considered. An
        // active reservation still qualifies it, but holds its key in flight.
        if detector_clear {
            missing.retain(|key| lifted.contains(key) || reserved(key));
            if missing.is_empty() {
                return Outcome::Clear;
            }
        }
        missing.retain(|key| lifted.contains(key) || !reserved(key));
        if missing.is_empty() {
            Outcome::Reserved
        } else {
            Outcome::Eligible { missing, lifted }
        }
    }
}

/// Decide one open PR for an enabled lane. A tick reads the trusted thread
/// lazily, after checking the files and settled cache. Status supplies the
/// markers and requests it already read for its gate and request rows. A
/// failed read is [`ThreadUnread`], so one of the formal reviews is
/// `Unread::Reviews` (#17858) and one of the comments is the reader's own.
pub(crate) fn decide_with_thread_in(
    cfg: &Config,
    src: &dyn PrSource,
    at: PrAt<'_>,
    read_thread: impl FnOnce() -> Result<HeadThread, ThreadUnread>,
) -> Decision {
    let (pr, head_sha) = (at.pr, at.head_sha);
    let mut decision = Decision {
        pr,
        head_sha: head_sha.to_string(),
        outcome: Outcome::Clear,
        settled: false,
        files: Vec::new(),
        why: String::new(),
    };
    let files = match src.files(at, &cfg.hold) {
        Ok(f) => f,
        Err(reason) => {
            // Fail closed (#15864): an unread file list says nothing
            // about the PR, so it is counted, never read as `Clear`.
            if warn_once(pr, head_sha, "files-unreadable", &reason) {
                log::warn!(
                    "ratification_lane: PR #{pr} not selected; file list unreadable: {reason}"
                );
            }
            decision.outcome = Outcome::Unreadable(Unread::Files);
            decision.why = reason;
            return decision;
        }
    };
    let detail = |path: &str| src.read_failure(pr, path);
    match match_state(pr, head_sha, &files, &cfg.hold, &detail) {
        MatchState::Hold(paths) => decision.files = paths,
        MatchState::Clear if !src.thread_moved(pr) => {
            let settled = src.settled(pr);
            if settled == Some(Settled::Complete) {
                decision.outcome = Outcome::Complete;
            }
            decision.settled = settled.is_some();
            return decision;
        }
        MatchState::Clear => {}
        MatchState::Unreadable(reason) => {
            decision.outcome = Outcome::Unreadable(Unread::Content);
            decision.why = reason;
            return decision;
        }
    }
    let passed_over = decision.files.is_empty();
    decision.outcome = read_thread()
        .map(|thread| thread.outcome(passed_over))
        .unwrap_or_else(|unread| {
            let (kind, why) = match unread {
                ThreadUnread::Comments(why) => {
                    if warn_once(pr, head_sha, "comments-unreadable", &why) {
                        log::warn!(
                            "ratification_lane: PR #{pr} not selected; comment list unreadable: {why}"
                        );
                    }
                    (
                        if passed_over {
                            Unread::Requests
                        } else {
                            Unread::Comments
                        },
                        why,
                    )
                }
                ThreadUnread::Reviews(why) => {
                    if warn_once(pr, head_sha, "reviews-unreadable", &why) {
                        log::warn!(
                            "ratification_lane: PR #{pr} not selected; formal reviews unreadable: {why}"
                        );
                    }
                    (Unread::Reviews, why)
                }
            };
            decision.why = why;
            Outcome::Unreadable(kind)
        });
    decision
}

/// Decide one open PR for an enabled lane, with the thread read failing as
/// one undifferentiated `String`: the comments' read
/// ([`decide_with_thread_in`] tells a failed review read apart).
pub(crate) fn decide_with_thread(
    cfg: &Config,
    src: &dyn PrSource,
    at: PrAt<'_>,
    read_thread: impl FnOnce() -> Result<HeadThread, String>,
) -> Decision {
    decide_with_thread_in(cfg, src, at, || read_thread().map_err(ThreadUnread::Comments))
}

/// Why a PR's thread could not be read: its trusted comments, or — under a
/// config that counts App reviews (#17858) — its formal reviews, which the
/// report and the tick count as their own read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ThreadUnread {
    Comments(String),
    Reviews(String),
}

// ---------------------------------------------------------------------------
// Marker posting and the lane tick (#13345, step 3 of 3 of #13186)
// ---------------------------------------------------------------------------

/// Posts one comment on a PR. Injected so posting is testable offline.
pub trait CommentSink {
    /// # Errors
    ///
    /// The forge refused or could not be reached; the text is logged.
    fn post(&self, pr: u64, body: &str) -> Result<(), String>;
    /// Send one finished review to the endpoint of the key's App (#17858,
    /// [`super::ratification_app`]), with that endpoint's credential. A
    /// sink that posts no App review answers `Err`, so a key configured to
    /// post as one is withheld as [`WithheldClass::PostFailed`] and never
    /// falls back to a comment.
    ///
    /// # Errors
    ///
    /// The endpoint or its credential was refused, or it answered with a
    /// status that is neither 2xx nor 409.
    fn post_review(
        &self,
        _app: &App,
        _review: &super::ratification_app::ReviewPost<'_>,
    ) -> Result<super::ratification_app::Posted, PostError> {
        Err(PostError::Client)
    }
}

impl Key {
    /// The wire name used in the marker.
    #[must_use]
    pub fn wire(self) -> &'static str {
        match self {
            Key::Ee => "ee",
            Key::Market => "market",
        }
    }

    /// The heading that starts this key's review in the reviewer's final
    /// message (the pinned output contract, #13762).
    #[must_use]
    pub fn review_heading(self) -> &'static str {
        match self {
            Key::Ee => "## EE-key review:",
            Key::Market => "## Market-key review:",
        }
    }

    /// The verdict tokens this key's review may carry.
    #[must_use]
    pub fn allowed_tokens(self) -> &'static [&'static str] {
        match self {
            Key::Ee => &["approve", "request-changes"],
            Key::Market => &[
                "competitive",
                "adequate-for-catalog",
                "uncompetitive",
                "escalate",
                Self::NOT_APPLICABLE,
            ],
        }
    }

    /// The verdict tokens that count as this key's **approval**
    /// (`ratification/protocol.md` §2 — the central `2am/ratification`
    /// evaluator's `EE_APPROVING` and `MARKET_APPROVING`). Every other
    /// allowed token is a review that was performed and did not approve.
    #[must_use]
    pub fn approving_tokens(self) -> &'static [&'static str] {
        match self {
            Key::Ee => &["approve"],
            Key::Market => &["competitive", "adequate-for-catalog"],
        }
    }

    /// The verdict tokens that let this key stand cleared at Loom's gate and
    /// never block a head on their own: its [`approving_tokens`], and for the
    /// market key [`Self::NOT_APPLICABLE`] (#17857) — which is no approval,
    /// and which the gate takes only beside an ee key that clears
    /// ([`super::ratification_gate`]).
    #[must_use]
    pub fn clearing_tokens(self) -> &'static [&'static str] {
        match self {
            Key::Ee => &["approve"],
            Key::Market => &["competitive", "adequate-for-catalog", Self::NOT_APPLICABLE],
        }
    }

    /// The market key's word for a PR that changes nothing a buyer or a
    /// connected device could observe (#17857): no row is the market key's
    /// to score, so it rules on none. A market verdict only — the ee key's
    /// vocabulary does not carry it — and one the central `2am/ratification`
    /// evaluator does not know: where that status is required, the PR still
    /// waits on it.
    pub const NOT_APPLICABLE: &'static str = "not-applicable";
}

/// A key review parsed from a reviewer session's output (#13762).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedReview {
    /// The verdict token from the `**Overall verdict:**` line, normalized
    /// ([`normalize_verdict_token`]). Gate only: the posted comment carries
    /// the review text verbatim.
    pub token: String,
    /// The review text: from the key's heading (its last occurrence in the
    /// session output, at the heading itself) to the first launcher/wrapper
    /// line after it — the wrapper and the launcher write their own lines
    /// after the model's final message, and they are never posted.
    pub text: String,
}

/// Why a session's output did not parse as this key's review (#13762,
/// #15315). Every variant withholds the marker; they differ in the fixed
/// class the tick counts them under, and so in how long the key is held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewError {
    /// The review block is the instruction template echoed back: its heading
    /// still reads `<block name / class>`, or a verdict line still carries
    /// the `<…>` placeholder or a `|` list of alternatives
    /// ([`WithheldClass::VerdictPlaceholder`]).
    Placeholder(String),
    /// A review under the key's heading with no verdict line: the output
    /// contract tells a reviewer who cannot reach a verdict to leave the
    /// line out and say why (#17687, [`WithheldClass::NoVerdict`]). The
    /// reviewer's why stays on this host.
    NoVerdict(String),
    /// Malformed output: no heading, a verdict label that is not on a line
    /// of its own, or an empty, unknown, ambiguous or conflicting token
    /// ([`WithheldClass::VerdictInvalid`]).
    Invalid(String),
}

impl ReviewError {
    /// The reason the lane logs as withheld.
    #[must_use]
    pub fn reason(&self) -> &str {
        match self {
            Self::Placeholder(r) | Self::NoVerdict(r) | Self::Invalid(r) => r,
        }
    }
}

impl std::fmt::Display for ReviewError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.reason())
    }
}

/// The pinned verdict label, as it appears in error reasons.
const VERDICT_LINE: &str = "**Overall verdict:**";

/// Extract this key's review from a reviewer session's output. The heading
/// ([`Key::review_heading`]) is the start delimiter: the review runs from its
/// **last** occurrence in `output` to the first launcher/wrapper line after
/// it ([`is_wrapper_line`]), so launcher or wrapper noise on either side of
/// the review is never read as a verdict or posted — no auth-mode line, no
/// wrapper tail, no Codex runner trailer.
///
/// The review starts at the heading itself, not at the start of its line
/// (#16949). A captured codex role log is the reviewer's stdout and the
/// CLI's stderr written into one file, with no line break where they meet,
/// so the heading can share its line with what the session wrote before it
/// — a source citation, a table row, an `ERROR codex_core::…` diagnostic.
/// None of that is the review's.
///
/// A verdict line starts with the `**Overall verdict:**` label or one of its
/// harmless variants ([`verdict_label`]); beside a bold one, an unbolded
/// `Overall verdict:` line whose first word is no verdict word is prose and
/// is not read. Its verdict is the **first word** after the label
/// ([`first_word`], terminated by a comma or whitespace), normalized by
/// [`normalize_verdict_token`] — a trailing `.` `;` `:` `!`, a balanced
/// `**` `__` `` ` `` `*` `_` wrapping and ASCII case are harmless (#15315) —
/// and must then **exactly** equal one of [`Key::allowed_tokens`].
///
/// Only the review block is read, and the template is checked first: a
/// heading whose title starts with `<`, or a verdict line in one of the
/// template's shapes ([`is_placeholder_verdict`]: the `<…>` placeholder or a
/// `|` list of verdict words), is [`ReviewError::Placeholder`] whatever else
/// the block says. A block with no verdict line is [`ReviewError::NoVerdict`]
/// when it is the reviewer's own text under a real heading (#17687): the
/// contract tells a reviewer who cannot reach a verdict to leave the line
/// out. Anything else that is not a verdict — no heading, an empty or
/// unknown token, a first clause ([`verdict_clause`]) that names a second
/// allowed token (`approve or request-changes`, `approve. request-changes`),
/// or two lines whose normalized tokens differ — is [`ReviewError::Invalid`].
/// So is a block that carries a verdict label no verdict line is read from
/// ([`is_unreadable_verdict`]): a label off the start of its line, behind a
/// list bullet or in single-star emphasis — the shape of an OpenCode JSON
/// line, which holds the review with escaped line breaks the lane does not
/// decode. Text after the first comma is the template's "one sentence why"
/// and is not read for a second verdict word.
///
/// A market verdict of [`Key::NOT_APPLICABLE`] has one more requirement
/// (#17857): the review lists every row the PR adds or changes with why each
/// is out of scope ([`check_not_applicable`]), and a review without that
/// list is [`ReviewError::Invalid`]. The word is the market key's alone: on
/// the ee key it is an unknown token.
///
/// # Errors
///
/// The output is not a review for `key`; the reason is logged as withheld.
pub fn parse_review(key: Key, output: &str) -> Result<ParsedReview, ReviewError> {
    use ReviewError::{Invalid, NoVerdict, Placeholder};
    let heading = key.review_heading();
    let Some(at) = output.rfind(heading) else {
        return Err(Invalid(format!("no {heading} heading in session output")));
    };
    let lines: Vec<&str> = output[at..].lines().collect();
    let end = lines
        .iter()
        .position(|line| is_wrapper_line(line))
        .unwrap_or(lines.len());
    let joined = lines[..end].join("\n");
    let review = joined.trim_end();
    // The template's own heading (`<block name / class>`) is never a review,
    // even when a filled-looking verdict follows it.
    let title = output[at + heading.len()..].lines().next().unwrap_or("");
    if title.trim().starts_with('<') {
        return Err(Placeholder("review heading is the template placeholder".into()));
    }
    let labelled: Vec<(bool, &str)> = review.lines().filter_map(verdict_label).collect();
    // Beside a bold verdict line, an unbolded `Overall verdict:` line whose
    // first word is no verdict word is a sentence, not a second verdict.
    let bold = labelled.iter().any(|(b, _)| *b);
    let verdicts: Vec<&str> = labelled
        .into_iter()
        .filter(|(b, rest)| {
            *b || !bold
                || key
                    .allowed_tokens()
                    .contains(&normalize_verdict_token(first_word(rest)).as_str())
        })
        .map(|(_, rest)| rest)
        .collect();
    // Placeholder outranks every other check: a block that holds both a
    // template line and a valid token is still the template.
    if verdicts
        .iter()
        .any(|rest| is_placeholder_verdict(key, rest))
    {
        return Err(Placeholder("verdict line is the template placeholder".into()));
    }
    let mut token: Option<(String, String)> = None;
    for rest in verdicts {
        let raw = first_word(rest).to_string();
        let normalized = normalize_verdict_token(&raw);
        if normalized.is_empty() {
            return Err(Invalid(format!("empty verdict token on an {VERDICT_LINE} line")));
        }
        if let Some(other) = second_allowed_token(key, rest, &normalized) {
            return Err(Invalid(format!(
                "ambiguous verdict clause names both {normalized:?} and {other:?}"
            )));
        }
        match &token {
            Some((prev, prev_raw)) if *prev != normalized => {
                return Err(Invalid(format!(
                    "conflicting verdict tokens {prev_raw:?} and {raw:?}"
                )));
            }
            Some(_) => {}
            None => token = Some((normalized, raw)),
        }
    }
    // No line carried a verdict label the lane reads. That is a review
    // written without a verdict (#17687), unless the block does carry one in
    // a shape the lane cannot read.
    let Some((token, raw)) = token else {
        return Err(if is_unreadable_verdict(review) {
            Invalid(format!(
                "a {VERDICT_LINE} label after {heading} is in a shape the lane cannot read"
            ))
        } else {
            NoVerdict(format!("no {VERDICT_LINE} line after {heading}"))
        });
    };
    if !key.allowed_tokens().contains(&token.as_str()) {
        return Err(Invalid(format!("unknown verdict token {raw:?}")));
    }
    if key == Key::Market && token == Key::NOT_APPLICABLE {
        check_not_applicable(review).map_err(Invalid)?;
    }
    Ok(ParsedReview {
        token,
        text: review.to_string(),
    })
}

/// The row list's label line, as the lane contract asks a market
/// `not-applicable` review to write it ([`check_not_applicable`]).
const OUT_OF_SCOPE_ROWS: &str = "out-of-scope rows";

/// Whether a market `not-applicable` review carries the row list its verdict
/// requires (#17857): under a line reading `Out-of-scope rows` — a heading, a
/// bold label or a bare line, colon or not — a Markdown table with a header
/// row of exactly two columns, a separator row, and then **at least one** data
/// row whose first cell names a row the PR adds or changes and whose second says why it is out of
/// scope. The lane checks that rows and reasons are present, never that the
/// list is complete: whether it lists *every* row is the reviewer's to write
/// and the operator's to read.
///
/// The list is read from the review's own prose, outside fenced or indented
/// code and block quotes ([`blank_block_code`]), so a template echoed in a
/// fence supplies none. A cell that is blank, the template's `<...>`
/// placeholder or a bare "nothing" mark ([`cell_filled`]) is an empty cell.
/// The reason says which requirement is missing.
fn check_not_applicable(review: &str) -> Result<(), String> {
    const NEED: &str =
        "a not-applicable verdict needs an `Out-of-scope rows` table: a header row, \
                        a separator row, then one row for every row the PR adds or changes, each \
                        with why it is out of scope";
    // Locate the label in prose, then parse the original Markdown after it.
    // Blanking preserves byte offsets, including for multibyte code and quotes.
    let mut table = review;
    for line in blank_block_code(review).split_inclusive('\n') {
        table = &table[line.len()..];
        if is_out_of_scope_rows_label(line) {
            let header_at = review.len() - table.trim_start().len();
            return check_row_table(review, header_at).map_err(|why| format!("{NEED}; {why}"));
        }
    }
    Err(format!("{NEED}; the review has no `Out-of-scope rows` line"))
}

/// Validate the first block under the label using the same GFM table grammar
/// as the renderer. Escaped pipes stay in their cell, and an omitted trailing
/// cell is rendered empty.
fn check_row_table(review: &str, header_at: usize) -> Result<(), String> {
    use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

    // Parse the complete review so a table inside an HTML comment or another
    // block cannot become visible just because we sliced away its opening.
    let mut events = Parser::new_ext(review, Options::ENABLE_TABLES).into_offset_iter();
    if !events.any(|(event, span)| {
        span.start == header_at
            && matches!(event, Event::Start(Tag::Table(cols)) if cols.len() == 2)
    }) {
        return Err("expected exactly two columns for the row and reason".into());
    }
    events.find(|(event, _)| *event == Event::End(TagEnd::TableHead));
    let mut rows = 0;
    let mut column = 0;
    let mut cell = String::new();
    for (event, _) in events {
        match event {
            Event::Start(Tag::TableRow) => {
                rows += 1;
                column = 0;
            }
            Event::Start(Tag::TableCell) => cell.clear(),
            Event::Text(text) | Event::Code(text) => cell.push_str(&text),
            Event::End(TagEnd::TableCell) => {
                if !cell_filled(&cell) {
                    let field = ["row", "reason"][column];
                    return Err(format!("row {rows} of the table names no {field}"));
                }
                column += 1;
            }
            Event::End(TagEnd::Table) => break,
            _ => {}
        }
    }
    if rows == 0 {
        return Err("the table under that line has no row".into());
    }
    Ok(())
}

/// Whether `line` is the row list's label ([`OUT_OF_SCOPE_ROWS`]): those
/// words alone, after any `#` heading markers and `*` emphasis, in any ASCII
/// case, with an optional trailing `:` `.` — and nothing else on the line.
fn is_out_of_scope_rows_label(line: &str) -> bool {
    let t = line.trim().trim_start_matches('#').trim_start();
    let t = t.trim_start_matches('*');
    t.get(..OUT_OF_SCOPE_ROWS.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(OUT_OF_SCOPE_ROWS))
        && t[OUT_OF_SCOPE_ROWS.len()..]
            .trim_end_matches(['*', ':', '.', ' '])
            .is_empty()
}

/// Whether a table cell says something: not blank once its backticks and
/// emphasis are off, not the template's `<...>` placeholder, and not a bare
/// "nothing" mark — a dash, a question mark, `n/a`, `tbd`.
fn cell_filled(cell: &str) -> bool {
    let c = cell.trim().trim_matches(['`', '*', '_']).trim();
    !(c.is_empty()
        || c.trim_matches(':').bytes().all(|b| b == b'-')
        || (c.starts_with('<') && c.ends_with('>'))
        || matches!(
            c.to_ascii_lowercase().as_str(),
            "\u{2014}"
                | "\u{2013}"
                | "?"
                | "??"
                | "n/a"
                | "na"
                | "n.a."
                | "none"
                | "nil"
                | "tbd"
                | "tba"
        ))
}

/// Whether a review block that holds no verdict line does carry a verdict
/// label, in a shape [`verdict_label`] does not read. OpenCode's
/// `--format json` log is one: the whole review as one line with escaped
/// line breaks, which the lane does not decode (#17687), so the heading line
/// runs on past the heading through a literal `\n` and the verdict label
/// sits off the start of its line. A bulleted label, or one in single-star
/// emphasis, is another. All are malformed output, never a verdict the
/// reviewer withheld on purpose.
fn is_unreadable_verdict(review: &str) -> bool {
    static LABEL: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let label = LABEL.get_or_init(|| {
        Regex::new(r"(?i)(?:\*\*overall verdict(?:\*\*:|:\*\*)|overall verdict:)").expect("static")
    });
    review
        .lines()
        .next()
        .is_some_and(|heading_line| heading_line.contains("\\n"))
        || review.lines().any(|line| label.is_match(line))
}

/// The text after a verdict label at the start of `line` (leading
/// whitespace allowed), and whether the label is bold: the pinned
/// `**Overall verdict:**`, the harmless variants `**Overall verdict**:` and
/// the unbolded `Overall verdict:`, the words in any ASCII case (#15315).
/// `None` for any other line.
fn verdict_label(line: &str) -> Option<(bool, &str)> {
    const WORDS: &str = "overall verdict";
    let line = line.trim_start();
    let (bold, after) = match line.strip_prefix("**") {
        Some(rest) => (true, rest),
        None => (false, line),
    };
    if !after.get(..WORDS.len())?.eq_ignore_ascii_case(WORDS) {
        return None;
    }
    let tail = &after[WORDS.len()..];
    let rest = if bold {
        tail.strip_prefix(":**")
            .or_else(|| tail.strip_prefix("**:"))
    } else {
        tail.strip_prefix(':')
    }?;
    Some((bold, rest))
}

/// The first word of a verdict line (the text after its label): up to the
/// first comma or whitespace. It decides the verdict.
fn first_word(rest: &str) -> &str {
    let rest = rest.trim_start();
    let end = rest
        .find(|c: char| c == ',' || c.is_whitespace())
        .unwrap_or(rest.len());
    &rest[..end]
}

/// Whether a verdict line (the text after its label) is the template's
/// placeholder, in one of the template's own shapes: after any leading
/// `` ` `` / `*` it starts with `<`; its first word carries `|`, `<` or `>`;
/// its first clause ([`verdict_clause`]) puts a `|` beside one of `key`'s
/// verdict words (`approve | request-changes`); or the line anywhere holds a
/// `<word|word>` list. A `<` or `>` elsewhere is a comparison and a `|x|` a
/// magnitude (`approve because Vth < 0.4 V`), never a placeholder.
fn is_placeholder_verdict(key: Key, rest: &str) -> bool {
    static TEMPLATE_LIST: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let template_list = TEMPLATE_LIST.get_or_init(|| {
        Regex::new(r"(?i)<\s*[a-z][a-z-]*(?:\s*\|\s*[a-z][a-z-]*)+\s*>").expect("static")
    });
    let rest = rest.trim_start();
    rest.trim_start_matches(['`', '*']).starts_with('<')
        || first_word(rest).contains(['|', '<', '>'])
        || names_alternatives(key, verdict_clause(rest))
        || template_list.is_match(rest)
}

/// Whether a `|` in `clause` sits directly beside one of `key`'s verdict
/// words (emphasis and whitespace aside): the template's list of
/// alternatives, written out.
fn names_alternatives(key: Key, clause: &str) -> bool {
    let clause = clause.to_ascii_lowercase();
    let is_token = |word: Option<&str>| {
        word.is_some_and(|w| {
            key.allowed_tokens()
                .contains(&w.trim_matches(|c: char| !(c.is_ascii_alphanumeric() || c == '-')))
        })
    };
    let parts: Vec<&str> = clause.split('|').collect();
    parts.windows(2).any(|pair| {
        is_token(pair[0].split_whitespace().last()) || is_token(pair[1].split_whitespace().next())
    })
}

/// What ends the first clause after a bare first word: a comma, sentence
/// punctuation, a parenthesis or a Unicode dash.
const CLAUSE_ENDS: [char; 9] = [',', '.', ';', ':', '!', '?', '(', '\u{2014}', '\u{2013}'];

/// The first clause of a verdict line: its first word ([`first_word`]),
/// then the text up to the next comma, sentence punctuation, dash or
/// parenthesis. Wide enough to catch alternatives written as one clause
/// (`approve | request-changes`, `approve or request-changes`), narrow
/// enough that the sentence of reasoning after a bare verdict word
/// (`approve — the margin is > 3 dB`) is not read as part of it.
///
/// When the first word itself carries one of those marks (`approve.`,
/// `**approve.**`, `` `approve`: ``) — which [`normalize_verdict_token`]
/// strips, and which the gate before #15315 rejected outright — the clause
/// runs on to the first comma or the end of the line instead (critique A5's
/// boundary), so normalization can never hide a second verdict behind the
/// mark it stripped (`approve. request-changes`).
fn verdict_clause(rest: &str) -> &str {
    let rest = rest.trim_start();
    let word = first_word(rest).len();
    let ends: &[char] = if rest[..word].contains(&CLAUSE_ENDS[1..]) {
        &CLAUSE_ENDS[..1]
    } else {
        &CLAUSE_ENDS
    };
    let end = rest[word..].find(ends).map_or(rest.len(), |i| word + i);
    &rest[..end]
}

/// Another of `key`'s allowed tokens named, as a whole word in any ASCII
/// case, in the first clause of a verdict line whose first word normalized
/// to `token` — an ambiguous verdict, withheld.
fn second_allowed_token(key: Key, rest: &str, token: &str) -> Option<&'static str> {
    if !key.allowed_tokens().contains(&token) {
        return None;
    }
    let clause = verdict_clause(rest).to_ascii_lowercase();
    clause
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .find_map(|word| {
            key.allowed_tokens()
                .iter()
                .copied()
                .find(|t| *t == word && *t != token)
        })
}

/// Normalize a raw verdict token's harmless formatting (#15315): repeat,
/// until nothing changes, (a) strip a trailing run of `.` `;` `:` `!` and
/// (b) remove one balanced emphasis pair (`**` `__` `` ` `` `*` `_` on both
/// ends, only when something is left between them); then fold ASCII case.
/// Never strips `?`, `)`, `|`, `<` or `>`, and never removes a one-sided
/// marker, so `approve?`, `**approve` and `<approve>` stay non-tokens.
#[must_use]
pub fn normalize_verdict_token(raw: &str) -> String {
    let mut t = raw;
    loop {
        let before = t.len();
        t = t.trim_end_matches(['.', ';', ':', '!']);
        for pair in ["**", "__", "`", "*", "_"] {
            if t.len() > 2 * pair.len() && t.starts_with(pair) && t.ends_with(pair) {
                t = &t[pair.len()..t.len() - pair.len()];
                break;
            }
        }
        if t.len() == before {
            break;
        }
    }
    t.to_ascii_lowercase()
}

/// A launcher or `claude-wrapper.sh` line rather than review prose: a
/// timestamped log line (`[<ISO-8601>] [INFO|WARN|ERROR] …`) or a
/// `[claude-wrapper]` diagnostic, and — the trailer `spawn-codex.sh` leaves
/// after the model's final message (#16949) — the CLI's standalone `tokens
/// used` line, a timestamped `spawn-codex:` diagnostic, a bash diagnostic
/// naming the launcher script, or the adapter's `# LOOM_TERMINAL_RESULT`
/// record. The wrapper and the launcher write these *after* the model's
/// final message, so in a captured role log they follow the review; they
/// end the extracted review and are never posted (#13762). Each shape is a
/// boundary on its own, so any one of them ends the review where the others
/// are missing; review prose that only mentions the words is none of them.
pub(crate) fn is_wrapper_line(line: &str) -> bool {
    let line = uncolored(line);
    let line = line.trim();
    if line == "tokens used"
        || line.starts_with("[claude-wrapper]")
        || is_terminal_record(line)
        || is_launcher_shell_line(line)
    {
        return true;
    }
    let Some(rest) = line.strip_prefix('[') else {
        return false;
    };
    let Some((stamp, after)) = rest.split_once(']') else {
        return false;
    };
    let after = after.trim_start();
    is_timestamp(stamp)
        && (after.starts_with("[INFO]")
            || after.starts_with("[WARN]")
            || after.starts_with("[ERROR]")
            || is_launcher_diag(after))
}

/// The runtime adapter's terminal record (`# LOOM_TERMINAL_RESULT v=4
/// provider=codex account=… category=… exit_code=…`): the marker the
/// daemon's own terminal-result reader keys on, followed solely by
/// `key=value` fields carrying every record version's core fields (`v`,
/// `provider`, `account`, `category`, `exit_code`) — so a Markdown heading
/// such as `# LOOM_TERMINAL_RESULT v=4 compatibility` is still review prose.
fn is_terminal_record(line: &str) -> bool {
    use crate::sweep_registry::crash_signals::TERMINAL_RESULT_MARKER;
    let Some(rest) = line.strip_prefix(TERMINAL_RESULT_MARKER) else {
        return false;
    };
    let (mut has_v, mut has_provider, mut has_account, mut has_category, mut has_exit_code) =
        (false, false, false, false, false);
    for token in rest.split_ascii_whitespace() {
        let Some((key, value)) = token.split_once('=') else {
            return false;
        };
        if key.is_empty()
            || value.is_empty()
            || !key
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            return false;
        }
        match key {
            "v" => {
                if has_v || !value.bytes().all(|b| b.is_ascii_digit()) {
                    return false;
                }
                has_v = true;
            }
            "provider" => {
                if has_provider {
                    return false;
                }
                has_provider = true;
            }
            "account" => {
                if has_account {
                    return false;
                }
                has_account = true;
            }
            "category" => {
                if has_category
                    || !value
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                {
                    return false;
                }
                has_category = true;
            }
            "exit_code" => {
                if has_exit_code || value.parse::<i32>().is_err() {
                    return false;
                }
                has_exit_code = true;
            }
            _ => {}
        }
    }
    has_v && has_provider && has_account && has_category && has_exit_code
}

/// A `spawn-*.sh` launcher's own diagnostic after a log timestamp —
/// `spawn-codex: session=…` from its `log_info`, or the same behind the
/// `WARN` / `ERROR` word its `log_warn` / `log_error` add.
fn is_launcher_diag(after: &str) -> bool {
    static DIAG: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    DIAG.get_or_init(|| Regex::new(r"^(WARN |ERROR )?spawn-[\w-]+: ").expect("static"))
        .is_match(after)
}

/// A line the launcher's own shell wrote about the launcher: bash's
/// diagnostic form for a script, `…/spawn-codex.sh: line 1477: warning: …`.
/// It names the script by its path, as a dispatch always invokes it —
/// including checkout paths that contain spaces (`customer
/// worktree/spawn-codex.sh: line …`).
fn is_launcher_shell_line(line: &str) -> bool {
    static SHELL: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let Some(m) = SHELL
        .get_or_init(|| Regex::new(r"/spawn-[\w-]+\.sh: line \d+: ").expect("static"))
        .find(line)
    else {
        return false;
    };
    let dir = &line[..m.start()];
    if dir.is_empty() {
        return true;
    }
    // A list marker (`1. `, `2) `) opens a prose line, never a script path.
    let digits = dir.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 && matches!(dir.as_bytes().get(digits..digits + 2), Some(b". " | b") ")) {
        return false;
    }
    let first = dir.as_bytes()[0];
    // An apostrophe is a legal path character (`Pat's workspace`), so an
    // absolute path may hold one; a relative prefix may not, because there
    // it is as likely the opening quote of a prose citation.
    let quotes: &[char] = if first == b'/' {
        &['`', '"']
    } else {
        &['`', '"', '\'']
    };
    !matches!(first, b'`' | b'"' | b'\'' | b'>' | b'#' | b'*' | b'-' | b'(' | b'[')
        && !dir.contains(quotes)
        && !dir.contains(": ")
        && !dir.contains(" /")
        && !dir.contains(" ./")
}

/// `line` without its ANSI color codes, in either form a captured log
/// holds — the escape byte, or that byte rendered in caret notation as
/// `^[`. The `spawn-*.sh` launchers bracket their timestamp with them.
fn uncolored(line: &str) -> String {
    let mut plain = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(i) = rest.find(['\x1b', '^']) {
        plain.push_str(&rest[..i]);
        rest = &rest[i..];
        match color_code_len(rest) {
            Some(len) => rest = &rest[len..],
            None => {
                plain.push_str(&rest[..1]);
                rest = &rest[1..];
            }
        }
    }
    plain.push_str(rest);
    plain
}

/// The length of the ANSI color code at the start of `s` — `ESC[0;34m`,
/// written `^[[0;34m` in caret notation (the escape byte as `^[`, then the
/// `[` of the code itself) — if there is one.
fn color_code_len(s: &str) -> Option<usize> {
    let params = s.strip_prefix("\x1b[").or_else(|| s.strip_prefix("^[["))?;
    let end = params.find('m')?;
    params[..end]
        .bytes()
        .all(|b| b.is_ascii_digit() || b == b';')
        .then(|| s.len() - params.len() + end + 1)
}

/// Plausible ISO-8601 timestamp: only digits and ISO-8601 separators, at
/// least a full date long, with a date separator — so a markdown link or a
/// short citation such as `[2026]` is not mistaken for a log line.
fn is_timestamp(s: &str) -> bool {
    s.len() >= 10
        && s.contains('-')
        && s.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b':' | b'T' | b'Z' | b'+' | b'.'))
}

/// The comment body for one key. Its first line is the marker, in the one
/// grammar every reader parses — 2AMLogic/2am `ratification/protocol.md` §1,
/// read by the central `2am/ratification` gate, by
/// `scripts/ratify-key.sh release` and by [`scan_markers`]:
///
/// `<!-- RATIFY-KEY: <key> verdict=<token> block=<owner/name#pr> sha=<40-hex head> reviewer=<role> date=<ISO-8601> -->`
///
/// The arguments are that line's fields in its order, each one token.
/// `head_sha` is the head captured at selection time, never re-read, written
/// lowercase as the grammar requires. `verdict` is the review's parsed token
/// ([`ParsedReview::token`]), positive or negative, so a reader learns the
/// verdict from the marker itself and not from prose. `block` and `date` are
/// the lane's own: the PR under review, and when the lane posted.
///
/// After the marker: a visible `reviewer=` line, then `review` — the
/// extracted review text (#13762), escaped and split into parts of at most
/// [`MAX_VERDICT_CHARS`] characters each ([`verdict_parts`]). This comment
/// is part 1 and, when the review has more, says so; the other parts are
/// continuation comments ([`continuation_header`]) posted before it, so a
/// review is never cut ([`post_review`], #16143). The text's `<!--` and
/// `-->` are escaped before it is split, so no part can form or alter a
/// marker that [`scan_markers`] would parse.
#[must_use]
pub fn marker_body(
    key: Key,
    verdict: &str,
    block: &str,
    head_sha: &str,
    reviewer: &str,
    date: &str,
    review: Option<&str>,
) -> String {
    let review = ReviewParts::new(key, review.unwrap_or_default());
    marker_comment(key, verdict, block, head_sha, reviewer, date, &review)
}

const FIRST_REVIEW_PART: &str = "Review part 1/";
const REVIEW_SEPARATOR: &str = "\nVerdict:\n\n";
const EE_NO_RELAXATION: &str = "EE classification: no measured failure relaxed";
const EE_NO_RELAXATION_LINE: &str = "EE classification: no measured failure relaxed\n";
const EE_REVIEW_SHA: &str = "EE SHA-256: ";
const MARKET_REVIEW_SHA: &str = "Market SHA-256: ";

/// The header line label carrying a multipart review's digest.
fn review_sha_label(key: Key) -> &'static str {
    match key {
        Key::Ee => EE_REVIEW_SHA,
        Key::Market => MARKET_REVIEW_SHA,
    }
}

/// The digest identifies one multipart review even when an earlier
/// attempt left continuations for the same reviewer and head.
struct ReviewParts {
    key: Key,
    text: Vec<String>,
    digest: Option<String>,
}

impl ReviewParts {
    fn new(key: Key, review: &str) -> Self {
        let text = verdict_parts(review);
        let digest = (text.len() > 1).then(|| crate::verdict_gate::body_sha(&text.concat()));
        Self { key, text, digest }
    }
}

/// [`marker_body`] for a review already split into parts.
fn marker_comment(
    key: Key,
    verdict: &str,
    block: &str,
    head_sha: &str,
    reviewer: &str,
    date: &str,
    review: &ReviewParts,
) -> String {
    let head_sha = head_sha.to_ascii_lowercase();
    let mut body = format!(
        "<!-- RATIFY-KEY: {} verdict={verdict} block={block} sha={head_sha} reviewer={reviewer} date={date} -->\n\
         reviewer={reviewer}\nReviewed head: {head_sha}\n",
        key.wire()
    );
    let parts = &review.text;
    if let Some((first, rest)) = parts.split_first() {
        if !rest.is_empty() {
            body.push_str(&format!(
                "{FIRST_REVIEW_PART}{}; parts 2..{} follow as separate comments.\n",
                parts.len(),
                parts.len()
            ));
            if let Some(digest) = &review.digest {
                if key == Key::Ee {
                    // The classification word can itself straddle a part boundary.
                    body.push_str(if is_relax_after_fail(&parts.concat()) {
                        "EE classification: relax-after-fail\n"
                    } else {
                        EE_NO_RELAXATION_LINE
                    });
                }
                body.push_str(&format!("{}{digest}\n", review_sha_label(key)));
            }
        }
        body.push_str(REVIEW_SEPARATOR);
        body.push_str(first);
        body.push('\n');
    }
    body
}

/// Header for a continuation comment (#16143) of a review that did not fit
/// its marker comment. It repeats the marker comment's `reviewer=`
/// and `Reviewed head:` lines so a reader can tell which key and head it
/// belongs to, and carries no marker line — the key is in exactly when the
/// marker comment says so. The blank line separates this header from the
/// escaped review text ([`verdict_parts`]).
fn continuation_header(
    key: Key,
    reviewer: &str,
    head_sha: &str,
    part: usize,
    of: usize,
    digest: Option<&str>,
) -> String {
    let mut header = format!(
        "Review part {part}/{of}: continuation of the {reviewer} review.\n\
         reviewer={reviewer}\nReviewed head: {}\n",
        head_sha.to_ascii_lowercase()
    );
    if let Some(digest) = digest {
        header.push_str(&format!("{}{digest}\n", review_sha_label(key)));
    }
    header.push('\n');
    header
}

/// Longest review text one comment carries, in characters (#16143). Each
/// part, with its header, stays far below the forge's comment limit.
pub const MAX_VERDICT_CHARS: usize = 4000;

/// The most parts a review may be posted as: its marker comment and at most
/// `MAX_VERDICT_PARTS - 1` continuations. A longer review is withheld whole
/// ([`WithheldClass::VerdictTooLong`]), never posted in part.
pub const MAX_VERDICT_PARTS: usize = 10;

/// The review, trimmed and with its `<!--` / `-->` escaped, split into parts
/// of at most [`MAX_VERDICT_CHARS`] characters each — escaped whole before
/// it is split, so no part can hold a marker lookalike. A part ends at the
/// last line break among the second half of its characters when there is
/// one (so no line is split), else at the character boundary. Concatenated
/// in order, the parts are the escaped review exactly; an empty review is
/// no parts.
fn verdict_parts(text: &str) -> Vec<String> {
    let escaped = text
        .trim()
        .replace("<!--", "&lt;!--")
        .replace("-->", "--&gt;");
    let mut parts = Vec::new();
    let mut rest = escaped.as_str();
    while !rest.is_empty() {
        let (part, tail) = rest.split_at(cut_after(rest));
        parts.push(part.to_string());
        rest = tail;
    }
    parts
}

/// Where the first part of `rest` ends: the byte index just past its last
/// character — all of `rest` when it fits in one part.
fn cut_after(rest: &str) -> usize {
    let (mut end, mut seen, mut line_end) = (0, 0, None);
    for (i, c) in rest.char_indices().take(MAX_VERDICT_CHARS) {
        seen += 1;
        end = i + c.len_utf8();
        if c == '\n' {
            line_end = Some((end, seen));
        }
    }
    if end == rest.len() {
        return end;
    }
    match line_end {
        Some((at, at_char)) if at_char > MAX_VERDICT_CHARS / 2 => at,
        _ => end,
    }
}

/// What the lane did for one key of one PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyPost {
    Posted,
    /// Not posted: a trusted marker for this key at this head was already
    /// there when the lane re-read the PR (#16859) — before the dispatch,
    /// so no session ran, after the session, when another host's or
    /// tick's mint, or a hand-run apply, landed while it ran, or before a
    /// kept review went out (#17855). The key is complete at the head, so
    /// this review would have been a second marker beside the first, and a
    /// kept one is dropped. Also the fate of a key an operator's request
    /// alone selected when the re-check finds the request spent (#17493):
    /// another host is running it. Neither posted nor withheld: no attempt is
    /// counted and no backoff starts.
    Superseded(String),
    /// No marker posted. Only the fixed class goes to telemetry.
    Withheld(WithheldClass, String),
    /// An App post was withheld with a bounded diagnostic for the key span.
    AppPostFailed(PostError),
}

impl KeyPost {
    /// The outcome's token: a key's column suffix on the tick span
    /// (`loom.ratification.<key>.<token>`, [`KEYS`]) and the per-key span's
    /// `loom.ratification.outcome`.
    #[must_use]
    pub fn wire(&self) -> &'static str {
        match self {
            Self::Posted => "posted",
            Self::Superseded(_) => "superseded",
            Self::Withheld(class, _) => class.wire(),
            Self::AppPostFailed(_) => WithheldClass::PostFailed.wire(),
        }
    }
}

/// Fixed causes of a withheld marker, in tick attribute order after `posted`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WithheldClass {
    PreLaunchFailed = 1,
    InvocationFailed,
    OutputMissing,
    VerdictInvalid,
    /// The output was the instruction template echoed back (#15315).
    VerdictPlaceholder,
    /// The forge did not accept a comment, or a re-read of the PR's comments
    /// or head right before the dispatch or right before posting was
    /// refused (#16859). One class, and one counted attempt each (#15329):
    /// the forge saw the request and said no.
    PostFailed,
    /// A re-read right before the dispatch or right before a post was **shed**
    /// (#17855): no reader could serve the repo, so nothing was sent and the
    /// forge refused nothing. No marker, no session, no counted attempt and
    /// no backoff; a review that parsed is kept on the host
    /// ([`super::ratification_kept`]) and posted by a pass whose reads are
    /// served.
    ReadShed,
    /// The review needs more than [`MAX_VERDICT_PARTS`] parts (#16143): it
    /// is withheld whole, never posted in part.
    VerdictTooLong,
    /// The reviewer wrote a review under the key's heading and gave no
    /// verdict line (#17687, [`ReviewError::NoVerdict`]): a deliberate stop,
    /// not malformed output. One such attempt holds the key for the whole
    /// window ([`ratification_attempts::MAX_NO_VERDICT_PER_WINDOW`]) and the
    /// PR gets one fixed notice; the reviewer's reason stays on the host.
    NoVerdict,
}

impl WithheldClass {
    /// The class's span-key suffix (`loom.ratification.<key>.<wire>`).
    #[must_use]
    pub fn wire(self) -> &'static str {
        match self {
            Self::PreLaunchFailed => "pre_launch_failed",
            Self::InvocationFailed => "invocation_failed",
            Self::OutputMissing => "output_missing",
            Self::VerdictInvalid => "verdict_invalid",
            Self::VerdictPlaceholder => "verdict_placeholder",
            Self::PostFailed => "post_failed",
            Self::ReadShed => "read_shed",
            Self::VerdictTooLong => "verdict_too_long",
            Self::NoVerdict => "no_verdict",
        }
    }
}

/// Post a marker for each **attempted** key whose session ended in
/// `KeyOutcome::Ran(RoleTickOutcome::Success)` **and** whose output parses as
/// that key's review ([`parse_review`]) — a session that stops without a
/// verdict posts nothing (#13762). Anything else (not launched, a session
/// that ran but did not succeed, or no parsed verdict) posts nothing: fail
/// closed. One key's outcome never affects the other. A key this pass did
/// not attempt (already complete for this head, #14797) contributes no
/// result: no post and no withheld count. A parsed review is posted whole,
/// across as many comments as it takes ([`post_review`], #16143), unless the
/// post-time re-read finds the key already marked at this head
/// ([`KeyPost::Superseded`], #16859). A review that was written without a
/// verdict is [`WithheldClass::NoVerdict`] (#17687): no marker, and the PR's
/// one fixed notice ([`post_no_verdict_notice`]). A review whose post-time
/// re-read was shed is kept in `kept` and withheld as
/// [`WithheldClass::ReadShed`] (#17855). A key with an App posts as that
/// App's review (#17858); one the endpoint refused because the PR left the
/// head is dropped with no outcome at all — nothing was posted or counted —
/// and logged, like a kept review the PR outgrew. `apps` and `session` are
/// the lane's, for the post.
///
/// `nwo` (`owner/name`) and `pr` are the marker's `block=`: the PR under
/// review, so a reader can tell a marker for this PR from one copied over
/// from another (#15870). `prs` is the source selection read: each key's
/// review is re-checked through it right before it is posted.
#[allow(clippy::too_many_arguments)]
pub fn post_markers(
    pr: u64,
    nwo: &str,
    head_sha: &str,
    dispatched: &super::ratification_dispatch::Dispatched,
    prs: &dyn PrSource,
    sink: &dyn CommentSink,
    kept: &mut super::ratification_kept::Kept,
    apps: &ReviewApps,
    session: Option<&str>,
) -> Vec<(Key, KeyPost)> {
    use super::ratification_dispatch::KeyOutcome;
    use super::RoleTickOutcome;
    use WithheldClass::{
        InvocationFailed, NoVerdict, OutputMissing, PreLaunchFailed, VerdictInvalid,
        VerdictPlaceholder,
    };
    let block = format!("{nwo}#{pr}");
    let date = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    [Key::Ee, Key::Market]
        .into_iter()
        .filter_map(|key| {
            let result = match dispatched.get(key)? {
                KeyOutcome::Ran(RoleTickOutcome::Success) => {
                    match dispatched.output(key).map(|out| parse_review(key, out)) {
                        Some(Ok(review)) => {
                            match post_review(
                                pr, key, &review, nwo, &block, head_sha, &date, prs, sink, kept,
                                apps, dispatched.session(key).or(session),
                            ) {
                                Ok(post) => post,
                                Err(stale) => {
                                    log::info!(
                                        "ratification_lane: PR #{pr} key {} review dropped: {stale}",
                                        key.wire()
                                    );
                                    record_key(nwo, pr, head_sha, key, OUTCOME_STALE, None, None);
                                    return None;
                                }
                            }
                        }
                        Some(Err(ReviewError::Placeholder(reason))) => {
                            KeyPost::Withheld(VerdictPlaceholder, reason)
                        }
                        Some(Err(ReviewError::Invalid(reason))) => {
                            KeyPost::Withheld(VerdictInvalid, reason)
                        }
                        Some(Err(ReviewError::NoVerdict(reason))) => KeyPost::Withheld(
                            NoVerdict,
                            format!(
                                "{reason}; {}",
                                post_no_verdict_notice(pr, key, head_sha, prs, sink, apps)
                            ),
                        ),
                        None => {
                            KeyPost::Withheld(OutputMissing, "no session output captured".into())
                        }
                    }
                }
                KeyOutcome::Ran(other) => KeyPost::Withheld(
                    InvocationFailed,
                    format!("session did not succeed: {other:?}"),
                ),
                KeyOutcome::FailedClosed(reason) => {
                    KeyPost::Withheld(PreLaunchFailed, reason.clone())
                }
            };
            log_key_outcome(pr, head_sha, key, &result);
            Some((key, result))
        })
        .collect()
}

/// The no-verdict notice's opening line (`<!-- loom:ratification-no-verdict
/// key=<ee|market> head=<40-hex head> -->`): what the lane and
/// `ratification-lane status` read back to find the notice a head carries.
pub const NO_VERDICT_NOTICE_PREFIX: &str = "<!-- loom:ratification-no-verdict ";

/// The notice a PR gets when `key`'s review at `head_sha` ended without a
/// verdict (#17687): the marker line first, then fixed text — the same words
/// whatever made the reviewer stop, and never a word of the review, which may
/// be about the thing it stopped for. It is not a key marker and completes no
/// key ([`scan_markers`] reads nothing in it).
#[must_use]
pub fn no_verdict_notice_body(key: Key, head_sha: &str, pr: u64) -> String {
    let short: String = head_sha.chars().take(12).collect();
    format!(
        "{NO_VERDICT_NOTICE_PREFIX}key={} head={head_sha} -->\n\
         The {} key review at head `{short}` ended without a verdict, so no key marker was \
         posted. The lane holds this key at this head for 24 hours. A new head starts a fresh \
         review, and `loom-daemon ratification-lane request {pr} --key {}` runs it again now.",
        key.wire(),
        key.wire(),
        key.wire()
    )
}

/// The key and the head a no-verdict notice names (the head, lowercase):
/// `Some` only when the body's first line is the marker with a well-formed
/// key and a full 40-hex head.
#[must_use]
pub fn no_verdict_notice(body: &str) -> Option<(Key, String)> {
    let first = body.lines().next()?.trim();
    let rest = first
        .strip_prefix(NO_VERDICT_NOTICE_PREFIX)?
        .strip_suffix(" -->")?;
    let (key, head) = rest.split_once(' ')?;
    let key = super::ratification_request::key_named(key.strip_prefix("key=")?)?;
    let head = head.strip_prefix("head=")?;
    is_full_sha(head).then(|| (key, head.to_ascii_lowercase()))
}

/// Whether the trusted thread already carries the no-verdict notice for `key`
/// at `head_sha`: this host's, another host's, or one an earlier request
/// left.
fn no_verdict_notice_in(comments: &[Comment], key: Key, head_sha: &str) -> bool {
    comments.iter().any(|c| {
        no_verdict_notice(&c.body).is_some_and(|(at_key, at_head)| {
            at_key == key && at_head.eq_ignore_ascii_case(head_sha)
        })
    })
}

/// Put the no-verdict notice for `key` at `head_sha` on the PR, at most once
/// per head and key (#17687). The attempt ledger that holds the key is per
/// host and fails open, so the thread is the one record every host shares:
/// the PR's trusted comments are read first, and a notice already there is
/// left as the one notice. A key marked at the head since the session ran
/// (another writer's marker, found by [`marked_in`]) needs none — the key is
/// complete. A re-read that fails or is shed posts nothing blind. Returns
/// what became of the notice, for the withheld reason. Under a config that
/// counts App reviews (#17858) the reviews are read beside the comments.
fn post_no_verdict_notice(
    pr: u64,
    key: Key,
    head_sha: &str,
    prs: &dyn PrSource,
    sink: &dyn CommentSink,
    apps: &ReviewApps,
) -> String {
    let thread = prs
        .trusted_comments(pr)
        .and_then(|comments| reviews_for(apps, prs, pr).map(|reviews| (comments, reviews)));
    let (comments, reviews) = match thread {
        Ok(thread) => thread,
        Err(reason) => {
            return format!("no notice posted, the re-read failed: {reason}");
        }
    };
    let block_id = pr_block(prs.nwo(), pr);
    if marked_in(apps, &comments, &reviews, key, head_sha, &block_id).is_some() {
        return "no notice: the key was marked at this head while the session ran".into();
    }
    if no_verdict_notice_in(&comments, key, head_sha) {
        return "the notice is already on the PR".into();
    }
    match sink.post(pr, &no_verdict_notice_body(key, head_sha, pr)) {
        Ok(()) => "notice posted".into(),
        Err(e) => format!("notice post failed: {e}"),
    }
}

/// Log one key's outcome: a review kept off the PR because the key was
/// already marked at the head, and — once per reason — a withheld key.
fn log_key_outcome(pr: u64, head_sha: &str, key: Key, result: &KeyPost) {
    if let KeyPost::Superseded(reason) = result {
        log::info!("ratification_lane: PR #{pr} key {} not posted: {reason}", key.wire());
    }
    let reason = match result {
        KeyPost::Withheld(_, reason) => Cow::Borrowed(reason.as_str()),
        KeyPost::AppPostFailed(error) => Cow::Owned(format!("App review post failed: {error}")),
        _ => return,
    };
    let kind = match key {
        Key::Ee => "withheld:ee",
        Key::Market => "withheld:market",
    };
    if warn_once(pr, head_sha, kind, &reason) {
        log::warn!("ratification_lane: PR #{pr} key {} withheld: {reason}", key.wire());
    }
}

/// The trusted marker for `key` at `head_sha` on the PR `block_id` names,
/// in the forms that count: [`key_marked_with`], the rule [`keys_marked`]
/// and so selection are built on. Both of the lane's re-checks read through
/// it, so neither can find a key complete that the next selection would not.
fn marked_in(
    apps: &ReviewApps,
    comments: &[Comment],
    reviews: &[Review],
    key: Key,
    head_sha: &str,
    block_id: &str,
) -> Option<MarkerFound> {
    key_marked_with(apps, comments, reviews, key, head_sha, block_id)
}

/// [`KeyPost::Superseded`]'s account of the marker already at the head.
fn superseded_by(found: &MarkerFound) -> String {
    format!(
        "a trusted marker for this key is already at this head (verdict={}, reviewer={})",
        found.verdict.as_deref().unwrap_or("none"),
        found.reviewer.as_deref().unwrap_or("none")
    )
}

/// A key the pre-dispatch re-read found no longer missing
/// ([`missing_keys_with`]): another writer marked it at the head after
/// selection's read, so this pass runs no session for it.
fn superseded_meanwhile(
    apps: &ReviewApps,
    comments: &[Comment],
    reviews: &[Review],
    key: Key,
    head_sha: &str,
    block_id: &str,
) -> KeyPost {
    let marked = match marked_in(apps, comments, reviews, key, head_sha, block_id) {
        Some(found) => superseded_by(&found),
        None => format!("{} is marked at this head", key.wire()),
    };
    KeyPost::Superseded(format!("{marked}; it landed after selection's read, so no session ran"))
}

/// The body a key's review is sent to its App endpoint with (#17858): what
/// [`marker_comment`] would post as a comment, unsplit — one review carries
/// the whole escaped review text, so no continuation is needed and the
/// marker stands as the review's first line.
fn app_review_body(
    key: Key,
    verdict: &str,
    block: &str,
    head_sha: &str,
    reviewer: &str,
    date: &str,
    text: &str,
) -> String {
    marker_comment(
        key,
        verdict,
        block,
        head_sha,
        reviewer,
        date,
        &ReviewParts {
            key,
            text: vec![verdict_parts(text).concat()],
            digest: None,
        },
    )
}

/// Put one key's parsed review on the PR whole (#16143): its continuations
/// first (parts 2..n), then the marker comment with part 1 — so the gate
/// never sees "key posted" over a partial review. A continuation the forge
/// refuses leaves no marker (`PostFailed`); the attempt counts toward the cap
/// (#15329) and the next pass reviews the key again. One that needs more
/// than [`MAX_VERDICT_PARTS`] parts is withheld whole as
/// [`WithheldClass::VerdictTooLong`]. Called only after the PR's trusted
/// comments were read and the key found still missing at the head
/// ([`post_review`], [`post_kept`]).
///
/// A key with an App (#17858) goes to the App's endpoint instead
/// ([`CommentSink::post_review`], [`app_review_body`]): never as a comment,
/// whatever the endpoint answers. A failed post is
/// [`WithheldClass::PostFailed`]; a `409` — the PR left the head — is `Err`:
/// the review is dropped, nothing is posted or counted, and the next pass
/// reviews the head the PR is at. `nwo` is the PR's repo and `session` the
/// lane session that ran the review, both for the request.
#[allow(clippy::too_many_arguments)]
fn publish_review(
    pr: u64,
    key: Key,
    review: &ParsedReview,
    nwo: &str,
    block: &str,
    head_sha: &str,
    date: &str,
    apps: &ReviewApps,
    session: Option<&str>,
    sink: &dyn CommentSink,
) -> Result<KeyPost, String> {
    let reviewer = super::ratification_dispatch::role_name(key);
    if let Some(app) = apps.app(key) {
        let body =
            app_review_body(key, &review.token, block, head_sha, reviewer, date, &review.text);
        let commit = head_sha.to_ascii_lowercase();
        let post = super::ratification_app::ReviewPost::new(
            key,
            &review.token,
            nwo,
            pr,
            &commit,
            session,
            &body,
        );
        return match sink.post_review(app, &post) {
            Ok(super::ratification_app::Posted::Posted) => {
                log::info!(
                    "ratification_lane: PR #{pr} key {} review posted as an App review ({} characters)",
                    key.wire(),
                    review.text.chars().count()
                );
                Ok(KeyPost::Posted)
            }
            Ok(super::ratification_app::Posted::HeadMoved) => Err(format!(
                "the endpoint refused the review because the PR left {head_sha} (HTTP 409): \
                 nothing was posted, and the head the PR is at is the next pass's"
            )),
            Err(why) => Ok(KeyPost::AppPostFailed(why)),
        };
    }
    let parts = ReviewParts::new(key, &review.text);
    for (i, part) in parts.text.iter().enumerate().skip(1) {
        let mut body = continuation_header(
            parts.key,
            reviewer,
            head_sha,
            i + 1,
            parts.text.len(),
            parts.digest.as_deref(),
        );
        body.push_str(part);
        body.push('\n');
        if let Err(e) = sink.post(pr, &body) {
            return Ok(KeyPost::Withheld(
                WithheldClass::PostFailed,
                format!("continuation post failed: {e}"),
            ));
        }
    }
    Ok(sink
        .post(pr, &marker_comment(key, &review.token, block, head_sha, reviewer, date, &parts))
        .map(|()| KeyPost::Posted)
        .unwrap_or_else(|e| {
            KeyPost::Withheld(WithheldClass::PostFailed, format!("marker post failed: {e}"))
        }))
}

/// Whether a forge read that failed with `reason` was **shed** — not sent,
/// because no reader could serve the repo — rather than refused. Every shed
/// a `String`-typed caller sees ([`PrSource::trusted_comments`],
/// [`PrSource::live_head`]) ends with the router's stable marker
/// ([`crate::gh_invocation::SHED_MARKER`]); a refusal carries the forge's
/// own status and stderr, which never does.
#[must_use]
pub(crate) fn read_was_shed(reason: &str) -> bool {
    reason.contains(crate::gh_invocation::SHED_MARKER)
}

/// The class a re-read that failed with `reason` withholds a key under
/// (#17855): [`WithheldClass::ReadShed`] when the router shed it — nothing
/// was sent — and [`WithheldClass::PostFailed`] when the forge refused it.
/// Every read a post or a dispatch is gated on answers through it.
pub(super) fn reread_class(reason: &str) -> WithheldClass {
    if read_was_shed(reason) {
        WithheldClass::ReadShed
    } else {
        WithheldClass::PostFailed
    }
}

/// Post one key's freshly parsed review whole (#16143,
/// [`publish_review`]). The full review text is logged once, first, so
/// recovering a review — posted, refused or withheld — is a re-read and never
/// a re-review.
///
/// Right before the first comment goes out, the PR's trusted comments are
/// read again through `prs` (#16859): the last look is a session old, and
/// another writer may have marked this key at this head since. A marker
/// already there — by [`marked_in`], the rule selection reads — posts
/// nothing ([`KeyPost::Superseded`]). A re-read the forge refused withholds
/// the post as [`WithheldClass::PostFailed`] (a counted attempt, #15329)
/// rather than mint on an unread history; one the router shed withholds it
/// as [`WithheldClass::ReadShed`] and keeps the review in `kept` (#17855),
/// so the next pass whose reads are served posts it with no new session.
/// `nwo` (`owner/name`) is the repo the kept review is keyed on, and the
/// repo an App review is posted to. Under a config that counts App reviews
/// (#17858) the PR's formal reviews are read again beside the comments, by
/// the same rule: a review the forge refused withholds the post as
/// `PostFailed`, one the router shed keeps the review.
#[allow(clippy::too_many_arguments)]
fn post_review(
    pr: u64,
    key: Key,
    review: &ParsedReview,
    nwo: &str,
    block: &str,
    head_sha: &str,
    date: &str,
    prs: &dyn PrSource,
    sink: &dyn CommentSink,
    kept: &mut super::ratification_kept::Kept,
    apps: &ReviewApps,
    session: Option<&str>,
) -> Result<KeyPost, String> {
    let parts = verdict_parts(&review.text);
    log::info!(
        "ratification_lane: PR #{pr} key {} review text ({} characters, {} part{}):\n{}",
        key.wire(),
        review.text.chars().count(),
        parts.len(),
        if parts.len() == 1 { "" } else { "s" },
        review.text
    );
    if parts.len() > MAX_VERDICT_PARTS {
        return Ok(KeyPost::Withheld(
            WithheldClass::VerdictTooLong,
            format!(
                "review is {} characters: {} parts of at most {MAX_VERDICT_CHARS} characters each, \
                 more than the {MAX_VERDICT_PARTS} a key may post",
                review.text.chars().count(),
                parts.len()
            ),
        ));
    }
    let block_id = pr_block(prs.nwo(), pr);
    let thread = prs
        .trusted_comments(pr)
        .and_then(|comments| reviews_for(apps, prs, pr).map(|reviews| (comments, reviews)));
    let (comments, reviews) = match thread {
        Ok(thread) => thread,
        Err(reason) => {
            return if read_was_shed(&reason) {
                kept.insert(super::ratification_kept::KeptReview {
                    repo: nwo.to_string(),
                    pr,
                    head_sha: head_sha.to_ascii_lowercase(),
                    key: key.wire().to_string(),
                    token: review.token.clone(),
                    text: review.text.clone(),
                    session: session.map(str::to_owned),
                    at: chrono::Utc::now(),
                });
                Ok(KeyPost::Withheld(
                    WithheldClass::ReadShed,
                    format!(
                        "post-time re-read was shed, so the marker was not posted blind; the \
                         review is kept on this host until a re-read is served: {reason}"
                    ),
                ))
            } else {
                Ok(KeyPost::Withheld(
                    WithheldClass::PostFailed,
                    format!(
                        "post-time re-read failed, so the marker was not posted blind: {reason}"
                    ),
                ))
            };
        }
    };
    if let Some(found) = marked_in(apps, &comments, &reviews, key, head_sha, &block_id) {
        return Ok(KeyPost::Superseded(superseded_by(&found)));
    }
    publish_review(pr, key, review, nwo, block, head_sha, date, apps, session, sink)
}

/// Post the review this host kept for `key` of `pr` at `head_sha` (#17855),
/// or say why it is gone. The pre-dispatch re-read of the trusted thread —
/// `comments`, read just now, with no session since — is the comment half of
/// the rule against posting blind:
///
/// - a marker for the key already in it ([`KeyPost::Superseded`]) drops the
///   review: another writer marked the key while it was kept;
/// - under a config that counts App reviews (#17858) the formal reviews are
///   read beside it, by the same rule: a shed read keeps the review as
///   [`WithheldClass::ReadShed`], a refused one drops it as one counted
///   [`WithheldClass::PostFailed`], and a qualifying App review for the key
///   drops it as [`KeyPost::Superseded`];
/// - otherwise the head is read once more, the other half, since a kept
///   review can be hours old. A head read the router **shed** keeps the
///   review and withholds the key as [`WithheldClass::ReadShed`]: nothing
///   was sent, nothing is counted, and the next pass tries again. A head
///   read the forge **refused** drops the review as one counted
///   [`WithheldClass::PostFailed`] attempt, as any other refusal;
/// - a PR at another head is `Err`: the review was for a head the PR has
///   left, so it is dropped, nothing is posted or counted, and the key has
///   no tick outcome — the next pass reviews the head the PR is at;
/// - otherwise the review goes out whole ([`publish_review`]), and the forge
///   refusing it drops it as one counted [`WithheldClass::PostFailed`].
///
/// The review leaves `kept` with every outcome but the shed read.
#[allow(clippy::too_many_arguments)]
fn post_kept(
    repo: &str,
    pr: u64,
    key: Key,
    head_sha: &str,
    comments: &[Comment],
    prs: &dyn PrSource,
    sink: &dyn CommentSink,
    kept: &mut super::ratification_kept::Kept,
    apps: &ReviewApps,
) -> Result<KeyPost, String> {
    let block_id = pr_block(prs.nwo(), pr);
    let reviews = match reviews_for(apps, prs, pr) {
        Ok(reviews) => reviews,
        Err(reason) if read_was_shed(&reason) => {
            return Ok(KeyPost::Withheld(
                WithheldClass::ReadShed,
                format!("kept review not posted: the review history read was shed: {reason}"),
            ));
        }
        Err(reason) => {
            kept.take(repo, pr, head_sha, key);
            return Ok(KeyPost::Withheld(
                WithheldClass::PostFailed,
                format!("kept review not posted: the review history could not be read: {reason}"),
            ));
        }
    };
    if let Some(found) = marked_in(apps, comments, &reviews, key, head_sha, &block_id) {
        kept.take(repo, pr, head_sha, key);
        return Ok(KeyPost::Superseded(superseded_by(&found)));
    }
    match prs.live_head(pr) {
        Err(reason) if read_was_shed(&reason) => {
            return Ok(KeyPost::Withheld(
                WithheldClass::ReadShed,
                format!("kept review not posted: the head read was shed: {reason}"),
            ));
        }
        Err(reason) => {
            kept.take(repo, pr, head_sha, key);
            return Ok(KeyPost::Withheld(
                WithheldClass::PostFailed,
                format!("kept review not posted: the head could not be read: {reason}"),
            ));
        }
        Ok(live) if !live.eq_ignore_ascii_case(head_sha) => {
            kept.take(repo, pr, head_sha, key);
            return Err(format!("the PR is at {live}, not the head the review was kept for"));
        }
        Ok(_) => {}
    }
    let Some(kept_review) = kept.take(repo, pr, head_sha, key) else {
        return Err("no review was kept for this key".to_string());
    };
    log::info!(
        "ratification_lane: PR #{pr} key {} posting the review kept since {}",
        key.wire(),
        kept_review
            .at
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    );
    let review = ParsedReview {
        token: kept_review.token,
        text: kept_review.text,
    };
    let date = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    publish_review(
        pr,
        key,
        &review,
        repo,
        &block_id,
        head_sha,
        &date,
        apps,
        kept_review.session.as_deref(),
        sink,
    )
}

/// Per-PR key results of one lane pass.
pub type LaneResults = Vec<(u64, Vec<(Key, KeyPost)>)>;

/// One lane pass: select, dispatch both key sessions per candidate, post
/// markers for the keys that succeeded. A disabled `cfg` returns at once
/// without touching any source. Returns the per-PR key results.
pub fn run_lane(
    cfg: &Config,
    lane_session: Option<&str>,
    target_repo: &str,
    prs: &dyn PrSource,
    instructions: &dyn super::ratification_dispatch::InstructionSource,
    sink: &dyn CommentSink,
    runner: &mut dyn super::RoleInvocationRunner,
) -> LaneResults {
    run_lane_counted(cfg, lane_session, target_repo, prs, instructions, sink, runner).0
}

/// [`run_lane`] plus the number of PRs selection refused (the tick's `skipped`).
pub fn run_lane_counted(
    cfg: &Config,
    lane_session: Option<&str>,
    target_repo: &str,
    prs: &dyn PrSource,
    instructions: &dyn super::ratification_dispatch::InstructionSource,
    sink: &dyn CommentSink,
    runner: &mut dyn super::RoleInvocationRunner,
) -> (LaneResults, usize) {
    let (results, refused, _unreadable) =
        run_lane_stats(cfg, lane_session, target_repo, prs, instructions, sink, runner);
    (results, refused)
}

/// [`run_lane_counted`] plus the number of PRs left unselected because a
/// candidate file or comment history was unreadable. One pass with a fresh
/// [`LaneMemory`] and no ledger file: the attempt bound holds within the
/// pass only ([`run_lane_stats_with`] is the bounded lane).
pub fn run_lane_stats(
    cfg: &Config,
    lane_session: Option<&str>,
    target_repo: &str,
    prs: &dyn PrSource,
    instructions: &dyn super::ratification_dispatch::InstructionSource,
    sink: &dyn CommentSink,
    runner: &mut dyn super::RoleInvocationRunner,
) -> (LaneResults, usize, usize) {
    let memory = std::sync::Mutex::new(LaneMemory::default());
    let state = LaneState {
        memory: &memory,
        ledger: None,
        clock: &chrono::Utc::now,
    };
    let pass = run_lane_stats_with(
        cfg,
        lane_session,
        target_repo,
        prs,
        instructions,
        sink,
        runner,
        &state,
    );
    (pass.results, pass.refused, pass.unreadable)
}

/// What the attempt bound (#15315) reads and writes during one pass.
pub struct LaneState<'a> {
    /// The backoffs, the pin cache and unsaved ledger records; locked only
    /// briefly, never across a session.
    pub memory: &'a std::sync::Mutex<LaneMemory>,
    /// The host-local attempt ledger ([`ratification_attempts::ledger_path`]);
    /// `None` keeps the ledger in memory for this pass only. The kept
    /// reviews ([`super::ratification_kept`]) live beside it
    /// ([`kept_file`]) and follow the same rule.
    pub ledger: Option<&'a std::path::Path>,
    /// The clock ([`chrono::Utc::now`] in the daemon), read per candidate
    /// and again when its sessions end — never once per pass, since a pass
    /// runs its sessions one after another, each up to the role timeout.
    pub clock: &'a dyn Fn() -> chrono::DateTime<chrono::Utc>,
}

/// What one bounded lane pass did.
#[derive(Debug, Default)]
pub struct LanePass {
    /// Per-PR key results of the candidates that dispatched a key: the keys
    /// the pre-dispatch re-check found already marked (`superseded`), then
    /// each dispatched key's outcome.
    pub results: LaneResults,
    /// PRs selection refused.
    pub refused: usize,
    /// PRs not selected because a candidate file or comment history was
    /// unreadable.
    pub unreadable: usize,
    /// Candidates with no key dispatched: every missing key capped or
    /// deferred, kept back whole by the pre-dispatch re-check (#16859), or
    /// served by a kept review (#17855).
    pub held: usize,
    /// The per-key outcomes of the held candidates the pre-dispatch re-check
    /// decided (#16859): a key it found already marked at the head
    /// (`superseded`), withheld on a history it could not read (`post_failed`
    /// when the forge refused it, `read_shed` when the router shed the read),
    /// or posted from a kept review (#17855).
    /// Nothing ran for them; they count on the tick like a dispatched key's.
    pub held_keys: Vec<(Key, KeyPost)>,
    /// Missing keys not dispatched because they reached the attempt cap.
    pub capped: usize,
    /// Missing keys not dispatched because of a backoff.
    pub deferred: usize,
    /// Open PRs answered from memory with no forge read (#15864): settled
    /// at this head as not a ratification PR, or as one with both keys
    /// marked.
    pub settled: usize,
    /// Open PRs with at least one forge read: a file list (and the head
    /// content it leads to) or a comment history.
    pub read: usize,
    /// What selection decided for every open PR it looked at, in listing
    /// order (#17492): the selected no less than the passed over.
    pub decisions: Vec<Decision>,
}

/// The bounded lane pass (#15315): selection exactly as
/// [`find_candidates_counted`] makes it, then, per candidate, only the
/// missing keys that are neither **capped** (at
/// [`ratification_attempts::MAX_COUNTED_ATTEMPTS_PER_WINDOW`] counted attempts
/// at this head in the window, read from the ledger) nor **deferred** (a
/// backoff in [`LaneMemory`]) are dispatched. After the markers are posted
/// each withheld key is accounted, stamped with `state.clock` read when the
/// candidate's sessions ended: a counted attempt
/// ([`ratification_attempts::counts_toward_cap`]) is recorded in the ledger,
/// anything else starts its backoff
/// ([`ratification_attempts::backoff_for`]). A counted
/// [`WithheldClass::PostFailed`] also emits one `ratification_lane.post_failed`
/// span ([`post_failed_span`], #15329), where the attempt is recorded — never
/// for an entry the pass merely loaded. A [`WithheldClass::ReadShed`] key
/// (#17855) is neither counted nor backed off. The ledger is saved after each
/// candidate that recorded an attempt, and pruned and saved again at the
/// end; a ledger that cannot be read is treated as empty and one that
/// cannot be saved is kept in `state.memory`, so the bound fails open and
/// still holds on this host.
///
/// Selection reads through [`super::ratification_settled`] (#15864): what a
/// pass positively learned about a PR at its head is kept in `state.memory`,
/// so a later pass reads the forge only for a PR that is new, has a new
/// head, has a key still missing, or whose verdict has aged out.
///
/// Right before a candidate's keys are dispatched its trusted comments are
/// read again (#16859): a pass computes every selection up front and then
/// runs its sessions one after another, so a key marked at the head since
/// selection's read is dropped and records [`KeyPost::Superseded`] with no
/// instruction read, session or post. A re-read the forge refused withholds
/// the whole dispatch for that PR as [`WithheldClass::PostFailed`]; one the
/// router shed withholds it as [`WithheldClass::ReadShed`] and counts
/// nothing. A candidate left with no key to run counts as held, its outcomes
/// on [`LanePass::held_keys`].
///
/// A key whose review this host kept (#17855, [`super::ratification_kept`])
/// is not dispatched: once the re-read above finds it still missing, its
/// kept review is posted ([`post_kept`]) after the head is read once more.
/// No session, instruction read, cap or backoff is involved, and the kept
/// reviews are saved as soon as one is kept or leaves, beside the ledger.
///
/// Every decision the pass makes for a key of a PR is one
/// `ratification_lane.key` span ([`key_span`], #16859): repo, PR, head, key
/// and outcome — `posted`, `superseded`, a withheld class, or `capped` /
/// `deferred` / [`OUTCOME_STALE`] for a missing key that was not dispatched.
/// A dispatched key's span also carries what its rubric check found (#17499,
/// [`KEY_RUBRIC`]); a key not dispatched carries none.
#[allow(clippy::too_many_arguments)]
pub fn run_lane_stats_with(
    cfg: &Config,
    lane_session: Option<&str>,
    target_repo: &str,
    prs: &dyn PrSource,
    instructions: &dyn super::ratification_dispatch::InstructionSource,
    sink: &dyn CommentSink,
    runner: &mut dyn super::RoleInvocationRunner,
    state: &LaneState<'_>,
) -> LanePass {
    use ratification_attempts::lock;
    let (true, Some(ee), Some(market)) = (cfg.enabled, cfg.ee.as_ref(), cfg.market.as_ref()) else {
        return LanePass::default();
    };
    let journal = super::ratification_request::Journal {
        repo: target_repo,
        sink,
        memory: state.memory,
        apps: &cfg.apps,
    };
    let (mut ledger, mut dirty) = load_ledger(state);
    let (mut kept, mut kept_dirty) = load_kept(state);
    let instructions = ratification_attempts::CachedInstructions::new(instructions, state.memory);
    let prs = super::ratification_settled::Remembered::new(
        prs,
        state.memory,
        target_repo,
        lane_session,
        state.clock,
        &cfg.apps,
    );
    let found = find_candidates_decided(cfg, lane_session, &prs);
    record_decisions(target_repo, &found.decisions, state);
    journal.retry(&prs.listed());
    let mut pass = LanePass {
        unreadable: found.unreadable,
        settled: prs.settled(),
        read: prs.read(),
        decisions: found.decisions,
        ..LanePass::default()
    };
    // A kept review posts on the next pass whose reads are served, whatever
    // selection decided about its PR (#17855). A candidate's is posted in
    // the loop below; one kept for a PR the listing still shows at that head
    // but selection passed over — a detector-clear PR an operator's
    // now-consumed request had selected, a PR both of whose keys another
    // writer marked, one whose file list was unreadable — is offered its
    // reads here, and dropped if the forge refuses or the key is marked. A
    // PR the listing no longer shows at that head is the prune's.
    let candidates: std::collections::HashSet<(u64, String)> = found
        .selections
        .iter()
        .filter_map(|sel| match sel {
            Selection::Candidate { pr, head_sha, .. } => Some((*pr, head_sha.to_ascii_lowercase())),
            _ => None,
        })
        .collect();
    let listed = prs.listed();
    let mut served_prs = std::collections::HashSet::new();
    for review in kept.reviews.clone() {
        let Some(key) = review.key() else {
            continue;
        };
        let at = (review.pr, review.head_sha.to_ascii_lowercase());
        if !review.repo.eq_ignore_ascii_case(target_repo)
            || candidates.contains(&at)
            || !listed.contains(&at)
        {
            continue;
        }
        let mut posts = Vec::new();
        let kept_before = kept.reviews.len();
        match prs.trusted_comments(review.pr) {
            Ok(comments) => {
                match post_kept(
                    target_repo,
                    review.pr,
                    key,
                    &review.head_sha,
                    &comments,
                    &prs,
                    sink,
                    &mut kept,
                    &cfg.apps,
                ) {
                    Ok(post) => posts.push((key, post)),
                    Err(stale) => {
                        log::info!(
                            "ratification_lane: PR #{} key {} kept review dropped: {stale}",
                            review.pr,
                            key.wire()
                        );
                        record_key(
                            target_repo,
                            review.pr,
                            &review.head_sha,
                            key,
                            OUTCOME_STALE,
                            None,
                            None,
                        );
                    }
                }
            }
            Err(reason) => {
                let class = reread_class(&reason);
                if class == WithheldClass::PostFailed {
                    kept.take(target_repo, review.pr, &review.head_sha, key);
                }
                posts.push((
                    key,
                    KeyPost::Withheld(
                        class,
                        format!(
                            "kept review not posted: the thread could not be re-read: {reason}"
                        ),
                    ),
                ));
            }
        }
        for (key, post) in &posts {
            log_key_outcome(review.pr, &review.head_sha, *key, post);
        }
        let ended = (state.clock)();
        dirty |= account_posts(
            state,
            target_repo,
            &mut ledger,
            review.pr,
            &review.head_sha,
            &posts,
            &super::ratification_dispatch::Dispatched::default(),
            ee,
            market,
            ended,
            &cfg.apps,
        );
        kept_dirty |= kept.reviews.len() != kept_before;
        if !posts.is_empty() {
            served_prs.insert(review.pr);
            pass.held_keys.extend(posts);
        }
    }
    pass.held += served_prs.len();
    for sel in found.selections {
        match sel {
            Selection::Refused { pr, reason } => {
                pass.refused += 1;
                log::info!("ratification_lane: PR #{pr} refused: {reason}");
            }
            Selection::Candidate {
                pr,
                head_sha,
                missing,
                lifted,
                passed_over,
            } => {
                let slot = |key: Key| ratification_attempts::KeySlot {
                    repo: target_repo,
                    pr,
                    head_sha: &head_sha,
                    key,
                    pin: match key {
                        Key::Ee => ee,
                        Key::Market => market,
                    },
                };
                // The clock is read per candidate and again once its
                // sessions end, never once per pass: the sessions run one
                // after another, each up to the role timeout.
                let now = (state.clock)();
                let mut run = Vec::new();
                for key in missing {
                    // A review this host kept for the key at this head
                    // (#17855) is posted, not reviewed again: no session
                    // runs for it, so neither the cap nor a backoff — both
                    // bounds on sessions — holds it. Otherwise a key a
                    // standing operator request names is not held by the
                    // attempt cap (#17493): the request lifts it for one
                    // dispatch. A backoff still holds it — a host fault is
                    // not the PR's to override — and so does the re-check
                    // below.
                    if kept.get(target_repo, pr, &head_sha, key).is_some() {
                        run.push(key);
                    } else if !lifted.contains(&key)
                        && ledger
                            .capped_until(target_repo, pr, &head_sha, key, now)
                            .is_some()
                    {
                        pass.capped += 1;
                        record_key(target_repo, pr, &head_sha, key, OUTCOME_CAPPED, None, None);
                    } else if lock(state.memory).deferred(&slot(key), now) {
                        pass.deferred += 1;
                        record_key(target_repo, pr, &head_sha, key, OUTCOME_DEFERRED, None, None);
                    } else {
                        run.push(key);
                    }
                }
                if run.is_empty() {
                    pass.held += 1;
                    continue;
                }
                // The pre-dispatch re-check (#16859). This candidate's
                // `missing` is as old as the pass, and a pass can run for
                // hours: a key another writer marked at the head since must
                // not be reviewed again. Only a key about to be dispatched
                // is re-read for — a capped or deferred one runs nothing
                // either way. Under a config that counts App reviews
                // (#17858) the formal reviews are re-read beside the
                // comments, through the same rule.
                let mut decided = Vec::new();
                let mut requests = super::ratification_request::Reading::default();
                let block_id = pr_block(prs.nwo(), pr);
                let thread = prs.trusted_comments(pr).and_then(|comments| {
                    reviews_for(&cfg.apps, &prs, pr).map(|reviews| (comments, reviews))
                });
                match thread {
                    Ok((comments, reviews)) => {
                        // Selection's own rule, on what the forge has now.
                        // (The history is read, so this cannot fail; should
                        // it, every key is missing: nothing is dropped.)
                        let still_missing = missing_keys_with(
                            &cfg.apps,
                            &comments,
                            Ok(&reviews),
                            &head_sha,
                            &block_id,
                        )
                        .unwrap_or_else(|_| vec![Key::Ee, Key::Market]);
                        // A key marked at the head is complete: a review kept
                        // for it is dropped, not posted.
                        for key in [Key::Ee, Key::Market] {
                            if !still_missing.contains(&key)
                                && kept.take(target_repo, pr, &head_sha, key).is_some()
                            {
                                kept_dirty = true;
                            }
                        }
                        run.retain(|key| {
                            if still_missing.contains(key) {
                                true
                            } else {
                                decided.push((
                                    *key,
                                    superseded_meanwhile(
                                        &cfg.apps, &comments, &reviews, *key, &head_sha, &block_id,
                                    ),
                                ));
                                false
                            }
                        });
                        // The lift is read again with the markers: a request
                        // spent since selection's read — another host's
                        // record, or a deleted request — lifts nothing now.
                        requests = super::ratification_request::on_thread(&comments, &head_sha);
                        run.retain(|key| {
                            if requests.available(*key).is_some() {
                                return true;
                            }
                            if requests.reserved.iter().any(|r| r.key == *key) {
                                decided.push((
                                    *key,
                                    KeyPost::Superseded(
                                        "another dispatch reserved this key".into(),
                                    ),
                                ));
                                return false;
                            }
                            if !lifted.contains(key) {
                                return true;
                            }
                            if ledger
                                .capped_until(target_repo, pr, &head_sha, *key, now)
                                .is_some()
                            {
                                pass.capped += 1;
                                record_key(
                                    target_repo,
                                    pr,
                                    &head_sha,
                                    *key,
                                    OUTCOME_CAPPED,
                                    None,
                                    None,
                                );
                            } else if passed_over {
                                decided.push((
                                    *key,
                                    KeyPost::Superseded(
                                        "the operator request that selected this key was spent \
                                         after selection's read, and nothing else selects this \
                                         PR, so no session ran"
                                            .to_string(),
                                    ),
                                ));
                            } else {
                                // A held PR's missing key is a candidate with
                                // or without the request.
                                return true;
                            }
                            false
                        });
                        // A kept review posts here or not this pass (#17855):
                        // the thread was read just now, nothing has run since,
                        // and the head is read once more before the post.
                        // Whatever becomes of it, the key runs no session.
                        run.retain(|key| {
                            if kept.get(target_repo, pr, &head_sha, *key).is_none() {
                                return true;
                            }
                            let before = kept.reviews.len();
                            match post_kept(
                                target_repo,
                                pr,
                                *key,
                                &head_sha,
                                &comments,
                                &prs,
                                sink,
                                &mut kept,
                                &cfg.apps,
                            ) {
                                Ok(post) => decided.push((*key, post)),
                                Err(stale) => {
                                    log::info!(
                                        "ratification_lane: PR #{pr} key {} kept review dropped: {stale}",
                                        key.wire()
                                    );
                                    record_key(
                                        target_repo,
                                        pr,
                                        &head_sha,
                                        *key,
                                        OUTCOME_STALE,
                                        None,
                                        None,
                                    );
                                }
                            }
                            kept_dirty |= kept.reviews.len() != before;
                            false
                        });
                    }
                    Err(reason) => {
                        // Fail closed: an unread history says nothing about
                        // the head, so nothing is reviewed on it. A shed
                        // re-read is not the forge's refusal (#17855): it
                        // withholds the dispatch as `read_shed` and counts
                        // nothing. A refusal counts, and ends a review kept
                        // for one of these keys too, so the key is the
                        // cap's again on the next pass.
                        let class = reread_class(&reason);
                        decided.extend(run.drain(..).map(|key| {
                            if class == WithheldClass::PostFailed
                                && kept.take(target_repo, pr, &head_sha, key).is_some()
                            {
                                kept_dirty = true;
                            }
                            (
                                key,
                                KeyPost::Withheld(
                                    class,
                                    format!(
                                        "pre-dispatch re-read failed, so no session was dispatched: {reason}"
                                    ),
                                ),
                            )
                        }));
                    }
                }
                use super::ratification_dispatch::{Dispatched, KeyOutcome, ReviewTarget};
                use super::ratification_request::{Event, Reservation};
                let pr_ref = format!("{target_repo}#{pr}@{head_sha}");
                let target = ReviewTarget {
                    repo: target_repo,
                    head: &head_sha,
                    pr_ref: &pr_ref,
                    src: &instructions,
                };
                let mut dispatched = Dispatched::default();
                for key in run {
                    let pin = if key == Key::Ee { ee } else { market };
                    let claim = requests.available(key).map(|id| Reservation::new(id, key));
                    let attempt =
                        target.run_key(key, pin, runner, &mut dispatched, || match &claim {
                            Some(c) => c.acquire(pr, &head_sha, &block_id, &prs, &journal),
                            None => Ok(()),
                        });
                    if let Err(post) = attempt {
                        decided.push((key, post));
                    } else if let Some(claim) = claim {
                        let event = match dispatched.get(key) {
                            Some(KeyOutcome::Ran(_)) => Event::Consumed,
                            Some(KeyOutcome::FailedClosed(_))
                                if dispatched.failure(key)
                                    == Some(
                                        &super::ratification_dispatch::AttemptFailure::PreLaunch,
                                    ) =>
                            {
                                Event::Released
                            }
                            // The instructions failed before admission. No reservation exists.
                            _ => continue,
                        };
                        claim.finish(pr, &head_sha, event, &journal);
                    }
                }
                for (key, post) in &decided {
                    log_key_outcome(pr, &head_sha, *key, post);
                }
                let mut posts = decided;
                // Finish both sessions before publishing either review.
                let kept_before = kept.reviews.len();
                posts.extend(post_markers(
                    pr,
                    target_repo,
                    &head_sha,
                    &dispatched,
                    &prs,
                    sink,
                    &mut kept,
                    &cfg.apps,
                    lane_session,
                ));
                kept_dirty |= kept.reviews.len() != kept_before;
                let ended = (state.clock)();
                dirty |= account_posts(
                    state,
                    target_repo,
                    &mut ledger,
                    pr,
                    &head_sha,
                    &posts,
                    &dispatched,
                    ee,
                    market,
                    ended,
                    &cfg.apps,
                );
                // Saved now, not at the end of the pass: a pass can run for
                // hours, and a daemon that exits mid-pass (a roll restart)
                // must not lose the attempts it already counted.
                if dirty {
                    save_ledger(state, &ledger);
                    dirty = false;
                }
                if kept_dirty {
                    save_kept(state, &kept);
                    kept_dirty = false;
                }
                if dispatched.ee.is_none() && dispatched.market.is_none() {
                    pass.held += 1;
                    pass.held_keys.extend(posts);
                } else {
                    pass.results.push((pr, posts));
                }
            }
        }
    }
    // Forget a PR's records and backoffs once the forge lists it closed or
    // at another head (critique A10), and its settled verdicts once it lists
    // it at another head or base: judged against the open-PR listing, never
    // the candidates, since a PR whose file list or comments failed to read
    // this pass is still open and must keep its cap. An empty listing may be
    // a failed read, so it forgets nothing — a kept review too.
    let (listed, at_bases) = (prs.listed(), prs.listed_at_bases());
    let empty = listed.is_empty();
    let (listed, at_bases) = ((!empty).then_some(&listed), (!empty).then_some(&at_bases));
    let now = (state.clock)();
    dirty |= ledger.prune(now, listed);
    lock(state.memory).prune(target_repo, now, listed, at_bases);
    for dropped in kept.prune(target_repo, listed) {
        log::info!(
            "ratification_lane: PR #{} key {} kept review dropped: the forge no longer lists \
             the PR open at the head it was kept for ({})",
            dropped.pr,
            dropped.key,
            dropped.head_sha
        );
        kept_dirty = true;
    }
    if dirty {
        save_ledger(state, &ledger);
    }
    if kept_dirty {
        save_kept(state, &kept);
    }
    pass
}

/// Account for one PR's key outcomes once its work for the pass has ended
/// (#15315, #15329): the key span per outcome, then a counted attempt
/// ([`ratification_attempts::counts_toward_cap`]) is recorded in the ledger
/// — with one `ratification_lane.post_failed` span per counted post failure,
/// emitted here where the attempt is recorded and never for a ledger entry
/// merely loaded — and anything else starts its backoff
/// ([`ratification_attempts::backoff_for`]). `dispatched` is the PR's
/// sessions, read for a key's rubric class and failure evidence; the
/// outcomes of a kept review posted for a PR that ran none take an empty
/// one. Returns whether the ledger gained a record. `ee` and `market` are
/// the keys' instruction pins, which a pin backoff is keyed on; `apps` says
/// which form each key posts in (#17858), for the key spans.
#[allow(clippy::too_many_arguments)]
fn account_posts(
    state: &LaneState<'_>,
    target_repo: &str,
    ledger: &mut ratification_attempts::Ledger,
    pr: u64,
    head_sha: &str,
    posts: &[(Key, KeyPost)],
    dispatched: &super::ratification_dispatch::Dispatched,
    ee: &Pin,
    market: &Pin,
    ended: chrono::DateTime<chrono::Utc>,
    apps: &ReviewApps,
) -> bool {
    use ratification_attempts::{backoff_for, counts_toward_cap, lock, AttemptRecord, KeySlot};
    let mut dirty = false;
    for (key, post) in posts {
        // An outcome of the posting step says which form it was made in.
        let posting =
            (!matches!(post, KeyPost::Superseded(_))).then(|| (apps.posted_form(*key), post));
        record_key(target_repo, pr, head_sha, *key, post.wire(), dispatched.rubric(*key), posting);
        let class = match post {
            KeyPost::AppPostFailed(_) => WithheldClass::PostFailed,
            KeyPost::Withheld(class, _) => *class,
            _ => continue,
        };
        if counts_toward_cap(class, dispatched.failure(*key)) {
            ledger.record(AttemptRecord {
                repo: target_repo.to_string(),
                pr,
                head_sha: head_sha.to_string(),
                key: key.wire().to_string(),
                class: class.wire().to_string(),
                at: ended,
            });
            dirty = true;
            // One event per failed post just counted (#15329).
            if class == WithheldClass::PostFailed {
                record_post_failed(target_repo, pr, head_sha, *key, apps.posted_form(*key));
            }
        } else {
            let kind = backoff_for(class, dispatched.failure(*key));
            let slot = KeySlot {
                repo: target_repo,
                pr,
                head_sha,
                key: *key,
                pin: if *key == Key::Ee { ee } else { market },
            };
            lock(state.memory).back_off(kind, &slot, ended);
        }
    }
    dirty
}

/// The pass's working ledger: the file (an unreadable one is empty, logged
/// once) plus any records an earlier failed save left in memory. The flag
/// says whether it must be saved even if nothing is recorded (it was
/// unreadable, or memory held records the file lacks).
fn load_ledger(state: &LaneState<'_>) -> (ratification_attempts::Ledger, bool) {
    use ratification_attempts::{lock, Ledger};
    let Some(path) = state.ledger else {
        return (Ledger::default(), false);
    };
    let (mut ledger, mut dirty) = match ratification_attempts::load(path) {
        Ok(l) => (l, false),
        Err(reason) => {
            if warn_once(0, &path.display().to_string(), "ledger-unreadable", &reason) {
                log::warn!("ratification_lane: attempt ledger treated as empty: {reason}");
            }
            (Ledger::default(), true)
        }
    };
    let before = ledger.attempts.len();
    ledger.merge(lock(state.memory).unsaved(path));
    dirty |= ledger.attempts.len() != before;
    (ledger, dirty)
}

/// Save the pass's ledger; on failure keep its records in memory so this
/// host still stops at the cap, and log once.
fn save_ledger(state: &LaneState<'_>, ledger: &ratification_attempts::Ledger) {
    use ratification_attempts::lock;
    let Some(path) = state.ledger else {
        return;
    };
    match ratification_attempts::save(path, ledger) {
        Ok(()) => lock(state.memory).set_unsaved(path, Vec::new()),
        Err(reason) => {
            if warn_once(0, &path.display().to_string(), "ledger-unsaved", &reason) {
                log::warn!("ratification_lane: attempt ledger kept in memory only: {reason}");
            }
            lock(state.memory).set_unsaved(path, ledger.attempts.clone());
        }
    }
}

/// Where the pass keeps reviews ([`super::ratification_kept`]), when it
/// keeps them at all: beside the attempt ledger. `None` — no ledger — keeps
/// them in memory for this pass only, as it does the ledger.
fn kept_file(state: &LaneState<'_>) -> Option<std::path::PathBuf> {
    state.ledger.map(super::ratification_kept::kept_path)
}

/// The pass's kept reviews: the file (an unreadable one is empty, logged
/// once) plus any an earlier failed save left in memory. The flag says
/// whether it must be saved even if no review is kept or leaves (it was
/// unreadable, or memory held reviews the file lacks).
fn load_kept(state: &LaneState<'_>) -> (super::ratification_kept::Kept, bool) {
    use super::ratification_kept::Kept;
    use ratification_attempts::lock;
    let Some(path) = kept_file(state) else {
        return (Kept::default(), false);
    };
    let (mut kept, mut dirty) = match super::ratification_kept::load(&path) {
        Ok(k) => (k, false),
        Err(reason) => {
            if warn_once(0, &path.display().to_string(), "kept-unreadable", &reason) {
                log::warn!("ratification_lane: kept reviews treated as empty: {reason}");
            }
            (Kept::default(), true)
        }
    };
    if let Some(unsaved) = lock(state.memory).kept_unsaved(&path) {
        dirty |= kept.merge(unsaved);
    }
    (kept, dirty)
}

/// Save the pass's kept reviews; on failure keep them in memory so this
/// host still posts them, and log once.
fn save_kept(state: &LaneState<'_>, kept: &super::ratification_kept::Kept) {
    use ratification_attempts::lock;
    let Some(path) = kept_file(state) else {
        return;
    };
    match super::ratification_kept::save(&path, kept) {
        Ok(()) => lock(state.memory).set_kept_unsaved(&path, None),
        Err(reason) => {
            if warn_once(0, &path.display().to_string(), "kept-unsaved", &reason) {
                log::warn!("ratification_lane: kept reviews kept in memory only: {reason}");
            }
            lock(state.memory).set_kept_unsaved(&path, Some(kept.clone()));
        }
    }
}

/// What one lane tick did: a distinct `reason` for every way a tick can end,
/// so "never ran" and "nothing to do" are different records (#13707).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TickOutcome {
    /// `config_unreadable` | `disabled` | `repo_unresolved` | `in_flight` | `nothing_to_do` | `held`
    /// | `degraded` | `ran`, in increasing precedence among the last four.
    /// `degraded`: nothing was dispatched but some PRs were unreadable, so
    /// "no ratification PRs here" would be false. `held`: candidates were
    /// selected, none unreadable, but nothing was dispatched — every missing
    /// key capped or deferred (#15315), or kept back by the pre-dispatch
    /// re-check (#16859) or by a kept review (#17855).
    pub reason: &'static str,
    /// Candidates selected for key review, dispatched or held.
    pub selected: usize,
    /// PRs selection refused.
    pub skipped: usize,
    /// Candidates whose key sessions were dispatched.
    pub ran: usize,
    /// Key markers posted.
    pub posted: usize,
    /// PRs not selected because their file list, a candidate file's head
    /// content or their comment history was unreadable.
    pub unreadable: usize,
    /// Keys not posted because something failed: one fixed class each
    /// ([`WithheldClass`]).
    pub withheld: usize,
    /// Keys not posted because a trusted marker for the key was already at
    /// the head when the lane re-read (#16859): before the dispatch, so no
    /// session ran, or right before the post, after the session ran. Either
    /// way the review would have been a duplicate mint.
    pub superseded: usize,
    /// Missing keys not dispatched because they reached the attempt cap.
    pub capped: usize,
    /// Missing keys not dispatched because of a backoff.
    pub deferred: usize,
    /// Open PRs answered from memory with no forge read (#15864).
    pub settled: usize,
    /// Open PRs with at least one forge read (#15864).
    pub read: usize,
    /// One count per outcome, first for EE and then for market: `posted`,
    /// then each withheld class, then `superseded`.
    key_counts: [[usize; CLASSES_PER_KEY]; 2],
}

/// [`KeyPost::Superseded`]'s column among a key's counts: after `posted`
/// (column 0) and each withheld class ([`WithheldClass`]'s discriminant),
/// the last of which must stay last: this is one past it.
const SUPERSEDED_COLUMN: usize = 1 + WithheldClass::NoVerdict as usize;
const CLASSES_PER_KEY: usize = SUPERSEDED_COLUMN + 1;

impl TickOutcome {
    fn bare(reason: &'static str) -> Self {
        Self {
            reason,
            selected: 0,
            skipped: 0,
            ran: 0,
            posted: 0,
            unreadable: 0,
            withheld: 0,
            superseded: 0,
            capped: 0,
            deferred: 0,
            settled: 0,
            read: 0,
            key_counts: Default::default(),
        }
    }

    /// Summarize a [`run_lane_stats_with`] pass, holds included: a held
    /// candidate's pre-dispatch outcomes count like a dispatched key's.
    #[must_use]
    pub fn from_pass(pass: &LanePass) -> Self {
        let mut o = Self::from_keys(
            pass.results
                .iter()
                .flat_map(|(_, keys)| keys.iter())
                .chain(pass.held_keys.iter()),
            pass.refused,
            pass.unreadable,
        )
        .ran_over(&pass.results);
        o.selected += pass.held;
        o.capped = pass.capped;
        o.deferred = pass.deferred;
        o.settled = pass.settled;
        o.read = pass.read;
        if o.reason == "nothing_to_do" && pass.held > 0 {
            o.reason = "held";
        }
        o
    }

    /// Summarize a [`run_lane_counted`] result.
    #[must_use]
    pub fn from_run(results: &[(u64, Vec<(Key, KeyPost)>)], skipped: usize) -> Self {
        Self::from_run_stats(results, skipped, 0)
    }

    /// [`TickOutcome::from_run`] with the unreadable-PR count.
    #[must_use]
    pub fn from_run_stats(
        results: &[(u64, Vec<(Key, KeyPost)>)],
        skipped: usize,
        unreadable: usize,
    ) -> Self {
        Self::from_keys(results.iter().flat_map(|(_, keys)| keys.iter()), skipped, unreadable)
            .ran_over(results)
    }

    /// `results` as the candidates the pass dispatched: each one selected
    /// and ran, and the tick's reason `ran` when there is one.
    fn ran_over(mut self, results: &[(u64, Vec<(Key, KeyPost)>)]) -> Self {
        self.selected = results.len();
        self.ran = results.len();
        if !results.is_empty() {
            self.reason = "ran";
        }
        self
    }

    /// Summarize one pass's key outcomes `keys` with `skipped` and
    /// `unreadable` as [`Self::from_run_stats`] takes them: every per-key
    /// count, and a reason for a pass that dispatched nothing.
    fn from_keys<'a>(
        keys: impl Iterator<Item = &'a (Key, KeyPost)>,
        skipped: usize,
        unreadable: usize,
    ) -> Self {
        let mut key_counts = [[0; CLASSES_PER_KEY]; 2];
        for (key, post) in keys {
            let key_index = match key {
                Key::Ee => 0,
                Key::Market => 1,
            };
            let class_index = match post {
                KeyPost::Posted => 0,
                KeyPost::Withheld(class, _) => *class as usize,
                KeyPost::AppPostFailed(_) => WithheldClass::PostFailed as usize,
                KeyPost::Superseded(_) => SUPERSEDED_COLUMN,
            };
            key_counts[key_index][class_index] += 1;
        }
        let posted = key_counts.iter().map(|counts| counts[0]).sum();
        let superseded = key_counts
            .iter()
            .map(|counts| counts[SUPERSEDED_COLUMN])
            .sum();
        let withheld = key_counts.iter().flatten().sum::<usize>() - posted - superseded;
        Self {
            reason: if unreadable > 0 {
                "degraded"
            } else {
                "nothing_to_do"
            },
            selected: 0,
            skipped,
            ran: 0,
            posted,
            unreadable,
            withheld,
            superseded,
            capped: 0,
            deferred: 0,
            settled: 0,
            read: 0,
            key_counts,
        }
    }
}

/// Log the tick and emit its span (when spans are exported on this host).
fn record_tick(root: &std::path::Path, source: &str, o: &TickOutcome) {
    #[cfg(test)]
    super::fleet_pass::tests::note_ratification(root);
    log::info!(
        "ratification_lane: tick root={} source={source} reason={} selected={} skipped={} ran={} posted={} unreadable={} withheld={} superseded={} capped={} deferred={} settled={} read={}",
        root.display(),
        o.reason,
        o.selected,
        o.skipped,
        o.ran,
        o.posted,
        o.unreadable,
        o.withheld,
        o.superseded,
        o.capped,
        o.deferred,
        o.settled,
        o.read
    );
    if crate::observability::ops::spans_exported() {
        crate::observability::ops::emit_span(tick_span(root, source, o, chrono::Utc::now()));
    }
}

/// Emit one key's outcome span (when spans are exported on this host), with
/// what that key's rubric check found when a session was dispatched for it,
/// and — for an outcome of the posting step — the form the review was
/// posted in (#17858).
fn record_key(
    repo: &str,
    pr: u64,
    head_sha: &str,
    key: Key,
    outcome: &str,
    rubric: Option<&super::ratification_dispatch::RubricFound>,
    posting: Option<(MarkerForm, &KeyPost)>,
) {
    if crate::observability::ops::spans_exported() {
        let mut span = key_span(
            repo,
            pr,
            head_sha,
            key,
            outcome,
            rubric,
            posting.map(|(form, _)| form),
            chrono::Utc::now(),
        );
        if let Some((_, KeyPost::AppPostFailed(failure))) = posting {
            span.attributes
                .insert(KEY_REASON.into(), failure.to_string());
        }
        crate::observability::ops::emit_span(span);
    }
}

/// Emit one `ratification_lane.post_failed` span for a failed post the pass
/// just counted (when spans are exported on this host), in the form the
/// post was made in (#17858).
fn record_post_failed(repo: &str, pr: u64, head_sha: &str, key: Key, form: MarkerForm) {
    if crate::observability::ops::spans_exported() {
        crate::observability::ops::emit_span(post_failed_span(
            repo,
            pr,
            head_sha,
            key,
            form,
            chrono::Utc::now(),
        ));
    }
}

/// Span attribute keys on `ratification_lane.tick`. They must be namespaced
/// and registered in `bounded_attributes()`; bare keys are dropped at export.
pub const KEY_REASON: &str = "loom.ratification.reason";
pub const KEY_SOURCE: &str = "loom.ratification.source";
pub const KEY_SELECTED: &str = "loom.ratification.selected";
pub const KEY_SKIPPED: &str = "loom.ratification.skipped";
pub const KEY_RAN: &str = "loom.ratification.ran";
pub const KEY_POSTED: &str = "loom.ratification.posted";
pub const KEY_UNREADABLE: &str = "loom.ratification.unreadable";
pub const KEY_WITHHELD: &str = "loom.ratification.withheld";
/// Keys whose review was not posted because the key was already marked at
/// the head when the lane re-read (#16859).
pub const KEY_SUPERSEDED: &str = "loom.ratification.superseded";
/// Missing keys the attempt cap kept from dispatch this tick (#15315).
pub const KEY_CAPPED: &str = "loom.ratification.capped";
/// Missing keys a backoff kept from dispatch this tick (#15315).
pub const KEY_DEFERRED: &str = "loom.ratification.deferred";
/// Open PRs answered from memory with no forge read this tick (#15864).
pub const KEY_SETTLED: &str = "loom.ratification.settled";
/// Open PRs with at least one forge read this tick (#15864).
pub const KEY_READ: &str = "loom.ratification.read";
const KEY_COUNT_START: usize = 13;
pub const KEYS: [&str; KEY_COUNT_START + 2 * CLASSES_PER_KEY] = [
    KEY_REASON,
    KEY_SOURCE,
    KEY_SELECTED,
    KEY_SKIPPED,
    KEY_RAN,
    KEY_POSTED,
    KEY_UNREADABLE,
    KEY_WITHHELD,
    KEY_SUPERSEDED,
    KEY_CAPPED,
    KEY_DEFERRED,
    KEY_SETTLED,
    KEY_READ,
    "loom.ratification.ee.posted",
    "loom.ratification.ee.pre_launch_failed",
    "loom.ratification.ee.invocation_failed",
    "loom.ratification.ee.output_missing",
    "loom.ratification.ee.verdict_invalid",
    "loom.ratification.ee.verdict_placeholder",
    "loom.ratification.ee.post_failed",
    "loom.ratification.ee.read_shed",
    "loom.ratification.ee.verdict_too_long",
    "loom.ratification.ee.no_verdict",
    "loom.ratification.ee.superseded",
    "loom.ratification.market.posted",
    "loom.ratification.market.pre_launch_failed",
    "loom.ratification.market.invocation_failed",
    "loom.ratification.market.output_missing",
    "loom.ratification.market.verdict_invalid",
    "loom.ratification.market.verdict_placeholder",
    "loom.ratification.market.post_failed",
    "loom.ratification.market.read_shed",
    "loom.ratification.market.verdict_too_long",
    "loom.ratification.market.no_verdict",
    "loom.ratification.market.superseded",
];

/// The `ratification_lane.tick` span: an instant, its own root.
#[must_use]
pub fn tick_span(
    root: &std::path::Path,
    source: &str,
    o: &TickOutcome,
    at: chrono::DateTime<chrono::Utc>,
) -> crate::telemetry::trace::SpanRecord {
    use crate::telemetry::trace::{
        instant, SpanName, SpanRecord, SpanStatus, TraceAttributes, TraceContext,
    };
    let name = SpanName::RatificationLaneTick;
    let root_s = root.display().to_string();
    let context = TraceContext::derived(name.as_str(), &[&root_s, source, &instant(at)]);
    let mut attributes = TraceAttributes::new();
    let mut put = |k: &str, v: String| {
        attributes.insert(k.to_string(), v);
    };
    put(KEY_REASON, o.reason.to_string());
    put(KEY_SOURCE, source.to_string());
    put(KEY_SELECTED, o.selected.to_string());
    put(KEY_SKIPPED, o.skipped.to_string());
    put(KEY_RAN, o.ran.to_string());
    put(KEY_POSTED, o.posted.to_string());
    put(KEY_UNREADABLE, o.unreadable.to_string());
    put(KEY_WITHHELD, o.withheld.to_string());
    put(KEY_SUPERSEDED, o.superseded.to_string());
    put(KEY_CAPPED, o.capped.to_string());
    put(KEY_DEFERRED, o.deferred.to_string());
    put(KEY_SETTLED, o.settled.to_string());
    put(KEY_READ, o.read.to_string());
    for (key, count) in KEYS[KEY_COUNT_START..]
        .iter()
        .zip(o.key_counts.iter().flatten())
    {
        put(key, count.to_string());
    }
    crate::telemetry::trace::provenance::stamp(&mut attributes);
    SpanRecord {
        context,
        parent_span_id: None,
        name,
        started_at: at,
        ended_at: at,
        status: SpanStatus::Ok,
        attributes,
        events: Vec::new(),
        links: Vec::new(),
    }
}

/// Which key a `ratification_lane.key` span is about (`ee` / `market`).
/// The span's repo, PR and head ride the generic `loom.repo`,
/// `loom.pr_number` and `loom.head_sha`.
pub const KEY_REVIEW_KEY: &str = "loom.ratification.key";
/// What the lane did for that key ([`KeyPost::wire`], or
/// [`OUTCOME_CAPPED`] / [`OUTCOME_DEFERRED`] / [`OUTCOME_STALE`] for a key
/// not dispatched).
pub const KEY_OUTCOME: &str = "loom.ratification.outcome";
/// What the key's rubric check found before its session (#17448, #17499):
/// `mismatch` | `match` | `absent` | `failed`
/// ([`super::ratification_dispatch::RubricFound::wire`]). On the span for a
/// key the pass dispatched only; a `Failed` reason never reaches it.
pub const KEY_RUBRIC: &str = "loom.ratification.rubric";
/// The stale rubric's blob SHA in the repo under review, on a `mismatch`.
pub const KEY_RUBRIC_TARGET_BLOB: &str = "loom.ratification.rubric.target_blob";
/// The pinned central rubric's blob SHA it was compared with, on a `mismatch`.
pub const KEY_RUBRIC_CENTRAL_BLOB: &str = "loom.ratification.rubric.central_blob";
/// The form a key's review was posted in (#17858): `comment` | `review`
/// ([`MarkerForm::wire`]). On the span for an outcome of the posting step
/// only — `posted` and a withheld class — so a fleet posting as Apps can
/// read which form each key went out in, and which form a failed post was.
pub const KEY_FORM: &str = "loom.ratification.form";
/// The per-key span's own attribute keys, registered in
/// `bounded_attributes()`; bare keys are dropped at export. The first two
/// and `form` are on `ratification_lane.key` and on
/// `ratification_lane.post_failed` ([`post_failed_span`]); the three rubric
/// keys are on `ratification_lane.key` alone, for a dispatched key.
pub const KEY_SPAN_KEYS: [&str; 6] = [
    KEY_REVIEW_KEY,
    KEY_OUTCOME,
    KEY_FORM,
    KEY_RUBRIC,
    KEY_RUBRIC_TARGET_BLOB,
    KEY_RUBRIC_CENTRAL_BLOB,
];
/// The selection decision on a `ratification_lane.select` span (#17492): a
/// [`Decision::token`].
pub const KEY_DECISION: &str = "loom.ratification.decision";
/// What qualifies it on that span: a [`Decision::reason`], absent when
/// nothing does.
pub const KEY_DECISION_REASON: &str = "loom.ratification.decision_reason";
/// The selection span's own attribute keys, on `ratification_lane.select`.
/// They must be namespaced and registered in `bounded_attributes()`; bare
/// keys are dropped at export.
pub const DECISION_SPAN_KEYS: [&str; 2] = [KEY_DECISION, KEY_DECISION_REASON];
/// The per-key outcome of a missing key the attempt cap kept from dispatch.
pub const OUTCOME_CAPPED: &str = "capped";
/// The per-key outcome of a missing key a backoff kept from dispatch.
pub const OUTCOME_DEFERRED: &str = "deferred";
/// The per-key outcome of a kept review (#17855) the pass did not post
/// because the PR is at another head: dropped, and the key has no tick
/// column — nothing was dispatched, withheld or posted for it.
pub const OUTCOME_STALE: &str = "stale";

/// The `ratification_lane.key` span (#16859): what one lane pass did for
/// one key of one PR at one head — an instant, its own root, keyed by repo,
/// PR, head, key, outcome and the instant (`trace-identity.md`). It carries
/// what the tick's counts cannot say: which PR, at which head, was minted,
/// superseded, capped or withheld for which key. Review text and the
/// withheld reason stay off the span; the host is the resource attributes
/// the ops sink stamps on every envelope.
///
/// For a key the pass dispatched, `rubric` is what its rubric check found
/// before the session (#17499): the class always, and on a `mismatch` the
/// two blob SHAs. A key not dispatched, or one whose pinned instructions
/// failed closed before the check, passes `None` and carries no rubric
/// attribute — no class is invented for it. `form` is the form the key's
/// review was posted in (#17858), on an outcome of the posting step only;
/// `None` carries no form attribute. Neither enters the derived ids.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn key_span(
    repo: &str,
    pr: u64,
    head_sha: &str,
    key: Key,
    outcome: &str,
    rubric: Option<&super::ratification_dispatch::RubricFound>,
    form: Option<MarkerForm>,
    at: chrono::DateTime<chrono::Utc>,
) -> crate::telemetry::trace::SpanRecord {
    lane_span(
        crate::telemetry::trace::SpanName::RatificationLaneKey,
        repo,
        pr,
        head_sha,
        key,
        outcome,
        rubric,
        form,
        at,
    )
}

/// The `ratification_lane.post_failed` span (#15329): one per failed post
/// the [attempt bound](super::ratification_attempts) counts, so the
/// operator's `count` ruling can be read against its own frequency. The tick
/// span's `loom.ratification.<key>.post_failed` says how many posts a tick
/// lost; this says which repo, PR, head and key each one was, under its own
/// queryable name — one span per failure, so two keys failing in one tick
/// are two. It is emitted only where the lane records the attempt: a
/// posted key, any other withheld class, a capped or deferred key and a
/// reloaded ledger entry emit none. Its payload is the identifiers, the
/// failure class (`loom.ratification.outcome` is `post_failed`) and the
/// form the post was made in (#17858), keyed like [`key_span`] and always
/// its own root. It carries no rubric attribute: the key span emitted
/// beside it in the same pass carries that key's class.
#[must_use]
pub fn post_failed_span(
    repo: &str,
    pr: u64,
    head_sha: &str,
    key: Key,
    form: MarkerForm,
    at: chrono::DateTime<chrono::Utc>,
) -> crate::telemetry::trace::SpanRecord {
    lane_span(
        crate::telemetry::trace::SpanName::RatificationLanePostFailed,
        repo,
        pr,
        head_sha,
        key,
        WithheldClass::PostFailed.wire(),
        None,
        Some(form),
        at,
    )
}

/// The `ratification_lane.select` span (#17492): what one pass's selection
/// decided for one open PR at one head — an instant, its own root, keyed by
/// repo, PR, head, the decision, its reason and the instant
/// (`trace-identity.md`). It is the record the tick's counts and the key
/// spans could not give: which PR a pass looked at and why it was passed
/// over — the detector found no ratification declaration, both keys are
/// marked, a read failed, or the lane's own session built the PR — or why it
/// is eligible with keys missing. Closed tokens only: never a file path, a
/// read failure's text, a session id or a comment body. The host is the
/// resource attributes the ops sink stamps on every envelope.
#[must_use]
pub fn decision_span(
    repo: &str,
    decision: &Decision,
    at: chrono::DateTime<chrono::Utc>,
) -> crate::telemetry::trace::SpanRecord {
    let reason = decision.reason().unwrap_or("");
    let mut span = pr_span(
        crate::telemetry::trace::SpanName::RatificationLaneSelect,
        repo,
        decision.pr,
        &decision.head_sha,
        &[decision.token(), reason],
        at,
    );
    span.attributes
        .insert(KEY_DECISION.into(), decision.token().to_string());
    if let Some(reason) = decision.reason() {
        span.attributes
            .insert(KEY_DECISION_REASON.into(), reason.to_string());
    }
    span
}

/// The construction behind [`lane_span`] and [`decision_span`]: an instant,
/// its own root, named `name`, carrying the repo, PR and head and keyed by
/// them, `key` and the instant.
fn pr_span(
    name: crate::telemetry::trace::SpanName,
    repo: &str,
    pr: u64,
    head_sha: &str,
    key: &[&str],
    at: chrono::DateTime<chrono::Utc>,
) -> crate::telemetry::trace::SpanRecord {
    use crate::telemetry::trace::{instant, SpanRecord, SpanStatus, TraceAttributes, TraceContext};
    let pr = pr.to_string();
    let head_sha = head_sha.to_ascii_lowercase();
    let mut parts = vec![repo, pr.as_str(), head_sha.as_str()];
    parts.extend_from_slice(key);
    let instant = instant(at);
    parts.push(instant.as_str());
    let context = TraceContext::derived(name.as_str(), &parts);
    let mut attributes = TraceAttributes::new();
    attributes.insert("loom.repo".into(), repo.to_string());
    attributes.insert("loom.pr_number".into(), pr);
    attributes.insert("loom.head_sha".into(), head_sha);
    crate::telemetry::trace::provenance::stamp(&mut attributes);
    SpanRecord {
        context,
        parent_span_id: None,
        name,
        started_at: at,
        ended_at: at,
        status: SpanStatus::Ok,
        attributes,
        events: Vec::new(),
        links: Vec::new(),
    }
}

/// The construction behind [`key_span`] and [`post_failed_span`]: an
/// instant, its own root, named `name` and keyed by repo, PR, head, key,
/// outcome and the instant. A `rubric` adds its attributes, not its identity;
/// so does a `form`.
#[allow(clippy::too_many_arguments)]
fn lane_span(
    name: crate::telemetry::trace::SpanName,
    repo: &str,
    pr: u64,
    head_sha: &str,
    key: Key,
    outcome: &str,
    rubric: Option<&super::ratification_dispatch::RubricFound>,
    form: Option<MarkerForm>,
    at: chrono::DateTime<chrono::Utc>,
) -> crate::telemetry::trace::SpanRecord {
    let mut span = pr_span(name, repo, pr, head_sha, &[key.wire(), outcome], at);
    span.attributes
        .insert(KEY_REVIEW_KEY.into(), key.wire().to_string());
    span.attributes
        .insert(KEY_OUTCOME.into(), outcome.to_string());
    if let Some(form) = form {
        span.attributes
            .insert(KEY_FORM.into(), form.wire().to_string());
    }
    if let Some(found) = rubric {
        use super::ratification_dispatch::RubricFound;
        span.attributes
            .insert(KEY_RUBRIC.into(), found.wire().to_string());
        if let RubricFound::Mismatch {
            target_blob,
            central_blob,
        } = found
        {
            span.attributes
                .insert(KEY_RUBRIC_TARGET_BLOB.into(), target_blob.clone());
            span.attributes
                .insert(KEY_RUBRIC_CENTRAL_BLOB.into(), central_blob.clone());
        }
    }
    span
}

/// Emit one `ratification_lane.select` span per PR selection decided, when
/// spans are exported on this host: on a change or at a refresh
/// ([`ratification_attempts::DECISION_REFRESH_HOURS`]), never one per PR
/// per tick — an unchanged open PR's decision is the same on every tick it
/// is answered from memory (#17492).
fn record_decisions(repo: &str, decisions: &[Decision], state: &LaneState<'_>) {
    if !crate::observability::ops::spans_exported() {
        return;
    }
    let now = (state.clock)();
    for decision in decisions {
        let token = format!("{}:{}", decision.token(), decision.reason().unwrap_or(""));
        if ratification_attempts::lock(state.memory).record_decision(
            repo,
            decision.pr,
            &decision.head_sha,
            &token,
            now,
        ) {
            crate::observability::ops::emit_span(decision_span(repo, decision, now));
        }
    }
}

/// The real forge for [`PrSource`]: `gh api` against `nwo`, trusting only
/// comments `policy` believes.
pub struct GhPrSource<'a> {
    pub root: &'a std::path::Path,
    pub nwo: &'a str,
    pub policy: &'a crate::comment_trust::TrustPolicy,
    /// The class the source's conditional reads (the listing, the changed
    /// files, the comments) are routed under (W4-C, #15928):
    /// [`ReadClass::Gate`] by default, for the `ratification-lane status`
    /// report an operator's verdict rests on; [`ReadClass::Hygiene`] for the
    /// background lane ([`Self::with_read_class`]), so the router sheds them
    /// at its headroom reserve before the last of a reader's budget is
    /// spent. A shed read is an unread one: the pass selects nothing, settles
    /// nothing from it and tries again next tick.
    read_class: ReadClass,
    /// The reads left to the caller's tick: each listing page spends one.
    page_budget: Option<&'a std::cell::Cell<usize>>,
    revision: Option<String>,
    /// `(pr, path)` -> why the head content could not be read, this pass.
    failures: std::cell::RefCell<std::collections::HashMap<(u64, String), String>>,
}

impl<'a> GhPrSource<'a> {
    /// A source whose reads route as [`ReadClass::Gate`]: what
    /// `ratification-lane status` uses.
    #[must_use]
    pub fn new(
        root: &'a std::path::Path,
        nwo: &'a str,
        policy: &'a crate::comment_trust::TrustPolicy,
    ) -> Self {
        Self {
            root,
            nwo,
            policy,
            read_class: ReadClass::Gate,
            page_budget: None,
            revision: None,
            failures: std::cell::RefCell::default(),
        }
    }

    /// The same source with its conditional reads routed as `class`. The
    /// background lane passes [`ReadClass::Hygiene`] (#15928); every caller
    /// that reports a PR's state to an operator leaves the default.
    #[must_use]
    pub fn with_read_class(mut self, class: ReadClass) -> Self {
        self.read_class = class;
        self
    }

    /// The same source with every review listing page charged to `budget`.
    /// A walk the budget cannot finish is unread, never a shorter history.
    #[must_use]
    pub fn with_page_budget(mut self, budget: &'a std::cell::Cell<usize>) -> Self {
        self.page_budget = Some(budget);
        self
    }

    /// The same source for a PR whose listing row is at `revision`: a
    /// budgeted walk begun at another revision starts over.
    #[must_use]
    pub fn with_revision(mut self, revision: Option<String>) -> Self {
        self.revision = revision;
        self
    }

    /// The class this source's conditional reads are routed under.
    #[must_use]
    pub fn read_class(&self) -> ReadClass {
        self.read_class
    }

    /// The PR's issue-comment pages from the shared conditional reader
    /// (#15877): each page an ETag'd `comment.list` read, so an unchanged
    /// history answers `304`, and the rows exactly as the forge returned them
    /// — record validation and the trust filter run on every row the same
    /// way, cached or fresh. With the reason it could not be read.
    fn comments(&self, pr: u64) -> Result<Vec<Value>, String> {
        let gh = std::path::PathBuf::from(crate::gh_invocation::gh_bin());
        crate::forge_pull_listing::pull_comments_cached_deferrable(
            "ratification.pr_comments",
            &gh,
            Some(self.root),
            Some(self.nwo),
            pr_number(pr)?,
            self.read_class,
        )
        .map_err(|why| format!("comments could not be read: {why:#}"))
    }

    /// The PR's formal review history as one JSON array, booked as
    /// `ratification.pr_reviews` (`review.list-formal`): `endpoint` is the
    /// reviews listing without its query, read one page at a time, each page
    /// its own `gh api --include` read (#17244), so the facade books it with
    /// the HTTP status and rate-limit headers of that page's status block.
    ///
    /// One status block per execution, on purpose. `gh api --include
    /// --paginate` prints every page's status block into the same stdout as
    /// the bodies, and no boundary in that stream is independent of what the
    /// forge returned — the reason `gh_invocation::paged` walks the pages
    /// itself. A single-page execution opens with exactly one block, ended by
    /// the first blank line.
    ///
    /// A page is followed while its `Link` header names a `rel="next"` page
    /// or it is a full page (a proxy may drop the header); a walk that would
    /// fill [`REVIEW_MAX_PAGES`] or outlive `gh_call::GH_TIMEOUT` — the
    /// deadline the one `--paginate` process used to have — is an error,
    /// never a shorter history. Any failed or unparseable page is an `Err`
    /// with the bounded `gh` failure detail.
    fn get_detailed(&self, endpoint: &str) -> Result<Value, String> {
        self.listing_pages(
            endpoint,
            std::time::Instant::now() + crate::claim_reconciliation::gh_call::GH_TIMEOUT,
        )
    }

    /// [`Self::get_detailed`]'s walk, every page read before `deadline`.
    fn listing_pages(&self, endpoint: &str, deadline: std::time::Instant) -> Result<Value, String> {
        use crate::claim_reconciliation::gh_call;
        let gh = std::path::PathBuf::from(crate::gh_invocation::gh_bin());
        // A budgeted walk resumes where an earlier tick left it, so a history
        // longer than one tick's budget is still read to its end. Until then
        // it is an error, like any other incomplete one.
        let key = (self.root.to_path_buf(), endpoint.to_string());
        let mut walk = self
            .page_budget
            .and_then(|_| {
                let mut walks = partial_walks();
                walks.retain(|_, walk| walk.started.elapsed() < PARTIAL_WALK_TTL);
                walks.remove(&key)
            })
            .filter(|walk| walk.revision == self.revision)
            .unwrap_or_else(|| PartialWalk {
                revision: self.revision.clone(),
                started: std::time::Instant::now(),
                pages: 0,
                rows: Vec::new(),
            });
        for page in walk.pages + 1..=REVIEW_MAX_PAGES {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Err(format!(
                    "listing read outlived its {}s deadline",
                    gh_call::GH_TIMEOUT.as_secs()
                ));
            }
            if let Some(budget) = self.page_budget {
                let spare = budget.get().checked_sub(1);
                let Some(spare) = spare else {
                    if walk.pages > 0 {
                        partial_walks().insert(key, walk);
                    }
                    return Err("listing deferred: this tick's read budget is spent".into());
                };
                budget.set(spare);
            }
            let url = format!("{endpoint}?per_page={REVIEW_PER_PAGE}&page={page}");
            let inv = gh_call::read_within("ratification.pr_reviews", &gh, self.root, left)
                .read_class(self.read_class)
                .args(["api", "--include", &url]);
            // One debit, one request: a reader's refusal is retried by a
            // later unit of the budget, not inside this one.
            let inv = if self.page_budget.is_some() {
                inv.single_attempt()
            } else {
                inv
            };
            let response = included_response(inv.run())?;
            let batch: Vec<Value> = serde_json::from_str(&response.body)
                .map_err(|_| "listing did not parse".to_string())?;
            let more = response.next_page || batch.len() >= REVIEW_PER_PAGE;
            walk.rows.extend(batch);
            walk.pages = page;
            if !more {
                return Ok(Value::Array(walk.rows));
            }
        }
        Err(format!(
            "listing fills all {REVIEW_MAX_PAGES} pages; the history may be incomplete"
        ))
    }

    fn raw(&self, path: &str, git_ref: &str) -> Result<String, String> {
        let endpoint = format!("repos/{}/contents/{path}?ref={git_ref}", self.nwo);
        super::ratification_dispatch::read_raw(self.root, self.read_class, &endpoint)
    }
}

/// The pages of one review history read so far.
struct PartialWalk {
    revision: Option<String>,
    started: std::time::Instant,
    pages: usize,
    rows: Vec<Value>,
}

/// How old a resumed walk's first page may be. A dismissal changes a row
/// already read, so an older walk (or one from another PR revision) starts
/// over, and a durable decision re-reads the history whole.
const PARTIAL_WALK_TTL: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Unfinished budgeted walks, by workspace and listing.
fn partial_walks() -> std::sync::MutexGuard<
    'static,
    std::collections::HashMap<(std::path::PathBuf, String), PartialWalk>,
> {
    static WALKS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<(std::path::PathBuf, String), PartialWalk>>,
    > = std::sync::OnceLock::new();
    WALKS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A PR number as the shared per-PR readers take it. GitHub's numbers are
/// 32-bit; a wider one is not a PR this forge can name.
fn pr_number(pr: u64) -> Result<u32, String> {
    u32::try_from(pr).map_err(|_| format!("PR number {pr} is out of range"))
}

/// Reviews on a page of the formal review history: GitHub's REST maximum.
const REVIEW_PER_PAGE: usize = crate::forge_pull_listing::PER_PAGE;

/// The page budget of a PR's formal review history, the same 30 pages of 100
/// the shared changed-file and comment walkers allow. A history that fills
/// every page cannot be told from a `Link` loop, so it is an error: an
/// incomplete history must never read as a complete one.
const REVIEW_MAX_PAGES: usize = 30;

/// Why a `gh api --include` that exited 0 is still no answer: its output did
/// not open with a `2xx` status block, so there is no body to hand a caller.
const NO_2XX_STATUS_BLOCK: &str = "exit 0 with no 2xx HTTP status block";

/// The response of one `gh api --include` read (#17244). The facade reads a
/// call's HTTP status and rate-limit headers only from the status block that
/// flag prints, and `telemetry-query github-spend` books an `ok` row with no
/// status as `unmeasured`; so the read is sent with `--include`, and the
/// block is split off here with the shared parser — the caller gets the
/// body alone. A run that did not exit 0 is its bounded `gh` failure detail;
/// a zero exit with no `2xx` block to split is an error, never a body.
fn included_response(
    out: crate::cmd_out::CmdOutcome,
) -> Result<crate::forge_listing::HttpResponse, String> {
    match out {
        crate::cmd_out::CmdOutcome::Ran(output) if output.status.success() => {
            crate::forge_listing::parse_http_response(&String::from_utf8_lossy(&output.stdout))
                .filter(|response| (200..=299).contains(&response.status))
                .ok_or_else(|| NO_2XX_STATUS_BLOCK.to_string())
        }
        other => Err(super::ratification_dispatch::gh_failure_detail(&other)),
    }
}

/// Page budget of the open-PR listing: 10 x 100 open PRs, the budget the
/// other open-PR readers use. A repo with more is an error from the shared
/// listing, never a truncated list, and selects nothing.
const LISTING_MAX_PAGES: usize = 10;

/// `nwo`'s open PRs from the shared conditional listing (#15864): each page
/// is an ETag read, so an unchanged page answers `304`, and the calls are
/// accounted as `ratification.pr_list`. An unreadable or incomplete list is
/// empty (logged once per reason); the pass then selects and forgets nothing.
/// The listing routes as `class`: the lane's [`ReadClass::Hygiene`] read is
/// shed at the headroom reserve (#15928), and a shed is one more unreadable
/// listing.
fn list_open(
    gh: &std::path::Path,
    root: &std::path::Path,
    nwo: &str,
    class: ReadClass,
) -> Vec<OpenPr> {
    match crate::forge_pull_listing::list_open_pulls_cached_deferrable(
        "ratification.pr_list",
        gh,
        Some(root),
        Some(nwo),
        LISTING_MAX_PAGES,
        class,
    ) {
        Ok(pulls) => open_prs_from(pulls),
        Err(why) => {
            let why = format!("{why:#}");
            if warn_once(0, nwo, "listing-unreadable", &why) {
                log::warn!(
                    "ratification_lane: open PRs of {nwo} not listed; nothing selected: {why}"
                );
            }
            Vec::new()
        }
    }
}

/// The shared listing's rows as the lane reads them. A row without a
/// head cannot be reviewed at a head and is left out. A row
/// without a base is kept, as `base_ref: None`: its head is known, so the
/// PR still gets its review — only never from memory (#15877).
fn open_prs_from(pulls: Vec<crate::forge_pull_listing::RestPull>) -> Vec<OpenPr> {
    pulls
        .into_iter()
        .filter_map(|p| {
            Some(OpenPr {
                number: u64::from(p.number),
                author: p.author,
                head_sha: p.head_sha.filter(|h| !h.is_empty())?,
                base_ref: p.base_ref.filter(|b| !b.is_empty()),
                updated_at: p.updated_at.filter(|u| !u.trim().is_empty()),
            })
        })
        .collect()
}

/// The `pulls/{n}/files` records as the hold reads them, without head
/// content. The reader has already refused a record without its `filename`
/// or `status` (#15864): the file it stands for might be the one that
/// declares ratification-by-merge, so such a page is unread, not skipped.
fn changed_files(records: Vec<crate::forge_pull_listing::FileRecord>) -> Vec<ChangedFile> {
    records
        .into_iter()
        .map(|r| ChangedFile {
            filename: r.filename,
            previous_filename: r.previous_filename,
            status: r.status,
            head_content: None,
        })
        .collect()
}

impl PrSource for GhPrSource<'_> {
    fn live_head(&self, pr: u64) -> Result<String, String> {
        self.open_record(pr).map(|record| record.head_sha)
    }

    /// Every open PR ([`list_open`]); an unreadable list is "no candidates".
    fn open_prs(&self) -> Vec<OpenPr> {
        let gh = std::path::PathBuf::from(crate::gh_invocation::gh_bin());
        list_open(&gh, self.root, self.nwo, self.read_class)
    }

    /// Head content is read only for paths the hold would scan. The file
    /// list is the shared conditional reader (`ratification.pr_files`,
    /// #15877): each page an ETag'd `pr.diff-and-files` read that keeps
    /// every record's `status` and `previous_filename`, and a page that
    /// fails to read, does not parse or carries a record without a name or
    /// status is an `Err` (#15864), never an empty list. The read routes as
    /// the source's class: a shed is one such `Err` (#15928).
    fn files(&self, at: PrAt<'_>, hold: &ratification::Config) -> Result<Vec<ChangedFile>, String> {
        let gh = std::path::PathBuf::from(crate::gh_invocation::gh_bin());
        let records = crate::forge_pull_listing::pull_file_records_cached_deferrable(
            "ratification.pr_files",
            &gh,
            Some(self.root),
            Some(self.nwo),
            pr_number(at.pr)?,
            self.read_class,
        )
        .map_err(|why| format!("file list could not be read: {why:#}"))?;
        let mut files = changed_files(records);
        for file in &mut files {
            if file.status == "removed" || !ratification::is_candidate(file, hold) {
                continue;
            }
            match self.raw(&file.filename, at.head_sha) {
                Ok(text) => file.head_content = Some(text),
                Err(why) => {
                    self.failures
                        .borrow_mut()
                        .insert((at.pr, file.filename.clone()), why);
                }
            }
        }
        // GitHub serves pulls/{n}/files by PR number. Only the content was
        // pinned to a SHA. Check the list against the original revision before
        // either selection or the settled cache can use it.
        let live = self
            .open_record(at.pr)
            .map_err(|why| format!("could not verify the file list: {why}"))?;
        if !live.head_sha.eq_ignore_ascii_case(at.head_sha) {
            return Err(format!("PR head moved from {} to {}", at.head_sha, live.head_sha));
        }
        if let Some(base) = at
            .base_ref
            .filter(|base| live.base_ref.as_deref() != Some(*base))
        {
            return Err(format!("could not confirm the listed base {base} on the PR"));
        }
        Ok(files)
    }

    fn read_failure(&self, pr: u64, path: &str) -> Option<String> {
        self.failures.borrow().get(&(pr, path.to_string())).cloned()
    }

    fn trusted_comments(&self, pr: u64) -> Result<Vec<Comment>, String> {
        // Incomplete history cannot prove a marker is absent. Check every
        // record before filtering by trust, even on later pages.
        const MALFORMED: &str = "comments could not be read: malformed comment record";
        let mut comments = Vec::new();
        for row in &self.comments(pr)? {
            let body = row.get("body").and_then(Value::as_str).ok_or(MALFORMED)?;
            if row.get("user") == Some(&Value::Null) {
                // A deleted author is a readable record with no marker authority.
                continue;
            }
            let author = row
                .pointer("/user/login")
                .and_then(Value::as_str)
                .filter(|login| !login.trim().is_empty())
                .ok_or(MALFORMED)?;
            if self.policy.trusts_json(row) {
                let id = row.get("id").and_then(Value::as_u64).filter(|id| *id != 0);
                let operator = self.policy.is_operator_json(row);
                if operator && id.is_none() && super::ratification_request::parse(body).is_some() {
                    return Err(MALFORMED.to_owned());
                }
                comments.push(Comment {
                    id,
                    author: author.to_string(),
                    body: body.to_string(),
                    operator,
                });
            }
        }
        Ok(comments)
    }

    fn nwo(&self) -> Option<&str> {
        Some(self.nwo)
    }

    /// The PR's formal reviews as the App-review reader judges them
    /// (#17858): [`Self::pr_reviews`]'s checked listing, every row through
    /// [`Review::from_record`]. A row without what the gate judges on —
    /// the author's account id, the submission time, the body, the link —
    /// is an `Err`, like a malformed one there: an unreadable history can
    /// never prove a key complete. Read only under a config that counts App
    /// reviews ([`reviews_for`]), booked as `ratification.pr_reviews`.
    fn reviews(&self, pr: u64) -> Result<Vec<Review>, String> {
        Review::from_listing(&self.pr_reviews(pr)?)
            .ok_or_else(|| "reviews could not be read: malformed review record".to_string())
    }
}

// ---------------------------------------------------------------------------
// Read-only status report (#14834)
// ---------------------------------------------------------------------------

/// One **trusted** PR comment with the forge identity the report links by:
/// [`PrSource::trusted_comments`] discards id, creation time and link after
/// the trust filter; the status report needs them back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkerComment {
    /// The forge-assigned comment id — the tie-breaker between equal
    /// creation times (newer ids are newer comments).
    pub id: u64,
    /// The forge comment's creation time: the **only** ordering signal that
    /// counts. An edit, a date written inside the review, or a more
    /// favourable verdict never re-dates or re-ranks a comment (#14834).
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// `html_url`: the link the report prints.
    pub url: String,
    /// The author's login.
    pub author: String,
    pub body: String,
    /// Whether the trust policy judges the author an operator (#17493): the
    /// report reads the operator's key request off the same rule the lane does.
    pub operator: bool,
}

impl MarkerComment {
    /// From a REST issue-comment record. `None` when the body or an identity
    /// field the report needs (id, creation time, link) is missing or
    /// malformed; the caller treats that as an unreadable history, the same
    /// fail-closed contract as a malformed record in
    /// [`PrSource::trusted_comments`].
    #[must_use]
    pub fn from_record(row: &Value) -> Option<Self> {
        Some(MarkerComment {
            id: row
                .get("id")
                .and_then(Value::as_u64)
                .filter(|id| *id != 0)?,
            created_at: row
                .get("created_at")
                .and_then(Value::as_str)
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())?
                .with_timezone(&chrono::Utc),
            url: row.get("html_url").and_then(Value::as_str)?.to_string(),
            author: row
                .pointer("/user/login")
                .and_then(Value::as_str)?
                .to_string(),
            body: row.get("body").and_then(Value::as_str)?.to_string(),
            operator: false,
        })
    }
}

/// The two wire shapes a key marker appears in (#14834, #15870).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerFormat {
    /// The canonical `<!-- RATIFY-KEY: <k> verdict=… block=… sha=… reviewer=… date=… -->`
    /// line: what the lane posts and what a hand-run key-apply posts — the
    /// grammar every reader parses.
    RatifyKey,
    /// The lane's retired `<!-- ratify:key=<k> sha=<40-hex> -->` first line.
    /// Read-only: it completes its key but carries no verdict.
    Legacy,
}

impl MarkerFormat {
    /// The name the report prints beside a link.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            MarkerFormat::RatifyKey => "RATIFY-KEY",
            MarkerFormat::Legacy => "ratify:key, legacy",
        }
    }
}

/// One key marker found in a comment body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkerFound {
    pub key: Key,
    /// The full 40-hex head the marker names.
    pub sha: String,
    pub format: MarkerFormat,
    /// The `block=owner/repo#<n>` PR identity the marker carries, when it has
    /// one. A block naming another repo or PR disqualifies the marker for
    /// this PR.
    pub block: Option<String>,
    /// The `verdict=` token: this key's verdict as the reviewer wrote it in
    /// the marker, positive or negative. `None` for a legacy marker, which
    /// records that a review happened and not what it said.
    pub verdict: Option<String>,
    /// The `reviewer=` the marker names: the session or role run that
    /// applied the key, its provenance. `None` for a legacy marker.
    pub reviewer: Option<String>,
}

impl MarkerFound {
    pub(crate) fn on_pr(&self, block_id: &str) -> bool {
        // GitHub owner and repository names are case-insensitive. The PR
        // number still has to match the marker exactly.
        self.block
            .as_deref()
            .is_none_or(|block| block.eq_ignore_ascii_case(block_id))
    }
}

/// Every standalone key marker in `body` outside indented or fenced code
/// and block quotes (#14834).
///
/// A canonical marker must be the whole grammar of
/// `ratification/protocol.md` §1, in its field order — the shape
/// `infra/cloudflare/github-write/src/ratification.js` and
/// `scripts/ratify-key.sh release` in 2AMLogic/2am parse. That is deliberate:
/// a marker those readers treat as "no key posted" is no marker here either,
/// so the two never disagree about whether a key is in. A legacy marker
/// must carry a full 40-hex `sha`.
#[must_use]
pub fn scan_markers(body: &str) -> Vec<MarkerFound> {
    marker_lines(body)
        .into_iter()
        .map(|(_, marker)| marker)
        .collect()
}

/// The source line of each standalone marker, for readers that must retain
/// the other verdicts and control records in a trusted comment.
fn marker_lines(body: &str) -> Vec<(usize, MarkerFound)> {
    let legacy_re = Regex::new(r"^<!--\s*ratify:key=(ee|market)\s+sha=([0-9a-fA-F]{40})\s*-->$")
        .expect("static");
    let ratify_key_re = Regex::new(
        r"^<!--\s*RATIFY-KEY:\s*(ee|market)\s+verdict=(\S+)\s+block=(\S+)\s+sha=([0-9a-f]{40})\s+reviewer=(\S+)\s+date=(\S+)\s*-->$",
    )
    .expect("static");
    let mut out = Vec::new();
    let visible = blank_block_code(body);
    for (index, (line, visible_line)) in body.lines().zip(visible.lines()).enumerate() {
        let after_spaces = line.trim_start_matches(' ');
        // Match original standalone lines only. The mask cannot create one.
        if line != visible_line
            || line.len() - after_spaces.len() >= 4
            || after_spaces.starts_with('\t')
        {
            continue;
        }
        let t = line.trim();
        if let Some(cap) = legacy_re.captures(t) {
            out.push((
                index,
                MarkerFound {
                    key: wire_key(&cap[1]),
                    sha: cap[2].to_string(),
                    format: MarkerFormat::Legacy,
                    block: None,
                    verdict: None,
                    reviewer: None,
                },
            ));
        } else if let Some(cap) = ratify_key_re.captures(t) {
            out.push((
                index,
                MarkerFound {
                    key: wire_key(&cap[1]),
                    sha: cap[4].to_string(),
                    format: MarkerFormat::RatifyKey,
                    block: Some(cap[3].to_string()),
                    verdict: Some(cap[2].to_string()),
                    reviewer: Some(cap[5].to_string()),
                },
            ));
        }
    }
    out
}

fn is_full_sha(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `ee`/`market` from a marker capture.
fn wire_key(name: &str) -> Key {
    if name == "ee" {
        Key::Ee
    } else {
        Key::Market
    }
}

/// The marker in `body` that counts for `key` at `head_sha` on the PR
/// `block_id` (`owner/name#<pr>`) names — the one eligibility rule every
/// reader applies (#14834, #15870): the marker names the exact head (a full
/// 40-hex SHA, in either case), and its `block=` — which a canonical marker
/// always carries — names exactly this PR. A marker naming another head or
/// another PR is no marker for this PR. When one comment holds both shapes
/// for the key, the verdict-carrying one is the marker.
pub(crate) fn marker_for(
    body: &str,
    key: Key,
    head_sha: &str,
    block_id: &str,
) -> Option<MarkerFound> {
    let mut found = scan_markers(body)
        .into_iter()
        .filter(|m| m.key == key && m.sha.eq_ignore_ascii_case(head_sha) && m.on_pr(block_id));
    let first = found.next()?;
    Some(
        found
            .find(|m| m.format == MarkerFormat::RatifyKey)
            .unwrap_or(first),
    )
}

/// The link the report prints for one marker-carrying comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkerLink {
    pub comment_id: u64,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub url: String,
    pub format: MarkerFormat,
    /// Which form the marker was read from (#17858): a trusted comment, or
    /// a formal review by the key's App — whose `comment_id` is then the
    /// review's id, a separate id space from a comment's.
    pub form: MarkerForm,
    /// The marker's `verdict=` token, when it carries one.
    pub verdict: Option<String>,
    /// The marker's `reviewer=`, when it carries one.
    pub reviewer: Option<String>,
    /// The EE review's measured-failure classification. Market markers do
    /// not classify EE changes and always carry [`EeClassification::Unflagged`].
    pub ee_classification: EeClassification,
    /// Whether this is a market `not-applicable` whose full review, as the
    /// comments stand now, carries its row list (#17857). `false` for every
    /// other marker, and when a part is missing or cannot be verified.
    pub row_list: bool,
}

impl MarkerLink {
    fn of(comment: &MarkerComment, marker: &MarkerFound, comments: &[MarkerComment]) -> Self {
        Self::in_form(MarkerForm::Comment, comment, marker, comments)
    }

    /// [`Self::of`] for a marker read from `form`: the review text and its
    /// parts are judged by the same rules, wherever the marker stands.
    fn in_form(
        form: MarkerForm,
        comment: &MarkerComment,
        marker: &MarkerFound,
        comments: &[MarkerComment],
    ) -> Self {
        MarkerLink {
            comment_id: comment.id,
            created_at: comment.created_at,
            url: comment.url.clone(),
            format: marker.format,
            form,
            verdict: marker.verdict.clone(),
            reviewer: marker.reviewer.clone(),
            ee_classification: EeClassification::of(marker, comment, comments),
            row_list: has_row_list(marker, comment, comments),
        }
    }
}

/// What the effective EE marker establishes about a measured failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum EeClassification {
    Unflagged,
    RelaxAfterFail,
    /// Review text was truncated, or the multipart evidence cannot be verified.
    Unknown,
}

impl EeClassification {
    fn of(marker: &MarkerFound, comment: &MarkerComment, comments: &[MarkerComment]) -> Self {
        if marker.key != Key::Ee {
            return Self::Unflagged;
        }
        let body = &comment.body;
        if is_relax_after_fail(body) {
            return Self::RelaxAfterFail;
        }
        // Before #16143 the writer cut the review at 4000 characters.
        if body.lines().any(|line| {
            line.starts_with("[truncated: last ") && line.ends_with(" characters omitted]")
        }) {
            return Self::Unknown;
        }
        // Only the posting header can identify the parts, never an example
        // inside the review itself.
        let mut header = body.lines().take_while(|line| *line != "Verdict:");
        let Some(part) = header.find(|line| {
            line.starts_with(FIRST_REVIEW_PART)
                || *line == EE_NO_RELAXATION
                || line.starts_with(EE_REVIEW_SHA)
        }) else {
            return Self::Unflagged;
        };
        if !part.starts_with(FIRST_REVIEW_PART) || header.next() != Some(EE_NO_RELAXATION) {
            return Self::Unknown;
        }
        let Some(digest) = header
            .next()
            .and_then(|line| line.strip_prefix(EE_REVIEW_SHA))
        else {
            return Self::Unknown;
        };
        match verified_review(marker, comment, comments, part, digest) {
            Some(review) if is_relax_after_fail(&review) => Self::RelaxAfterFail,
            Some(_) => Self::Unflagged,
            None => Self::Unknown,
        }
    }
}

/// Whether a market `not-applicable` marker's review, read from the current
/// comments, still carries the row list its verdict requires
/// ([`check_not_applicable`]).
fn has_row_list(marker: &MarkerFound, comment: &MarkerComment, comments: &[MarkerComment]) -> bool {
    if marker.key != Key::Market || marker.verdict.as_deref() != Some(Key::NOT_APPLICABLE) {
        return false;
    }
    let body = review_comment_lf(&comment.body);
    let Some((header, rest)) = body.split_once(REVIEW_SEPARATOR) else {
        return false;
    };
    let mut header = header.lines();
    let review = match header.find(|line| line.starts_with(FIRST_REVIEW_PART)) {
        None => Some(posted_part_text(rest).to_owned()),
        Some(first) => header
            .next()
            .and_then(|line| line.strip_prefix(MARKET_REVIEW_SHA))
            .and_then(|digest| verified_review(marker, comment, comments, first, digest)),
    };
    review.is_some_and(|review| check_not_applicable(&review).is_ok())
}

/// Reassemble the current trusted parts, removing just the newline added by
/// the writer. A line break at the split itself belongs to the review. Require
/// an earlier comment from the marker author for each expected header and
/// check the full text against the digest recorded at publication. A post
/// interrupted before its marker is replayed, leaving identical copies of a
/// continuation: those agree, while copies that differ are no evidence.
fn verified_review(
    marker: &MarkerFound,
    comment: &MarkerComment,
    comments: &[MarkerComment],
    first: &str,
    digest: &str,
) -> Option<String> {
    let count = first
        .strip_prefix(FIRST_REVIEW_PART)?
        .split_once(';')?
        .0
        .parse::<usize>()
        .ok()?;
    if !(2..=MAX_VERDICT_PARTS).contains(&count) {
        return None;
    }
    let reviewer = marker.reviewer.as_deref()?;
    let body = review_comment_lf(&comment.body);
    let mut review = posted_part_text(body.split_once(REVIEW_SEPARATOR)?.1).to_owned();
    for part in 2..=count {
        let header =
            continuation_header(marker.key, reviewer, &marker.sha, part, count, Some(digest));
        let mut matches = comments.iter().filter_map(|c| {
            if c.author != comment.author
                || (c.created_at, c.id) >= (comment.created_at, comment.id)
            {
                return None;
            }
            let body = review_comment_lf(&c.body);
            Some(posted_part_text(body.strip_prefix(&header)?).to_owned())
        });
        let text = matches.next()?;
        if matches.any(|copy| copy != text) {
            return None;
        }
        review.push_str(&text);
    }
    (crate::verdict_gate::body_sha(&review) == digest).then_some(review)
}

/// A web editor can save a posted comment with CRLF. Read its framing and
/// review text with the LF line endings the lane used to publish the review.
fn review_comment_lf(body: &str) -> Cow<'_, str> {
    if body.contains("\r\n") {
        Cow::Owned(body.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(body)
    }
}

/// The forge appends a dashboard link after the writer's newline. Strip only
/// that final footer and the single framing newline, keeping embedded breaks.
fn posted_part_text(body: &str) -> &str {
    let mut text = body;
    if let Some((part, footer)) = body.rsplit_once("\n\n[loom dashboard](") {
        if footer
            .trim_end()
            .ends_with(crate::forge_comment::FOOTER_MARKER)
        {
            text = part;
        }
    }
    text.strip_suffix('\n').unwrap_or(text)
}

/// Whether an ee review body classifies its own case `relax-after-fail`:
/// `scripts/ratify-key.sh release`'s own reading (`grep -qi`), a
/// case-insensitive `relax-after-fail` anywhere in the raw comment or the
/// complete review, including across a part boundary.
#[must_use]
pub fn is_relax_after_fail(body: &str) -> bool {
    body.to_ascii_lowercase().contains("relax-after-fail")
}

/// What the report says about one key at one head (#14834).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyStatus {
    pub key: Key,
    /// The **effective** marker: the review to read first — the newest
    /// trusted `RATIFY-KEY` marker naming exactly the head; a legacy marker
    /// only when the head has none that carries a verdict. `None` when a
    /// complete read found neither: the key is missing at this head.
    pub effective: Option<MarkerLink>,
    /// Every other eligible marker comment at the same head, oldest first —
    /// the superseded duplicates the pre-#14800 retry pileup posted. Each
    /// comment is linked once; nothing is deleted or edited.
    pub superseded: Vec<MarkerLink>,
}

/// The whole report: one row per key for the PR's current head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneStatus {
    pub head_sha: String,
    pub ee: KeyStatus,
    pub market: KeyStatus,
}

impl LaneStatus {
    /// One key's row.
    #[must_use]
    pub fn key(&self, key: Key) -> &KeyStatus {
        match key {
            Key::Ee => &self.ee,
            Key::Market => &self.market,
        }
    }
}

/// Resolve the report for `head_sha` from the PR's **complete, trusted**
/// comment history (`MarkerComment`s; the caller applied the same trust
/// policy as every marker read). A marker is eligible by [`marker_for`].
/// The effective marker is the newest eligible one by forge comment creation
/// time, the numeric comment id breaking ties — except that a marker which
/// carries a verdict always outranks a legacy one, which carries none,
/// whatever their times: a line that cannot say what the review concluded
/// never supersedes one that does, so the verdict read here is the verdict
/// the central `2am/ratification` gate reads (it ignores legacy markers).
/// Every other eligible comment is **superseded**, oldest first.
#[must_use]
pub fn resolve_status(
    head_sha: &str,
    nwo: &str,
    pr: u64,
    comments: &[MarkerComment],
) -> LaneStatus {
    let block_id = format!("{nwo}#{pr}");
    let row = |key: Key| {
        let mut eligible: Vec<MarkerLink> = comments
            .iter()
            .filter_map(|c| {
                marker_for(&c.body, key, head_sha, &block_id)
                    .map(|m| MarkerLink::of(c, &m, comments))
            })
            .collect();
        eligible.sort_by_key(|m| (m.format == MarkerFormat::RatifyKey, m.created_at, m.comment_id));
        let effective = eligible.pop();
        KeyStatus {
            key,
            effective,
            superseded: eligible,
        }
    };
    LaneStatus {
        head_sha: head_sha.to_string(),
        ee: row(Key::Ee),
        market: row(Key::Market),
    }
}

/// [`resolve_status`] under the forms that count in `apps` (#17858): the
/// one resolution the gate, the lane, Champion's hold and the status report
/// all read a key through.
///
/// - `Comments` — [`resolve_status`] over the comments; `reviews` is not
///   looked at, so the default mode needs no review history.
/// - `Reviews` — a key is whatever its App's qualifying review at the head
///   says ([`app_marker`]); comment markers mark nothing and are not even
///   superseded.
/// - `Either` — the App's word decides whenever it posted a review at the
///   head ([`app_word`]): a qualifying one is the key's, and one that
///   qualifies for nothing (dismissed, no marker) leaves the key with no
///   review; either way the comment markers at the head join the superseded
///   list. With no App review at the head, the comments decide as in
///   `Comments`. The App is the identity dedicated to the key, which is why
///   it outranks the shared bot's comment rather than racing it by time —
///   and why its dismissal outranks it too.
///
/// `reviews` is the PR's formal review history as
/// [`reviews_for`] read it. An unread one is `Err` under `Either` and
/// `Reviews` — an unknown history can show no key complete nor missing —
/// and ignored under `Comments`.
pub fn resolve_status_in_forms(
    apps: &ReviewApps,
    head_sha: &str,
    nwo: &str,
    pr: u64,
    comments: &[MarkerComment],
    reviews: Result<&[Review], &str>,
) -> Result<LaneStatus, String> {
    let by_comments = resolve_status(head_sha, nwo, pr, comments);
    if !apps.reads_reviews() {
        return Ok(by_comments);
    }
    let reviews = reviews?;
    let block_id = format!("{nwo}#{pr}");
    let row = |from_comments: KeyStatus| {
        let key = from_comments.key;
        let word = apps
            .app(key)
            .and_then(|app| app_word(app, key, reviews, head_sha, &block_id))
            .map(|word| {
                word.map(|(found, review)| {
                    MarkerLink::in_form(MarkerForm::Review, &review.as_comment(), &found, comments)
                })
            });
        let shadowed = || {
            from_comments
                .effective
                .iter()
                .chain(from_comments.superseded.iter())
                .cloned()
                .collect::<Vec<_>>()
        };
        match (apps.form, word) {
            (Form::Reviews, word) => KeyStatus {
                key,
                effective: word.flatten(),
                superseded: Vec::new(),
            },
            // The App spoke at the head: its word is the key's, and the
            // comment markers there are superseded — listed, not counted.
            (Form::Either, Some(word)) => KeyStatus {
                key,
                effective: word,
                superseded: shadowed(),
            },
            (Form::Either, None) | (Form::Comments, _) => from_comments,
        }
    };
    let (ee, market) = (by_comments.ee, by_comments.market);
    Ok(LaneStatus {
        head_sha: head_sha.to_string(),
        ee: row(ee),
        market: row(market),
    })
}

/// What the status report reads from the PR's own record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrRecord {
    /// The state from the PR record, when the forge supplied one.
    pub state: Option<String>,
    /// The current head, a full 40-hex SHA.
    pub head_sha: String,
    /// The target branch, when the forge supplied one.
    pub base_ref: Option<String>,
    /// The PR's author as the forge reported it: `user.login`, `user.type`
    /// and `author_association`, so [`crate::comment_trust::TrustPolicy`]
    /// can say whether it is an operator.
    pub author: crate::comment_trust::Author,
}

impl GhPrSource<'_> {
    fn open_record(&self, pr: u64) -> Result<PrRecord, String> {
        let record = self.pr_record(pr)?;
        match record.state.as_deref() {
            Some("open") => Ok(record),
            Some("closed") => Err(format!("PR #{pr} is closed")),
            _ => Err(format!("the open state of PR #{pr} could not be confirmed")),
        }
    }

    /// The PR's current head SHA, or why it could not be read (#14834).
    pub fn pr_head(&self, pr: u64) -> Result<String, String> {
        self.pr_record(pr).map(|r| r.head_sha)
    }

    /// The PR's head and author (#15870), or why the record could not be
    /// read. The same fail-closed contract as the head check always had: a
    /// missing or malformed head is an error, never a guess.
    ///
    /// Sent as `gh api --include` (#17244), so the facade books the read with
    /// its HTTP status and rate-limit headers; the status block is split off
    /// before the record is parsed.
    pub fn pr_record(&self, pr: u64) -> Result<PrRecord, String> {
        let endpoint = format!("repos/{}/pulls/{pr}", self.nwo);
        let gh = std::path::PathBuf::from(crate::gh_invocation::gh_bin());
        let inv =
            crate::claim_reconciliation::gh_call::read("ratification.pr_head", &gh, self.root)
                .read_class(self.read_class)
                .args(["api", "--include", &endpoint]);
        let response = included_response(inv.run())?;
        let record: Value = serde_json::from_str(&response.body)
            .map_err(|_| "PR record was not valid JSON".to_string())?;
        let sha = record
            .pointer("/head/sha")
            .and_then(Value::as_str)
            .ok_or_else(|| "head sha missing from the PR record".to_string())?;
        if !is_full_sha(sha) {
            return Err("head sha in the PR record is not a full 40-hex SHA".to_string());
        }
        let head_sha = sha.to_ascii_lowercase();
        Ok(PrRecord {
            state: record["state"].as_str().map(str::to_owned),
            base_ref: record
                .pointer("/base/ref")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            head_sha,
            author: crate::comment_trust::Author::from_json(&record),
        })
    }

    /// The PR's complete review history as the REST listing reports it, in
    /// the forge's order (oldest first). Every record is checked before it
    /// is returned: a review without a `state` or a `commit_id` cannot be
    /// judged, so a listing that holds one is `Err` — the same fail-closed
    /// contract as [`Self::marker_comments`], because an unreadable review
    /// history cannot prove that no operator approved. A successfully read
    /// empty history is `Ok(vec![])`. Reviews by a deleted account are
    /// dropped: no login, no operator.
    pub fn pr_reviews(&self, pr: u64) -> Result<Vec<Value>, String> {
        let list = self
            .get_detailed(&format!("repos/{}/pulls/{pr}/reviews", self.nwo))
            .map_err(|why| format!("reviews could not be read: {why}"))?;
        let Value::Array(list) = list else {
            return Err("reviews could not be read: listing was not an array".to_string());
        };
        const MALFORMED: &str = "reviews could not be read: malformed review record";
        let mut out = Vec::new();
        for row in list {
            if row.get("state").and_then(Value::as_str).is_none()
                || row.get("commit_id").and_then(Value::as_str).is_none()
            {
                return Err(MALFORMED.to_string());
            }
            if row.get("user") == Some(&Value::Null) {
                continue;
            }
            if !row
                .pointer("/user/login")
                .and_then(Value::as_str)
                .is_some_and(|login| !login.trim().is_empty())
            {
                return Err(MALFORMED.to_string());
            }
            out.push(row);
        }
        Ok(out)
    }

    /// The PR's complete issue-comment history as [`MarkerComment`]s —
    /// trusted authors only, identity retained. `Err` when the listing or any
    /// readable record is unreadable: the same fail-closed contract as
    /// [`PrSource::trusted_comments`] (#14797), because an incomplete
    /// history cannot prove which marker is effective. A successfully read
    /// empty history is `Ok(vec![])`.
    pub fn marker_comments(&self, pr: u64) -> Result<Vec<MarkerComment>, String> {
        const MALFORMED: &str = "comments could not be read: malformed comment record";
        let mut out = Vec::new();
        for row in &self.comments(pr)? {
            if row.get("body").and_then(Value::as_str).is_none() {
                return Err(MALFORMED.to_string());
            }
            if row.get("user") == Some(&Value::Null) {
                // A deleted author is a readable record with no marker authority.
                continue;
            }
            if !row
                .pointer("/user/login")
                .and_then(Value::as_str)
                .is_some_and(|login| !login.trim().is_empty())
            {
                return Err(MALFORMED.to_string());
            }
            if !self.policy.trusts_json(row) {
                continue;
            }
            let operator = self.policy.is_operator_json(row);
            let mut comment = MarkerComment::from_record(row).ok_or(MALFORMED.to_string())?;
            comment.operator = operator;
            out.push(comment);
        }
        Ok(out)
    }
}

/// The real [`CommentSink`]: `forge_comment::post_comment` as the fleet identity.
pub struct GhCommentSink<'a> {
    pub root: &'a std::path::Path,
    pub nwo: &'a str,
}

impl CommentSink for GhCommentSink<'_> {
    fn post(&self, pr: u64, body: &str) -> Result<(), String> {
        crate::forge_comment::post_comment(
            crate::gh_invocation::gh_bin(),
            Some(self.root),
            self.nwo,
            pr,
            true,
            body,
        )
        .map(|_| ())
    }

    /// [`super::ratification_app::post`]: the endpoint holds the App's
    /// keys, so nothing here needs the forge identity.
    fn post_review(
        &self,
        app: &App,
        review: &super::ratification_app::ReviewPost<'_>,
    ) -> Result<super::ratification_app::Posted, PostError> {
        if !review.repo.eq_ignore_ascii_case(self.nwo)
            || !crate::write_scope::gate_repo_with(
                self.root,
                review.repo,
                &crate::write_scope::default_gh(),
                "ratification App review",
            )
        {
            return Err(PostError::WriteScope);
        }
        super::ratification_app::post(app, review)
    }
}

/// Adapts a (possibly unsized) runner reference to the sized `dyn` the lane takes.
struct RunnerRef<'r, R: super::RoleInvocationRunner + ?Sized>(&'r mut R);

impl<R: super::RoleInvocationRunner + ?Sized> super::RoleInvocationRunner for RunnerRef<'_, R> {
    fn invoke(&mut self, role: &str, prompt: &str) -> super::RoleTickOutcome {
        self.0.invoke(role, prompt)
    }
    fn last_output(&self) -> Option<String> {
        self.0.last_output()
    }
    fn unlaunched_failure(&self) -> Option<crate::observability::lifecycle::RoleFailure> {
        self.0.unlaunched_failure()
    }
    /// Forwarded so the lane sees a launched child's failure class (#15315).
    fn trace_context(&self) -> Option<crate::observability::lifecycle::RoleTrace> {
        self.0.trace_context()
    }
    /// Forwarded so each key session's close reads the launch it resolved
    /// (#15911).
    fn resolved_launch(&self) -> Option<crate::role_tick_telemetry::ResolvedLaunch> {
        self.0.resolved_launch()
    }
    fn workspace_root(&self) -> Option<&std::path::Path> {
        self.0.workspace_root()
    }
}

/// Roots with a lane tick in flight, process-wide: the role-tick and
/// step-dispatch entry points share it, so a root is ticked by at most one
/// path at a time (#13707).
fn in_flight() -> &'static std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>> {
    static SET: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>>,
    > = std::sync::OnceLock::new();
    SET.get_or_init(Default::default)
}

struct InFlight(std::path::PathBuf);

impl InFlight {
    fn acquire(root: &std::path::Path) -> Option<Self> {
        let mut set = in_flight()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set.insert(root.to_path_buf())
            .then(|| Self(root.to_path_buf()))
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        in_flight()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.0);
    }
}

/// The role-tick entry point: does nothing unless `ratificationLane.enabled`
/// is set for `root`, and fails closed when the repo cannot be resolved. The
/// lane's own session id (`LOOM_SWEEP_ID`) feeds the builder-session check.
/// Every tick, including a no-op one, logs and emits its outcome (#13707).
pub fn tick_for_root<R: super::RoleInvocationRunner + ?Sized>(
    root: &std::path::Path,
    runner: &mut R,
) -> TickOutcome {
    tick_for_root_from(root, runner, "role_tick")
}

fn tick_for_root_from<R: super::RoleInvocationRunner + ?Sized>(
    root: &std::path::Path,
    runner: &mut R,
    source: &str,
) -> TickOutcome {
    let outcome = tick_inner(root, runner);
    record_tick(root, source, &outcome);
    outcome
}

fn tick_inner<R: super::RoleInvocationRunner + ?Sized>(
    root: &std::path::Path,
    runner: &mut R,
) -> TickOutcome {
    // #17858: a tier that exists but cannot be read may be the one holding
    // the review policy, so nothing is posted under the tiers that remain.
    let effective = match crate::config_resolver::resolve_effective_config_checked(root) {
        Ok(effective) => effective,
        Err(why) => {
            log::warn!("ratification_lane: config unreadable; skipping: {why:#}");
            return TickOutcome::bare("config_unreadable");
        }
    };
    let cfg = Config::from_effective(&effective);
    if !cfg.enabled {
        return TickOutcome::bare("disabled");
    }
    let policy = crate::comment_trust::TrustPolicy::for_root(root);
    let Some(nwo) = crate::credential_preflight::nwo_from_git_remote(root) else {
        log::warn!("ratification_lane: repo unresolved; skipping");
        return TickOutcome::bare("repo_unresolved");
    };
    let Some(_guard) = InFlight::acquire(root) else {
        return TickOutcome::bare("in_flight");
    };
    let lane_session = std::env::var("LOOM_SWEEP_ID")
        .ok()
        .filter(|s| !s.is_empty());
    // #15928: the lane is a background reviewer, so its forge reads are
    // Hygiene — shed at the readers' headroom reserve before the budget a
    // verdict read rests on is spent. A shed is an unread read: the pass
    // selects nothing and tries again next tick.
    let prs = GhPrSource::new(root, &nwo, &policy).with_read_class(ReadClass::Hygiene);
    let instructions = super::ratification_dispatch::GhInstructionSource { root };
    let sink = GhCommentSink { root, nwo: &nwo };
    let ledger = ratification_attempts::ledger_path(root);
    let state = LaneState {
        memory: ratification_attempts::process_memory(),
        ledger: Some(&ledger),
        clock: &chrono::Utc::now,
    };
    let pass = run_lane_stats_with(
        &cfg,
        lane_session.as_deref(),
        &nwo,
        &prs,
        &instructions,
        &sink,
        &mut RunnerRef(runner),
        &state,
    );
    TickOutcome::from_pass(&pass)
}

/// How often the step-dispatch driver ticks the lane for a root.
pub const STEP_TICK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(300);

/// Whether `root` is due a step-dispatch tick at `now`, recording it as ticked
/// when so. Pure over `last` so the cadence is testable.
fn step_tick_due(
    last: &mut std::collections::HashMap<std::path::PathBuf, std::time::Instant>,
    root: &std::path::Path,
    now: std::time::Instant,
    interval: std::time::Duration,
) -> bool {
    match last.get(root) {
        Some(t) if now.duration_since(*t) < interval => false,
        _ => {
            last.insert(root.to_path_buf(), now);
            true
        }
    }
}

#[cfg(test)]
pub(crate) fn step_tick_due_for_test(
    last: &mut std::collections::HashMap<std::path::PathBuf, std::time::Instant>,
    root: &std::path::Path,
    now: std::time::Instant,
) -> bool {
    step_tick_due(last, root, now, STEP_TICK_INTERVAL)
}

/// The step-dispatch entry point (#13707): a fleet host that dispatches by
/// steps never reaches the champion role tick, so the driver calls this each
/// tick. Per root, at most once per [`STEP_TICK_INTERVAL`], on its own thread
/// (the lane shells out and runs reviewer sessions, which must not stall the
/// driver tick). The shared in-flight guard stops it overlapping a role tick.
pub fn spawn_step_ticks(roots: &[std::path::PathBuf]) {
    static LAST: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, std::time::Instant>>,
    > = std::sync::OnceLock::new();
    let last = LAST.get_or_init(Default::default);
    for root in roots {
        let due = {
            let mut m = last
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            step_tick_due(&mut m, root, std::time::Instant::now(), STEP_TICK_INTERVAL)
        };
        if !due {
            continue;
        }
        let root = root.clone();
        let spawned = std::thread::Builder::new()
            .name("ratification-lane".into())
            .spawn(move || {
                let mut runner = super::ScriptRoleInvocationRunner::new(root.clone());
                tick_for_root_from(&root, &mut runner, "step_dispatch");
            });
        if let Err(e) = spawned {
            log::warn!("ratification_lane: could not spawn step tick: {e}");
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn production_adapter_preserves_typed_launch_evidence() {
        use crate::observability::lifecycle::{pre_launch, RoleFailure, UNCLASSIFIED_PRE_LAUNCH};
        use crate::role_runner::{
            ratification_dispatch::InstructionSource, RoleInvocationRunner, RoleTickOutcome,
        };
        use std::cell::{Cell, RefCell};

        #[derive(Default)]
        struct Inputs {
            instruction_repos: RefCell<Vec<String>>,
            visibility_reads: Cell<usize>,
        }

        impl InstructionSource for Inputs {
            fn fetch(&self, pin: &Pin) -> Result<String, String> {
                self.instruction_repos.borrow_mut().push(pin.repo.clone());
                Ok("fixture instructions".into())
            }

            fn repo_is_private(&self, _repo: &str) -> Option<bool> {
                self.visibility_reads.set(self.visibility_reads.get() + 1);
                Some(false)
            }
        }

        #[derive(Default)]
        struct Sink(RefCell<Vec<(u64, String)>>);

        impl CommentSink for Sink {
            fn post(&self, pr: u64, body: &str) -> Result<(), String> {
                self.0.borrow_mut().push((pr, body.into()));
                Ok(())
            }
        }

        struct Runner {
            evidence: &'static str,
            calls: Vec<String>,
        }

        impl RoleInvocationRunner for Runner {
            fn invoke(&mut self, role: &str, _prompt: &str) -> RoleTickOutcome {
                self.calls.push(role.into());
                if role == "ratification-ee" {
                    RoleTickOutcome::Failure("fixture failure".into())
                } else {
                    RoleTickOutcome::Success
                }
            }

            fn last_output(&self) -> Option<String> {
                self.calls
                    .last()
                    .filter(|role| *role == "ratification-market")
                    .map(|_| {
                        "## Market-key review: fixture\n**Overall verdict:** uncompetitive\n".into()
                    })
            }

            fn unlaunched_failure(&self) -> Option<RoleFailure> {
                // The Market call replaces the evidence from EE, as the production runner does.
                self.calls
                    .last()
                    .filter(|role| *role == "ratification-ee")
                    .map(|_| RoleFailure::new(self.evidence, None, "fixture-only typed detail"))
            }
        }

        let mut cfg = enabled();
        cfg.ee.as_mut().unwrap().commit = SHA.into();
        cfg.market.as_mut().unwrap().commit = SHA.into();
        let prs = one_pr("alice", request(), vec![]);
        for (evidence, counts) in [
            (UNCLASSIFIED_PRE_LAUNCH, ("0", "1", "1")),
            (pre_launch::WRITE_SCOPE_REFUSED.class, ("1", "0", "1")),
        ] {
            let inputs = Inputs::default();
            let sink = Sink::default();
            let mut runner = Runner {
                evidence,
                calls: vec![],
            };
            let mut adapter = RunnerRef(&mut runner as &mut dyn RoleInvocationRunner);
            let (results, skipped, unreadable) =
                run_lane_stats(&cfg, None, "fixture/example", &prs, &inputs, &sink, &mut adapter);
            assert_eq!(inputs.instruction_repos.borrow().as_slice(), ["o/ee", "o/mk"]);
            assert_eq!(inputs.visibility_reads.get(), 1);
            assert_eq!(runner.calls, ["ratification-ee", "ratification-market"]);
            let posts = sink.0.borrow();
            assert_eq!(posts.len(), 1);
            assert_eq!(posts[0].0, 7);
            assert!(
                posts[0].1.starts_with(&format!(
                "<!-- RATIFY-KEY: market verdict=uncompetitive block=fixture/example#7 sha={SHA} "
            )),
                "{}",
                posts[0].1
            );
            assert!(posts[0].1.contains("**Overall verdict:** uncompetitive"));

            let tick = TickOutcome::from_run_stats(&results, skipped, unreadable);
            assert_eq!((tick.posted, tick.withheld, tick.unreadable), (1, 1, 0));
            let span =
                tick_span(std::path::Path::new("/fixture-only"), "test", &tick, chrono::Utc::now())
                    .bounded();
            let count = |key: &str| span.attributes.get(key).unwrap().as_str();
            assert_eq!(
                (
                    count("loom.ratification.ee.pre_launch_failed"),
                    count("loom.ratification.ee.invocation_failed"),
                    count("loom.ratification.market.posted"),
                ),
                counts,
                "typed evidence: {evidence}"
            );
            assert!(span
                .attributes
                .values()
                .all(|value| !value.contains("fixture-only typed detail")));
        }
    }

    #[test]
    fn runner_ref_forwards_trace_context() {
        use crate::observability::lifecycle::{RoleFailure, RoleTrace};
        use crate::role_runner::{RoleInvocationRunner, RoleTickOutcome};

        #[derive(Default)]
        struct Sink;
        impl CommentSink for Sink {
            fn post(&self, _pr: u64, _body: &str) -> Result<(), String> {
                Ok(())
            }
        }

        /// A launched EE child whose trace names a launch-refusal class; its
        /// output carries no rejection marker, so only the forwarded trace
        /// can classify it.
        struct Traced {
            last_ee: bool,
        }
        impl RoleInvocationRunner for Traced {
            fn invoke(&mut self, role: &str, _prompt: &str) -> RoleTickOutcome {
                self.last_ee = role == "ratification-ee";
                RoleTickOutcome::Failure("exit 78".into())
            }
            fn trace_context(&self) -> Option<RoleTrace> {
                self.last_ee.then(|| RoleTrace {
                    context: crate::telemetry::trace::TraceContext::derived("fixture", &["t"]),
                    execution: "fixture".into(),
                    started_at: chrono::Utc::now(),
                    failure: Some(RoleFailure::new("preflight-no-cli-start", Some(78), "x")),
                    judge: None,
                })
            }
        }

        struct Instr;
        impl crate::role_runner::ratification_dispatch::InstructionSource for Instr {
            fn fetch(&self, _pin: &Pin) -> Result<String, String> {
                Ok("fixture instructions".into())
            }
            fn repo_is_private(&self, _repo: &str) -> Option<bool> {
                Some(true)
            }
        }

        let mut cfg = enabled();
        cfg.ee.as_mut().unwrap().commit = SHA.into();
        cfg.market.as_mut().unwrap().commit = SHA.into();
        let prs = one_pr("alice", request(), vec![]);
        let mut runner = Traced { last_ee: false };
        let mut adapter = RunnerRef(&mut runner as &mut dyn RoleInvocationRunner);
        let (results, _, _) =
            run_lane_stats(&cfg, None, "fixture/example", &prs, &Instr, &Sink, &mut adapter);
        assert!(
            matches!(
                results[0].1.as_slice(),
                [
                    (Key::Ee, KeyPost::Withheld(WithheldClass::PreLaunchFailed, _)),
                    (Key::Market, KeyPost::Withheld(WithheldClass::InvocationFailed, _)),
                ]
            ),
            "{results:?}"
        );
    }

    /// #17448: the rubric comparison runs through the lane's own instruction
    /// source on the head selection captured — the central rubric at each
    /// pin's commit, then the target tree's at the PR's head in the repo
    /// under review — before each session, and a stale target rubric reaches
    /// that session's prompt while a tree without one gets the normal prompt.
    #[test]
    fn the_rubric_is_compared_at_the_captured_head_before_each_session() {
        use crate::role_runner::ratification_dispatch::{tree_access_guidance, InstructionSource};
        use crate::role_runner::{RoleInvocationRunner, RoleTickOutcome};
        use std::cell::RefCell;

        #[derive(Default)]
        struct Inputs {
            blobs: RefCell<Vec<(String, String, String)>>,
        }
        impl InstructionSource for Inputs {
            fn fetch(&self, _pin: &Pin) -> Result<String, String> {
                Ok("See [`rubric.md`](rubric.md) for the verdict definitions.".into())
            }
            fn repo_is_private(&self, _repo: &str) -> Option<bool> {
                Some(true)
            }
            fn blob_sha(
                &self,
                repo: &str,
                commit: &str,
                path: &str,
            ) -> Result<Option<String>, String> {
                self.blobs
                    .borrow_mut()
                    .push((repo.into(), commit.into(), path.into()));
                // The central rubric at each pin; the target tree carries a
                // different EE rubric and no market one.
                Ok(match (repo, path) {
                    ("o/ee", "rubric.md") => Some("1".repeat(40)),
                    ("o/mk", "rubric.md") => Some("2".repeat(40)),
                    ("fixture/example", "ratification/ee-key/rubric.md") => Some("3".repeat(40)),
                    _ => None,
                })
            }
        }

        #[derive(Default)]
        struct NoSink;
        impl CommentSink for NoSink {
            fn post(&self, _pr: u64, _body: &str) -> Result<(), String> {
                Ok(())
            }
        }

        /// Both sessions succeed; the prompts are kept.
        #[derive(Default)]
        struct Prompts(Vec<String>);
        impl RoleInvocationRunner for Prompts {
            fn invoke(&mut self, _role: &str, prompt: &str) -> RoleTickOutcome {
                self.0.push(prompt.to_string());
                RoleTickOutcome::Success
            }
        }

        let mut cfg = enabled();
        cfg.ee.as_mut().unwrap().commit = SHA.into();
        cfg.market.as_mut().unwrap().commit = SHA.into();
        let prs = one_pr("alice", request(), vec![]);
        let inputs = Inputs::default();
        let mut runner = Prompts::default();
        let mut adapter = RunnerRef(&mut runner as &mut dyn RoleInvocationRunner);
        let _ = run_lane_stats(&cfg, None, "fixture/example", &prs, &inputs, &NoSink, &mut adapter);
        assert_eq!(
            inputs.blobs.borrow().as_slice(),
            [
                ("o/ee".into(), SHA.into(), "rubric.md".into()),
                ("fixture/example".into(), SHA.into(), "ratification/ee-key/rubric.md".into()),
                ("o/mk".into(), SHA.into(), "rubric.md".into()),
                ("fixture/example".into(), SHA.into(), "ratification/market-key/rubric.md".into()),
            ]
        );
        let [ee, market] = runner.0.as_slice() else {
            panic!("two sessions: {:?}", runner.0)
        };
        for prompt in [ee, market] {
            assert_eq!(prompt.matches(tree_access_guidance().as_str()).count(), 1, "{prompt}");
            assert!(prompt.contains("PR: fixture/example#7@") && prompt.contains(SHA), "{prompt}");
        }
        assert!(ee.contains("Stale rubric in the PR's tree"), "{ee}");
        assert!(
            ee.contains(&format!("`ratification/ee-key/rubric.md` at `{SHA}`"))
                && ee.contains("`o/ee:rubric.md` at commit"),
            "{ee}"
        );
        assert!(!market.contains("Stale rubric in the PR's tree"), "{market}");
        assert!(!market.contains("Rubric not verified"), "{market}");
    }

    fn file(name: &str, head: &str) -> ChangedFile {
        ChangedFile {
            filename: name.into(),
            previous_filename: None,
            status: "modified".into(),
            head_content: Some(head.into()),
        }
    }

    const DECLARES: &str = "This record is ratified on merge.";

    #[test]
    fn a_readable_declaration_does_not_mask_an_unreadable_candidate() {
        let mut gone = file("spec/unavailable.md", "");
        gone.head_content = None;
        let files = vec![file("spec/ready.md", DECLARES), gone];
        let got = match_state(1, "abc", &files, &ratification::Config::default(), &|_| None);
        assert!(matches!(got, MatchState::Unreadable(r) if r.contains("spec/unavailable.md")));
    }

    #[derive(Default)]
    struct Fake {
        prs: Vec<OpenPr>,
        files: HashMap<u64, Vec<ChangedFile>>,
        comments: HashMap<u64, Vec<Comment>>,
    }

    impl PrSource for Fake {
        fn open_prs(&self) -> Vec<OpenPr> {
            self.prs.clone()
        }
        fn files(
            &self,
            at: PrAt<'_>,
            _hold: &ratification::Config,
        ) -> Result<Vec<ChangedFile>, String> {
            Ok(self.files.get(&at.pr).cloned().unwrap_or_default())
        }
        fn trusted_comments(&self, pr: u64) -> Result<Vec<Comment>, String> {
            Ok(self.comments.get(&pr).cloned().unwrap_or_default())
        }
    }

    fn enabled() -> Config {
        Config::from_effective(&json!({"ratificationLane": {
            "enabled": true,
            "ee": {"repo": "o/ee", "path": "i.md", "commit": "abc"},
            "market": {"repo": "o/mk", "path": "i.md", "commit": "def"}
        }}))
    }

    fn listed_revision() -> PrAt<'static> {
        PrAt {
            repo: "o/r",
            pr: 7,
            head_sha: SHA,
            base_ref: Some("main"),
        }
    }

    fn one_pr(author: &str, files: Vec<ChangedFile>, comments: Vec<Comment>) -> Fake {
        let mut f = Fake::default();
        f.prs.push(OpenPr {
            number: 7,
            author: Some(author.into()),
            head_sha: SHA.into(),
            base_ref: Some("main".into()),
            updated_at: None,
        });
        f.files.insert(7, files);
        f.comments.insert(7, comments);
        f
    }

    fn request() -> Vec<ChangedFile> {
        vec![file("ratification/requests/fft.md", DECLARES)]
    }

    #[test]
    fn config_unset_or_malformed_is_disabled() {
        assert_eq!(Config::from_effective(&json!({})), Config::disabled());
        assert_eq!(Config::from_effective(&json!({"ratificationLane": "yes"})), Config::disabled());
        assert_eq!(
            Config::from_effective(&json!({"ratificationLane": {"enabled": "true"}})),
            Config::disabled()
        );
        // enabled but a pin is missing: still off
        assert_eq!(
            Config::from_effective(&json!({"ratificationLane": {"enabled": true,
                "ee": {"repo": "o/ee", "path": "p", "commit": "c"}}})),
            Config::disabled()
        );
        // explicit disable
        assert!(!Config::from_effective(&json!({"ratificationLane": {"enabled": false}})).enabled);
    }

    #[test]
    fn config_parses_pins() {
        let c = enabled();
        assert!(c.enabled);
        assert_eq!(c.ee.unwrap().repo, "o/ee");
        assert_eq!(c.market.unwrap().commit, "def");
    }

    #[test]
    fn disabled_lane_returns_nothing() {
        let src = one_pr("alice", request(), vec![]);
        assert!(find_candidates(&Config::disabled(), None, &src).is_empty());
    }

    #[test]
    fn request_file_is_candidate() {
        let src = one_pr("alice", request(), vec![]);
        assert_eq!(
            find_candidates(&enabled(), None, &src),
            vec![Selection::Candidate {
                pr: 7,
                head_sha: SHA.into(),
                lifted: vec![],
                missing: vec![Key::Ee, Key::Market],
                passed_over: false
            }]
        );
    }

    /// #15430: a proposed record requiring the two keys before its own PR
    /// merges is selected, both keys missing. A bare status line and an
    /// ordinary request for two code reviews select nothing.
    #[test]
    fn a_record_requiring_the_keys_before_merge_is_a_candidate() {
        let record = "Status: proposed.\n\n## Ratification\n\nRatification of this record takes both independent reviewer keys\n(`ratification/ee-key/`, `ratification/market-key/`) on the PR that carries it,\nplus the flip of its status line to `RATIFIED` — both in that same PR, before\nmerge.";
        let path = "spec/decision-records/DR-0009.md";
        let src = one_pr("alice", vec![file(path, record)], vec![]);
        assert_eq!(
            find_candidates(&enabled(), None, &src),
            vec![Selection::Candidate {
                pr: 7,
                head_sha: SHA.into(),
                lifted: vec![],
                missing: vec![Key::Ee, Key::Market],
                passed_over: false
            }]
        );
        for clear in [
            "Status: Proposed",
            "**Status:** Proposed\n\nThis change needs two code reviews before it can be merged.",
        ] {
            let src = one_pr("alice", vec![file(path, clear)], vec![]);
            assert!(find_candidates(&enabled(), None, &src).is_empty(), "{clear}");
        }
    }

    #[test]
    fn selection_is_the_holds_predicate() {
        let h = ratification::Config::default();
        // Status line with a ratification clause, and an additive record with a phrase.
        let status = vec![file(
            "spec/fft.md",
            "Status: Proposed\nRatification needs operator approval.",
        )];
        assert!(matches_pr(1, &status, &h));
        let record = vec![file("decisions/7.md", "Ratified by the operator on merge.")];
        assert!(matches_pr(1, &record, &h));
        // A bare status line, a non-candidate path, or no declaration: not selected.
        assert!(!matches_pr(1, &[file("spec/fft.md", "Status: Ratified")], &h));
        assert!(!matches_pr(1, &[file("notes/x.md", DECLARES)], &h));
        assert!(!matches_pr(1, &[file("spec/x.md", "nothing here")], &h));
        // The hold's own path extension applies.
        let ext = ratification::Config {
            paths: vec!["chips/**".into()],
            phrases: vec![],
        };
        assert!(matches_pr(1, &[file("chips/a.md", DECLARES)], &ext));
        assert!(!matches_pr(1, &[file("chips/a.md", DECLARES)], &h));
    }

    #[test]
    fn unreadable_candidate_is_not_selected() {
        let mut f = file("spec/fft.md", "");
        f.head_content = None;
        assert!(!matches_pr(1, &[f], &ratification::Config::default()));
    }

    /// Fake whose one PR has an unreadable file with a recorded failure.
    struct Broken(Fake);

    impl PrSource for Broken {
        fn open_prs(&self) -> Vec<OpenPr> {
            self.0.open_prs()
        }
        fn files(
            &self,
            at: PrAt<'_>,
            hold: &ratification::Config,
        ) -> Result<Vec<ChangedFile>, String> {
            self.0.files(at, hold)
        }
        fn trusted_comments(&self, pr: u64) -> Result<Vec<Comment>, String> {
            self.0.trusted_comments(pr)
        }
        fn read_failure(&self, _pr: u64, path: &str) -> Option<String> {
            Some(format!("exit 1: HTTP 404 for {path}"))
        }
    }

    #[test]
    fn unreadable_pr_is_counted_not_silently_dropped() {
        let mut f = file("spec/fft.md", "");
        f.head_content = None;
        let src = Broken(one_pr("alice", vec![f], vec![]));
        let (sel, unreadable) = find_candidates_counted(&enabled(), None, &src);
        assert!(sel.is_empty());
        assert_eq!(unreadable, 1);
    }

    #[test]
    fn unread_file_list_is_counted_not_read_as_no_files() {
        /// Fake whose file-list read always fails (#15864).
        struct Blind(Fake);
        impl PrSource for Blind {
            fn open_prs(&self) -> Vec<OpenPr> {
                self.0.open_prs()
            }
            fn files(
                &self,
                _at: PrAt<'_>,
                _hold: &ratification::Config,
            ) -> Result<Vec<ChangedFile>, String> {
                Err("exit 1: HTTP 502".into())
            }
            fn trusted_comments(&self, _pr: u64) -> Result<Vec<Comment>, String> {
                panic!("an unread file list must not reach the comment read")
            }
        }
        let src = Blind(one_pr("alice", request(), vec![]));
        let (sel, unreadable) = find_candidates_counted(&enabled(), None, &src);
        assert!(sel.is_empty(), "an unread list selects nothing");
        assert_eq!(unreadable, 1, "and is counted, unlike a list read as empty");
        // A list that was read and is empty is not a ratification PR and is
        // not counted.
        let empty = one_pr("alice", vec![], vec![]);
        assert_eq!(find_candidates_counted(&enabled(), None, &empty), (vec![], 0));
    }

    #[test]
    fn open_prs_from_keeps_every_head_even_without_an_author_or_base() {
        use crate::forge_pull_listing::RestPull;
        let row =
            |number: u32, author: Option<&str>, head: Option<&str>, base: Option<&str>| RestPull {
                number,
                state: "open".into(),
                author: author.map(str::to_string),
                head_sha: head.map(str::to_string),
                base_ref: base.map(str::to_string),
                ..RestPull::default()
            };
        let prs = open_prs_from(vec![
            row(7, Some("alice"), Some(SHA), Some("main")),
            row(8, None, Some(SHA), Some("main")),
            row(9, Some("bob"), None, Some("main")),
            row(10, Some("bob"), Some(""), Some("main")),
            // A head without a base is kept (#15877): the PR is still
            // reviewed, only never from memory.
            row(11, Some("carol"), Some(SHA), None),
            row(12, Some("dan"), Some(SHA), Some("")),
        ]);
        let pr = |number: u64, author: Option<&str>, base: Option<&str>| OpenPr {
            number,
            author: author.map(str::to_owned),
            head_sha: SHA.into(),
            base_ref: base.map(str::to_string),
            updated_at: None,
        };
        assert_eq!(
            prs,
            vec![
                pr(7, Some("alice"), Some("main")),
                pr(8, None, Some("main")),
                pr(11, Some("carol"), None),
                pr(12, Some("dan"), None)
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_open_pr_listing_is_conditional_and_an_unread_one_lists_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (log, down) = (dir.path().join("gh.log"), dir.path().join("down"));
        let script = format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> '{log}'
if test -f '{down}'; then
  echo 'gh: Something went wrong (HTTP 502)' 1>&2
  exit 1
fi
case "$*" in
  *'If-None-Match'*)
    printf 'HTTP/2.0 304 Not Modified\r\n\r\n'
    echo 'gh: Not Modified (HTTP 304)' 1>&2
    exit 1 ;;
  *'repos/o/r/pulls?state=open'*)
    printf 'HTTP/2.0 200 OK\r\nEtag: W/"p1"\r\n\r\n'
    echo '[{{"number":7,"state":"open","user":{{"login":"alice"}},"head":{{"sha":"{SHA}"}},"base":{{"ref":"main"}}}}]' ;;
  *) exit 64 ;;
esac
"#,
            log = log.display(),
            down = down.display(),
        );
        let gh = dir.path().join("fake-gh.sh");
        std::fs::write(&gh, script).unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();

        let first = list_open(&gh, dir.path(), "o/r", ReadClass::Hygiene);
        let second = list_open(&gh, dir.path(), "o/r", ReadClass::Hygiene);
        assert_eq!(
            first,
            vec![OpenPr {
                number: 7,
                author: Some("alice".into()),
                head_sha: SHA.into(),
                base_ref: Some("main".into()),
                updated_at: None
            }]
        );
        assert_eq!(second, first, "the 304 serves the rows the 200 did");
        let calls = std::fs::read_to_string(&log).unwrap();
        let calls: Vec<&str> = calls.lines().collect();
        assert_eq!(calls.len(), 2, "one request per tick for one page: {calls:?}");
        assert!(!calls[0].contains("If-None-Match"), "{calls:?}");
        assert!(calls[1].contains(r#"If-None-Match: W/"p1""#), "{calls:?}");

        // A listing that cannot be read lists nothing; it is not served
        // from the last one.
        std::fs::write(&down, "").unwrap();
        assert!(list_open(&gh, dir.path(), "o/r", ReadClass::Hygiene).is_empty());
    }

    /// A `gh` stand-in for the lane's three per-PR reads (#15877): the changed
    /// files page and the comment page answer `--include` requests with a
    /// `200` and an ETag, or a `304` when that ETag is presented; the head
    /// content answers a raw read behind an `--include` status block (#15893).
    /// A `fail` file fails the two listings, a `failraw` file the raw read.
    fn write_lane_gh(
        dir: &std::path::Path,
        files: &str,
        comments: &str,
    ) -> (std::path::PathBuf, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let log = dir.join("gh.log");
        std::fs::write(dir.join("files.json"), files).unwrap();
        std::fs::write(dir.join("comments.json"), comments).unwrap();
        std::fs::write(dir.join("head.txt"), "This record is ratified on merge.").unwrap();
        let script = format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> '{log}'
case "$*" in
  *'Accept: application/vnd.github.raw'*)
    if test -f '{failraw}'; then echo 'gh: Not Found (HTTP 404)' 1>&2; exit 1; fi
    printf 'HTTP/2.0 200 OK\r\n\r\n'; cat '{head}'; exit 0 ;;
esac
test "$1" = api && test "$2" = --include || exit 64
if test -f '{fail}'; then echo 'gh: Something went wrong (HTTP 502)' 1>&2; exit 1; fi
case "$3" in
  *'/pulls/7') printf 'HTTP/2.0 200 OK\r\n\r\n'; echo '{{"state":"open","head":{{"sha":"{SHA}"}},"base":{{"ref":"main"}}}}'; exit 0 ;;
  *'/pulls/7/files?per_page=100&page=1') etag=f1; body=files.json ;;
  *'/issues/7/comments?per_page=100&page=1') etag=c1; body=comments.json ;;
  *) exit 64 ;;
esac
case "$*" in
  *"If-None-Match: W/\"$etag\""*) printf 'HTTP/2.0 304 Not Modified\r\n\r\n'; exit 1 ;;
esac
printf 'HTTP/2.0 200 OK\r\nEtag: W/"%s"\r\n\r\n' "$etag"
cat "${{0%/*}}/$body"
"#,
            log = log.display(),
            fail = dir.join("fail").display(),
            failraw = dir.join("failraw").display(),
            head = dir.join("head.txt").display(),
        );
        let gh = dir.join("fake-lane-gh.sh");
        std::fs::write(&gh, script).unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        (gh, log)
    }

    /// A fixture trust policy: the fleet app and trusted associations.
    fn lane_policy() -> crate::comment_trust::TrustPolicy {
        crate::comment_trust::TrustPolicy::new(
            crate::forge_identity::FleetLogins::single("fleet-bot"),
            None,
            Vec::new(),
        )
    }

    /// Route this thread's `gh` through `program` under a healthy reader.
    fn lane_routing(
        dir: &std::path::Path,
        program: std::path::PathBuf,
    ) -> crate::gh_invocation::test_routing::Guard {
        use crate::forge_identity::{Placement, RouteDecision};
        use crate::gh_invocation::cwd_route::{CwdAnswer, DeriveEnv};
        use crate::gh_invocation::test_routing::{self, TestRouting};
        let reader = dir.join("reader");
        std::fs::create_dir(&reader).unwrap();
        test_routing::install_with_program(
            TestRouting {
                decision: RouteDecision::Reader {
                    dir: reader,
                    app_id: "fixture-reader".into(),
                    placement: Placement::Home,
                },
                env: DeriveEnv::default(),
                checkout: CwdAnswer::Unresolved,
            },
            program,
        )
    }

    /// #15877: each per-PR read is booked under its inventoried forge
    /// operation — charged on a cold read, `304` on a warm conditional one,
    /// failed when the forge fails — never `unknown`.
    #[cfg(unix)]
    #[test]
    fn the_per_pr_reads_are_booked_under_their_forge_operations() {
        use crate::claim_reconciliation::gh_call::forge_op_for;
        use crate::forge_call_stats::{ops, set_test_sink_dir, status_report, UNKNOWN_OPERATION};
        let dir = tempfile::tempdir().unwrap();
        let files = r#"[{"filename":"ratification/requests/a.md","status":"added"}]"#;
        let (program, _log) = write_lane_gh(dir.path(), files, "[]");
        let _routing = lane_routing(dir.path(), program);
        let policy = lane_policy();
        let source = GhPrSource::new(dir.path(), "o/r", &policy);
        let hold = ratification::Config::default();

        let sink = tempfile::tempdir().unwrap();
        set_test_sink_dir(Some(sink.path().to_path_buf()));
        // Cold: every read is charged.
        let cold = source.files(listed_revision(), &hold).expect("files");
        assert_eq!(cold[0].head_content.as_deref(), Some("This record is ratified on merge."));
        source.trusted_comments(7).expect("comments");
        // Warm: the conditional listings answer 304, serving what the 200 did;
        // the raw read is plain, so it is charged again.
        assert_eq!(source.files(listed_revision(), &hold).expect("files"), cold);
        source.trusted_comments(7).expect("comments");
        // Forced failures.
        std::fs::write(dir.path().join("fail"), "").unwrap();
        assert!(source
            .files(listed_revision(), &hold)
            .unwrap_err()
            .contains("502"));
        assert!(source.trusted_comments(7).unwrap_err().contains("502"));
        std::fs::remove_file(dir.path().join("fail")).unwrap();
        std::fs::write(dir.path().join("failraw"), "").unwrap();
        let unread = source
            .files(listed_revision(), &hold)
            .expect("the listing itself reads");
        assert!(unread[0].head_content.is_none(), "an unread file keeps no content");
        assert_eq!(
            source
                .read_failure(7, "ratification/requests/a.md")
                .as_deref(),
            Some("exit 1: gh: Not Found (HTTP 404)")
        );
        let report = status_report(chrono::Utc::now(), None);
        set_test_sink_dir(None);

        let operations = report.operations.expect("sink opted in on this thread");
        let rows: Vec<_> = operations.iter().collect();
        let row = |op: &str| {
            rows.iter()
                .find(|r| r.operation == op)
                .unwrap_or_else(|| panic!("no {op} row in {rows:?}"))
        };
        let counts = |op: &str| (row(op).ok, row(op).not_modified, row(op).error);
        // The `failraw` pass reads the listing again: a second 304.
        assert_eq!(counts("pr.diff-and-files"), (1, 2, 1), "files: cold 200, warm 304s, failed");
        assert_eq!(row("pr.diff-and-files").repo.as_deref(), Some("o/r"));
        assert_eq!(counts("comment.list"), (1, 1, 1), "comments: cold 200, warm 304, failed");
        assert_eq!(row("comment.list").repo.as_deref(), Some("o/r"));
        assert_eq!(
            counts("git.read-objects"),
            (2, 0, 1),
            "raw: plain charged reads (no conditional path), and a failure"
        );
        assert!(
            rows.iter().all(|r| r.operation != UNKNOWN_OPERATION),
            "an unattributed read: {rows:?}"
        );
        assert_eq!(counts("pr.view-state"), (3, 0, 0), "each successful list has a revision check");
        assert_eq!(rows.len(), 4, "exactly the four per-PR reads: {rows:?}");
        // The raw read is attributed by name, where the facade books it.
        assert_eq!(forge_op_for("ratification.raw"), Some(ops::GIT_READ_OBJECTS));
    }

    /// A `gh` stand-in for the lane's three remaining reads (#15912): the PR
    /// record (`GET pulls/{n}`), the pin's commit (`GET commits/{sha}`) and
    /// the repo's visibility (`GET repos/{o}/{r}`), plus the instruction
    /// content a resolved pin goes on to read. The record answers only an
    /// `--include` request, behind its status block (#17244); the commit and
    /// visibility reads are also behind one (#15893). A `fail` file fails
    /// them all.
    fn write_record_gh(dir: &std::path::Path) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(dir.join("instructions.md"), "Review the key.").unwrap();
        let script = format!(
            r#"#!/bin/sh
if test -f '{fail}'; then echo 'gh: Something went wrong (HTTP 502)' 1>&2; exit 1; fi
case "$*" in
  *'Accept: application/vnd.github.raw'*) printf 'HTTP/2.0 200 OK\r\n\r\n'; cat '{instructions}'; exit 0 ;;
esac
case "$*" in
  *repos/o/instructions/commits/{sha}*) printf 'HTTP/2.0 200 OK\r\n\r\n%s' '{sha}' ;;
  *'repos/o/r --jq .private') printf 'HTTP/2.0 200 OK\r\n\r\nfalse' ;;
  *repos/o/r/pulls/7)
    test "$2" = --include || exit 64
    printf 'HTTP/2.0 200 OK\r\n\r\n%s' '{{"head":{{"sha":"{sha}"}},"user":{{"login":"fixture-owner","type":"User"}},"author_association":"OWNER"}}'
    exit 0 ;;
  *) exit 64 ;;
esac
"#,
            fail = dir.join("fail").display(),
            instructions = dir.join("instructions.md").display(),
            sha = SHA,
        );
        let gh = dir.join("fake-record-gh.sh");
        std::fs::write(&gh, script).unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        gh
    }

    /// #15912: the PR record read, the pin's commit resolution and the repo
    /// visibility check are each booked under their inventoried forge
    /// operation — charged on success, failed when the forge fails — never
    /// `unknown`.
    #[cfg(unix)]
    #[test]
    fn the_remaining_reads_are_booked_under_their_forge_operations() {
        use super::super::ratification_dispatch::{GhInstructionSource, InstructionSource};
        use crate::forge_call_stats::{set_test_sink_dir, status_report, UNKNOWN_OPERATION};
        let dir = tempfile::tempdir().unwrap();
        let program = write_record_gh(dir.path());
        let _routing = lane_routing(dir.path(), program);
        let policy = lane_policy();
        let source = GhPrSource::new(dir.path(), "o/r", &policy);
        let instructions = GhInstructionSource { root: dir.path() };
        let pin = Pin {
            repo: "o/instructions".into(),
            path: "ratification/ee.md".into(),
            commit: SHA.into(),
        };

        let sink = tempfile::tempdir().unwrap();
        set_test_sink_dir(Some(sink.path().to_path_buf()));
        // Charged: every read answers.
        assert_eq!(source.pr_record(7).expect("record").head_sha, SHA);
        assert_eq!(instructions.fetch(&pin).expect("instructions"), "Review the key.");
        assert_eq!(instructions.repo_is_private("o/r"), Some(false));
        // Failed: the forge refuses each read.
        std::fs::write(dir.path().join("fail"), "").unwrap();
        assert!(source.pr_record(7).unwrap_err().contains("502"));
        assert!(instructions.fetch(&pin).unwrap_err().contains("502"));
        assert_eq!(
            instructions.repo_is_private("o/r"),
            None,
            "an unreadable visibility is not a guess"
        );
        let report = status_report(chrono::Utc::now(), None);
        set_test_sink_dir(None);

        let operations = report.operations.expect("sink opted in on this thread");
        let rows: Vec<_> = operations.iter().collect();
        let row = |op: &str| {
            rows.iter()
                .find(|r| r.operation == op)
                .unwrap_or_else(|| panic!("no {op} row in {rows:?}"))
        };
        let counts = |op: &str| (row(op).ok, row(op).not_modified, row(op).error);
        assert_eq!(counts("pr.view-state"), (1, 0, 1), "PR record: charged, then failed");
        assert_eq!(row("pr.view-state").repo.as_deref(), Some("o/r"));
        assert_eq!(
            counts("git.read-objects"),
            (2, 0, 1),
            "pin: its commit and the instruction content, then a failed resolution"
        );
        assert_eq!(row("git.read-objects").repo.as_deref(), Some("o/instructions"));
        assert_eq!(counts("repo.view"), (1, 0, 1), "visibility: charged, then failed");
        assert_eq!(row("repo.view").repo.as_deref(), Some("o/r"));
        assert!(
            rows.iter().all(|r| r.operation != UNKNOWN_OPERATION),
            "an unattributed read: {rows:?}"
        );
        assert_eq!(rows.len(), 3, "exactly the three reads: {rows:?}");
    }

    /// The status block a core read answers with under `--include`, as
    /// `printf` prints it: a `200` with the free rate-limit headers. A read's
    /// arm adds its own last header, if it has one, then the blank line
    /// before the body.
    const INCLUDED_200: &str = r"HTTP/2.0 200 OK\r\nX-Ratelimit-Resource: core\r\nX-Ratelimit-Limit: 15000\r\nX-Ratelimit-Remaining: 4446\r\nX-Ratelimit-Used: 10554\r\nX-Ratelimit-Reset: 1899999999\r\n";

    /// A `gh` stand-in for the lane's PR record and review-history reads
    /// (#17244), answering like the real one: a status block only when
    /// `--include` was asked for, then the body. The record is `pr.json`.
    /// Page 1 of the review history is `reviews-1.json`, every later page
    /// `reviews-2.json`; a page's `Link` header names the next page — page
    /// 1's unless a `last1` file exists, a later page's while an `endless`
    /// file exists. A `fail` file fails every read and a `fail2` file every page
    /// past the first, with gh's `502` diagnostic; a `bare` file leaves the
    /// status block off, and a `notfound` file answers `404` with a zero
    /// exit. Anything else is a refusal, so a read the test did not plan is
    /// loud. Returns the program and the log every argv was appended to.
    fn write_measured_gh(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let log = dir.join("gh.log");
        let script = format!(
            r#"printf '%s\n' "$*" >> '{log}'
if test -f '{fail}'; then echo 'gh: Something went wrong (HTTP 502)' 1>&2; exit 1; fi
test "$1" = api && test "$2" = --include || exit 64
if test -f '{notfound}'; then printf 'HTTP/2.0 404 Not Found\r\n\r\n{{"message":"Not Found"}}\n'; exit 0; fi
block() {{
  test -f '{bare}' || printf '{block}'
  test -z "$link" || printf 'Link: <https://api.github.com/repositories/7/pulls/7/reviews?per_page=100&page=2>; rel="next"\r\n'
  printf '\r\n'
}}
case "$3" in
  repos/o/r/pulls/7) block; cat '{pr}' ;;
  'repos/o/r/pulls/7/reviews?per_page=100&page=1') test -f '{last1}' || link=1; block; cat '{reviews1}' ;;
  'repos/o/r/pulls/7/reviews?per_page=100&page='*)
    test ! -f '{fail2}' || {{ echo 'gh: Something went wrong (HTTP 502)' 1>&2; exit 1; }}
    test ! -f '{endless}' || link=1
    block; cat '{reviews2}' ;;
  *) echo "unexpected: $*" 1>&2; exit 64 ;;
esac"#,
            log = log.display(),
            fail = dir.join("fail").display(),
            fail2 = dir.join("fail2").display(),
            bare = dir.join("bare").display(),
            notfound = dir.join("notfound").display(),
            last1 = dir.join("last1").display(),
            endless = dir.join("endless").display(),
            block = INCLUDED_200,
            pr = dir.join("pr.json").display(),
            reviews1 = dir.join("reviews-1.json").display(),
            reviews2 = dir.join("reviews-2.json").display(),
        );
        (crate::gh_invocation::test_support::stub(dir, "gh-measured", &script), log)
    }

    /// The sink lines a read booked: the `calls-` files of `sink`, as JSON.
    fn sink_lines(sink: &std::path::Path) -> Vec<serde_json::Value> {
        let mut lines = Vec::new();
        for entry in std::fs::read_dir(sink).unwrap().flatten() {
            if entry.file_name().to_string_lossy().starts_with("calls-") {
                let text = std::fs::read_to_string(entry.path()).unwrap();
                lines.extend(text.lines().map(|l| serde_json::from_str(l).unwrap()));
            }
        }
        lines
    }

    /// The row booked under `caller`.
    fn booked<'a>(lines: &'a [serde_json::Value], caller: &str) -> &'a serde_json::Value {
        lines
            .iter()
            .find(|l| l["c"] == caller)
            .unwrap_or_else(|| panic!("no {caller} row in {lines:?}"))
    }

    /// The row is `ok` under `operation` with the response's rate-limit
    /// headers: its status block was read, so `github-spend` books it
    /// charged, never `unmeasured`.
    fn assert_measured(row: &serde_json::Value, operation: &str) {
        assert_eq!((row["o"].as_str(), row["op"].as_str()), (Some("ok"), Some(operation)), "{row}");
        assert_eq!(
            (row["rem"].as_u64(), row["usd"].as_u64(), row["rst"].as_i64()),
            (Some(4446), Some(10554), Some(1_899_999_999)),
            "no rate-limit headers on the row: {row}"
        );
    }

    /// Run `read` over a [`write_measured_gh`] stub in `dir`, with the call
    /// sink on this thread: every argv the stub saw, and the rows booked.
    fn measured_reads(
        dir: &std::path::Path,
        read: impl FnOnce(&GhPrSource<'_>),
    ) -> (String, Vec<serde_json::Value>) {
        use crate::forge_call_stats::set_test_sink_dir;
        let (program, log) = write_measured_gh(dir);
        let _routing = lane_routing(dir, program);
        let policy = lane_policy();
        let source = GhPrSource::new(dir, "o/r", &policy);
        let sink = tempfile::tempdir().unwrap();
        set_test_sink_dir(Some(sink.path().to_path_buf()));
        read(&source);
        set_test_sink_dir(None);
        (std::fs::read_to_string(&log).unwrap_or_default(), sink_lines(sink.path()))
    }

    /// A formal review record as the REST listing reports it.
    fn review(id: u64) -> Value {
        json!({"id": id, "state": "APPROVED", "commit_id": SHA, "user": {"login": "fixture-owner"}})
    }

    /// #17244: the PR record read goes out as `gh api --include`, so the
    /// facade books it with its status and rate-limit headers — never the
    /// bare `ok` that `github-spend` reports as `unmeasured` — and the caller
    /// still gets the record: the head, and the author the trust policy reads.
    #[cfg(unix)]
    #[test]
    fn the_pr_record_read_is_booked_with_its_http_evidence() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pr.json"),
            json!({"head": {"sha": SHA}, "user": {"login": "alice", "type": "User"},
                   "author_association": "NONE"})
            .to_string(),
        )
        .unwrap();
        let (argv, lines) = measured_reads(dir.path(), |source| {
            let record = source.pr_record(7).expect("record");
            assert_eq!(record.head_sha, SHA);
            assert_eq!(record.author.login.as_deref(), Some("alice"));
        });
        assert_eq!(argv, "api --include repos/o/r/pulls/7\n");
        assert_eq!(lines.len(), 1, "one read, one row: {lines:?}");
        assert_measured(booked(&lines, "ratification.pr_head"), "pr.view-state");
    }

    /// #17244: the review history is read one `gh api --include` page at a
    /// time, so each page is booked with its own HTTP evidence — never the
    /// bare `ok` that `github-spend` reports as `unmeasured` — and a history
    /// that spans pages comes back whole, in the forge's order.
    #[cfg(unix)]
    #[test]
    fn the_review_history_is_booked_page_by_page_and_read_whole() {
        let dir = tempfile::tempdir().unwrap();
        // A full first page that names the next one, then a short last page.
        let page_one: Vec<_> = (1..=100).map(review).collect();
        std::fs::write(
            dir.path().join("reviews-1.json"),
            serde_json::to_string(&page_one).unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("reviews-2.json"),
            serde_json::to_string(&vec![review(101), review(102)]).unwrap(),
        )
        .unwrap();
        let (argv, lines) = measured_reads(dir.path(), |source| {
            let history = source.pr_reviews(7).expect("reviews");
            let ids: Vec<u64> = history.iter().map(|r| r["id"].as_u64().unwrap()).collect();
            assert_eq!(
                ids,
                (1..=102).collect::<Vec<_>>(),
                "every review of both pages, in the forge's order"
            );
        });
        assert_eq!(
            argv,
            "api --include repos/o/r/pulls/7/reviews?per_page=100&page=1\n\
             api --include repos/o/r/pulls/7/reviews?per_page=100&page=2\n"
        );
        let rows: Vec<_> = lines
            .iter()
            .filter(|l| l["c"] == "ratification.pr_reviews")
            .collect();
        assert_eq!((lines.len(), rows.len()), (2, 2), "one row per page: {lines:?}");
        for row in rows {
            assert_measured(row, "review.list-formal");
        }
    }

    /// #17858: a history longer than one tick's read budget is finished on
    /// later ticks; until then it is unread, never a shorter history.
    #[cfg(unix)]
    #[test]
    fn a_budgeted_review_walk_resumes_on_the_next_tick() {
        let dir = tempfile::tempdir().unwrap();
        let page_one: Vec<_> = (1..=100).map(review).collect();
        std::fs::write(
            dir.path().join("reviews-1.json"),
            serde_json::to_string(&page_one).unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("reviews-2.json"),
            serde_json::to_string(&vec![review(101)]).unwrap(),
        )
        .unwrap();
        let (argv, _) = measured_reads(dir.path(), |source| {
            let policy = lane_policy();
            let tick = || {
                let budget = std::cell::Cell::new(1);
                let read = GhPrSource::new(source.root, "o/r", &policy)
                    .with_page_budget(&budget)
                    .pr_reviews(7);
                read.map(|rows| rows.len())
            };
            let why = tick().unwrap_err();
            assert!(why.contains("read budget"), "{why}");
            assert_eq!(tick().expect("finished"), 101);
        });
        assert_eq!(
            argv,
            "api --include repos/o/r/pulls/7/reviews?per_page=100&page=1\n\
             api --include repos/o/r/pulls/7/reviews?per_page=100&page=2\n"
        );
    }

    #[test]
    fn a_budgeted_review_read_evicts_abandoned_walks_and_never_saves_empty_ones() {
        let dir = tempfile::tempdir().unwrap();
        let abandoned = (dir.path().to_path_buf(), "repos/o/r/pulls/6/reviews".to_string());
        let empty = (dir.path().to_path_buf(), "repos/o/r/pulls/7/reviews".to_string());
        partial_walks().insert(
            abandoned.clone(),
            PartialWalk {
                revision: None,
                started: std::time::Instant::now() - PARTIAL_WALK_TTL,
                pages: 1,
                rows: vec![review(1)],
            },
        );
        let policy = lane_policy();
        let budget = std::cell::Cell::new(0);
        let why = GhPrSource::new(dir.path(), "o/r", &policy)
            .with_page_budget(&budget)
            .pr_reviews(7)
            .unwrap_err();
        assert!(why.contains("read budget"), "{why}");
        // Inspect the map directly: reading through the cache would evict the
        // stale entry here and hide a failure to evict it on the previous read.
        let walks = partial_walks();
        assert!(!walks.contains_key(&abandoned));
        assert!(!walks.contains_key(&empty));
    }

    /// #17858: a row saved on an earlier tick can be dismissed before the
    /// walk ends, so a PR whose listing row moved is walked again from page 1.
    #[cfg(unix)]
    #[test]
    fn a_first_page_dismissal_between_budgeted_reads_restarts_the_walk() {
        let dir = tempfile::tempdir().unwrap();
        let page = dir.path().join("reviews-1.json");
        let mut rows: Vec<_> = (1..=100).map(review).collect();
        std::fs::write(&page, serde_json::to_string(&rows).unwrap()).unwrap();
        std::fs::write(
            dir.path().join("reviews-2.json"),
            serde_json::to_string(&vec![review(101)]).unwrap(),
        )
        .unwrap();
        measured_reads(dir.path(), |source| {
            let policy = lane_policy();
            let tick = |budget: usize, revision: &str| {
                let budget = std::cell::Cell::new(budget);
                GhPrSource::new(source.root, "o/r", &policy)
                    .with_page_budget(&budget)
                    .with_revision(Some(revision.to_string()))
                    .pr_reviews(7)
            };
            tick(1, "before").unwrap_err();
            rows[0]["state"] = "DISMISSED".into();
            std::fs::write(&page, serde_json::to_string(&rows).unwrap()).unwrap();
            let history = tick(2, "after").expect("finished");
            assert_eq!(history[0]["state"], "DISMISSED");
        });
    }

    /// #17244: the forge's `Link` header ends the walk, and a short page that
    /// names a next page does not — nor does a full page that names none,
    /// since a proxy may drop the header. Each case is `(rows on page 1,
    /// whether page 1 names the next, rows on page 2, pages read, reviews)`.
    #[cfg(unix)]
    #[test]
    fn the_review_walk_follows_the_link_header_and_never_stops_at_a_full_page() {
        for (first, named, second, pages, reviews) in [
            (3, false, 0, 1, 3),
            (100, false, 0, 2, 100),
            (3, true, 2, 2, 5),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let page = |n: usize| {
                serde_json::to_string(&(1..=n as u64).map(review).collect::<Vec<_>>()).unwrap()
            };
            std::fs::write(dir.path().join("reviews-1.json"), page(first)).unwrap();
            std::fs::write(dir.path().join("reviews-2.json"), page(second)).unwrap();
            if !named {
                std::fs::write(dir.path().join("last1"), "").unwrap();
            }
            let (argv, _) = measured_reads(dir.path(), |source| {
                assert_eq!(source.pr_reviews(7).expect("reviews").len(), reviews);
            });
            assert_eq!(argv.lines().count(), pages, "{first}/{named}/{second}: {argv}");
        }
    }

    /// #17244: a history whose every page names the next is a `Link` loop,
    /// not a listing. The walk stops at the page budget and the read is an
    /// error — never the pages it managed to read.
    #[cfg(unix)]
    #[test]
    fn a_review_history_that_never_ends_is_an_error_at_the_page_budget() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("reviews-1.json"), "[]").unwrap();
        std::fs::write(dir.path().join("reviews-2.json"), "[]").unwrap();
        std::fs::write(dir.path().join("endless"), "").unwrap();
        let (argv, _) = measured_reads(dir.path(), |source| {
            let why = source.pr_reviews(7).unwrap_err();
            assert!(why.contains("fills all 30 pages"), "{why}");
        });
        assert_eq!(argv.lines().count(), 30, "{argv}");
    }

    /// #17244: the walk keeps the deadline the one `--paginate` process had.
    /// With no time left it sends no page and is an error — never a shorter
    /// history.
    #[cfg(unix)]
    #[test]
    fn a_review_walk_out_of_time_sends_no_page_and_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("reviews-1.json"), "[]").unwrap();
        let (program, log) = write_measured_gh(dir.path());
        let _routing = lane_routing(dir.path(), program);
        let policy = lane_policy();
        let source = GhPrSource::new(dir.path(), "o/r", &policy);
        let why = source
            .listing_pages("repos/o/r/pulls/7/reviews", std::time::Instant::now())
            .unwrap_err();
        assert!(why.contains("outlived its"), "{why}");
        assert_eq!(std::fs::read_to_string(&log).unwrap_or_default(), "", "no page was sent");
    }

    /// #17244: both reads fail closed on an answer that is not a `2xx` status
    /// block followed by the body the read expects — a zero exit with no
    /// block to split, a non-`2xx` block, a malformed body, a `gh` failure —
    /// and a review history whose later page fails or does not parse is
    /// unread, never its first page alone.
    #[cfg(unix)]
    #[test]
    fn an_answer_that_is_not_a_2xx_block_and_its_body_fails_closed() {
        // (name, the stub file that makes it answer so, what each read says)
        for (name, file, said) in [
            ("bare", "bare", "no 2xx HTTP status block"),
            ("notfound", "notfound", "no 2xx HTTP status block"),
            ("fail", "fail", "502"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("pr.json"), "{}").unwrap();
            std::fs::write(dir.path().join("reviews-1.json"), "[]").unwrap();
            std::fs::write(dir.path().join(file), "").unwrap();
            measured_reads(dir.path(), |source| {
                let why = source.pr_record(7).unwrap_err();
                assert!(why.contains(said), "{name}, record: {why}");
                let why = source.pr_reviews(7).unwrap_err();
                assert!(why.contains(said), "{name}, reviews: {why}");
            });
        }

        // A malformed body: the record is not JSON, the listing not an array.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pr.json"), "{").unwrap();
        std::fs::write(dir.path().join("reviews-1.json"), "[{").unwrap();
        std::fs::write(dir.path().join("last1"), "").unwrap();
        measured_reads(dir.path(), |source| {
            assert!(source.pr_record(7).unwrap_err().contains("not valid JSON"));
            assert!(source.pr_reviews(7).unwrap_err().contains("did not parse"));
        });

        // A later page that fails, or that does not parse, loses the history.
        for (file, second, said) in [("fail2", "[]", "502"), ("", "[{", "did not parse")] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(
                dir.path().join("reviews-1.json"),
                serde_json::to_string(&vec![review(1)]).unwrap(),
            )
            .unwrap();
            std::fs::write(dir.path().join("reviews-2.json"), second).unwrap();
            if !file.is_empty() {
                std::fs::write(dir.path().join(file), "").unwrap();
            }
            let (argv, _) = measured_reads(dir.path(), |source| {
                let why = source.pr_reviews(7).unwrap_err();
                assert!(why.contains(said), "{file}: {why}");
            });
            assert_eq!(argv.lines().count(), 2, "the walk reached the second page: {argv}");
        }
    }

    /// A `gh` stand-in for every read the lane and the status report make
    /// (#15928): the open-PR listing, PR 7's changed files and its comment
    /// page (`--include`, each with its ETag), the head content of a
    /// candidate file, the PR's record and its review history — the last two
    /// only under `--include`, behind a status block (#17244). Anything else
    /// is a refusal, so a read the test did not plan is loud. A pass that
    /// dispatches (#16859) also reads a pin's commit and the target repo's
    /// visibility, and its instruction pins are answered by the raw case —
    /// those three behind an `--include` status block (#15893).
    fn write_pass_gh(dir: &std::path::Path, comments: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(
            dir.join("listing.json"),
            format!(
                r#"[{{"number":7,"state":"open","user":{{"login":"alice"}},"head":{{"sha":"{SHA}"}},"base":{{"ref":"main"}}}}]"#
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join("files.json"),
            r#"[{"filename":"ratification/requests/a.md","status":"added"}]"#,
        )
        .unwrap();
        std::fs::write(dir.join("comments.json"), comments).unwrap();
        std::fs::write(dir.join("head.txt"), "This record is ratified on merge.").unwrap();
        std::fs::write(
            dir.join("pr.json"),
            json!({
                "state": "open", "head": {"sha": SHA}, "user": {"login": "alice", "type": "User"},
                "author_association": "NONE", "base": {"ref": "main"}
            })
            .to_string(),
        )
        .unwrap();
        let script = format!(
            r#"#!/bin/sh
case "$*" in
  *'Accept: application/vnd.github.raw'*) printf 'HTTP/2.0 200 OK\r\n\r\n'; cat '{head}'; exit 0 ;;
  *'pulls?state=open'*) etag=p1; body=listing.json ;;
  *'/pulls/7/files?'*) body=files.json; etag=$(cksum < "${{0%/*}}/$body" | cut -d' ' -f1) ;;
  *'/issues/7/comments?'*) etag=c1; body=comments.json ;;
  *repos/o/r/pulls/7/reviews*) test "$2" = --include || exit 64; printf 'HTTP/2.0 200 OK\r\n\r\n[]'; exit 0 ;;
  *'/commits/'*) printf 'HTTP/2.0 200 OK\r\n\r\n%s' '{sha}'; exit 0 ;;
  *'repos/o/r --jq .private') printf 'HTTP/2.0 200 OK\r\n\r\nfalse'; exit 0 ;;
  *repos/o/r/pulls/7)
    test "$2" = --include || exit 64
    if test -f "${{0%/*}}/pr-unavailable"; then echo 'gh: Service Unavailable (HTTP 503)' >&2; exit 1; fi
    printf 'HTTP/2.0 200 OK\r\n\r\n'; cat "${{0%/*}}/pr.json"
    exit 0 ;;
  *) echo "unexpected: $*" 1>&2; exit 64 ;;
esac
case "$*" in
  *"If-None-Match: W/\"$etag\""*) printf 'HTTP/2.0 304 Not Modified\r\n\r\n'; exit 1 ;;
esac
printf 'HTTP/2.0 200 OK\r\nEtag: W/"%s"\r\n\r\n' "$etag"
cat "${{0%/*}}/$body"
"#,
            head = dir.join("head.txt").display(),
            sha = SHA,
        );
        let gh = dir.join("fake-pass-gh.sh");
        std::fs::write(&gh, script).unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        gh
    }

    /// Every reader at its headroom reserve: the router's answer to a
    /// deferrable read it sheds before any request.
    fn readers_at_reserve() -> crate::forge_identity::RouteDecision {
        use crate::forge_identity::{ExhaustCause, RouteDecision};
        RouteDecision::Exhausted {
            until: std::time::SystemTime::now() + std::time::Duration::from_secs(900),
            cause: ExhaustCause::Budget,
        }
    }

    /// A fixture reader directory under `dir`, as a router hands it out.
    fn fixture_reader(dir: &std::path::Path) -> crate::forge_identity::RouteDecision {
        use crate::forge_identity::{Placement, RouteDecision};
        let reader = dir.join("reader");
        std::fs::create_dir_all(&reader).unwrap();
        RouteDecision::Reader {
            dir: reader,
            app_id: "fixture-reader".into(),
            placement: Placement::Home,
        }
    }

    /// #15928: every read the background lane makes is a `Hygiene` read, so
    /// the router sheds it at the headroom reserve, and every shed read fails
    /// closed at the source: the listing is no listing, the file list and the
    /// comment history are an error (never an empty one), and a shed head
    /// content leaves its file unread. `ratification-lane status` reads the
    /// same endpoints as `Gate` ([`the_status_report_reads_route_as_gate`]).
    #[cfg(unix)]
    #[test]
    fn the_background_lane_reads_route_as_hygiene_and_fail_closed_when_shed() {
        use crate::forge_etag_store as store;
        use crate::forge_identity::{ReadClass, RouteRequest};
        use crate::gh_invocation::cwd_route::{CwdAnswer, DeriveEnv};
        use crate::gh_invocation::test_routing::{self, TestRouting};
        use std::cell::RefCell;
        use std::rc::Rc;
        let dir = tempfile::tempdir().unwrap();
        let program = write_pass_gh(dir.path(), "[]");
        let hold = ratification::Config::default();
        // The source as the tick builds it (#15928).
        let policy = lane_policy();
        let source =
            GhPrSource::new(dir.path(), "o/r", &policy).with_read_class(ReadClass::Hygiene);
        assert_eq!(source.read_class(), ReadClass::Hygiene);

        // Every conditional read is shed by the router, which records the
        // class each one asked for.
        let routed: Rc<RefCell<Vec<(String, ReadClass)>>> = Rc::new(RefCell::new(Vec::new()));
        let recorder = routed.clone();
        let _store = store::install_test_route(move |req: &RouteRequest<'_>| {
            recorder
                .borrow_mut()
                .push((req.affinity_key.unwrap_or_default().to_string(), req.class));
            readers_at_reserve()
        });
        assert!(source.open_prs().is_empty(), "a shed listing is no listing");
        assert!(source
            .files(listed_revision(), &hold)
            .unwrap_err()
            .contains("could not be read"));
        assert!(source
            .trusted_comments(7)
            .unwrap_err()
            .contains("could not be read"));
        {
            let routed = routed.borrow();
            let class_of = |needle: &str| {
                routed
                    .iter()
                    .find(|(url, _)| url.contains(needle))
                    .map(|(_, class)| *class)
            };
            assert_eq!(routed.len(), 3, "one route per read: {routed:?}");
            assert_eq!(class_of("pulls?state=open"), Some(ReadClass::Hygiene), "{routed:?}");
            assert_eq!(class_of("/pulls/7/files"), Some(ReadClass::Hygiene), "{routed:?}");
            assert_eq!(class_of("/issues/7/comments"), Some(ReadClass::Hygiene), "{routed:?}");
        }
        drop(_store);

        // The head content is a plain read: the fixture reader serves the
        // file list, the router sheds the raw read, asked as Hygiene.
        let fixture = fixture_reader(dir.path());
        let _store = store::install_test_route(move |_| fixture.clone());
        let _facade = test_routing::install_with_program(
            TestRouting {
                decision: readers_at_reserve(),
                env: DeriveEnv::default(),
                checkout: CwdAnswer::Sole("o/r".into()),
            },
            program,
        );
        let why = source.files(listed_revision(), &hold).unwrap_err();
        assert!(why.contains("loom-shed"), "{why}");
        let why = source
            .read_failure(7, "ratification/requests/a.md")
            .unwrap();
        assert!(why.contains("loom-shed"), "{why}");
        let shed: Vec<_> = test_routing::seen()
            .into_iter()
            .filter(|s| s.shed)
            .collect();
        let ops: Vec<_> = shed.iter().map(|s| (s.op, s.class)).collect();
        assert_eq!(
            ops,
            [
                ("ratification.raw", ReadClass::Hygiene),
                ("ratification.pr_head", ReadClass::Hygiene)
            ]
        );
    }

    /// #15928: `ratification-lane status` reads through `GhPrSource::new`,
    /// and every read of that report is a `Gate` read the router never sheds
    /// at the headroom reserve — an operator's verdict rests on the report —
    /// whatever class the lane's own source carries.
    #[cfg(unix)]
    #[test]
    fn the_status_report_reads_route_as_gate() {
        use crate::forge_etag_store as store;
        use crate::forge_identity::{ReadClass, RouteRequest};
        use crate::gh_invocation::cwd_route::{CwdAnswer, DeriveEnv};
        use crate::gh_invocation::test_routing::{self, TestRouting};
        use std::cell::RefCell;
        use std::rc::Rc;
        let dir = tempfile::tempdir().unwrap();
        let program = write_pass_gh(dir.path(), "[]");
        let fixture = fixture_reader(dir.path());
        let routed: Rc<RefCell<Vec<ReadClass>>> = Rc::new(RefCell::new(Vec::new()));
        let recorder = routed.clone();
        let _store = store::install_test_route(move |req: &RouteRequest<'_>| {
            recorder.borrow_mut().push(req.class);
            fixture.clone()
        });
        let _facade = test_routing::install_with_program(
            TestRouting {
                decision: fixture_reader(dir.path()),
                env: DeriveEnv::default(),
                checkout: CwdAnswer::Unresolved,
            },
            program,
        );
        let policy = lane_policy();
        let source = GhPrSource::new(dir.path(), "o/r", &policy);
        assert_eq!(source.read_class(), ReadClass::Gate, "the default is the report's class");
        assert_eq!(source.pr_record(7).unwrap().head_sha, SHA);
        assert!(source.marker_comments(7).unwrap().is_empty());
        assert!(source.pr_reviews(7).unwrap().is_empty());
        assert_eq!(*routed.borrow(), [ReadClass::Gate], "the comment page asked for a Gate route");
        let seen = test_routing::seen();
        assert!(seen.iter().all(|s| s.class == ReadClass::Gate && !s.shed), "{seen:?}");
        let mut ops: Vec<_> = seen.iter().map(|s| s.op).collect();
        ops.sort_unstable();
        ops.dedup();
        assert_eq!(
            ops,
            [
                "ratification.pr_comments",
                "ratification.pr_head",
                "ratification.pr_reviews"
            ]
        );

        let files = source
            .files(listed_revision(), &ratification::Config::default())
            .unwrap();
        assert_eq!(files[0].head_content.as_deref(), Some("This record is ratified on merge."));
        assert_eq!(*routed.borrow(), [ReadClass::Gate; 2], "status comment and file pages");
        let raw: Vec<_> = test_routing::seen()
            .into_iter()
            .filter(|s| s.op == "ratification.raw")
            .collect();
        assert_eq!(raw.len(), 1, "{raw:?}");
        assert_eq!(raw[0].class, ReadClass::Gate);
        assert!(!raw[0].shed);
    }

    fn enable_status_lane(root: &std::path::Path) {
        std::fs::create_dir(root.join(".loom")).unwrap();
        std::fs::write(
            root.join(".loom/config.json"),
            json!({
                "ratificationLane": {
                    "enabled": true,
                    "ee": {"repo":"o/ee","path":"i.md","commit": SHA},
                    "market": {"repo":"o/mk","path":"i.md","commit": SHA}
                }
            })
            .to_string(),
        )
        .unwrap();
    }

    fn init_status_checkout(root: &std::path::Path, nwo: &str) {
        use crate::test_git_helpers::run;
        run(root, &["init", "-q"]);
        run(
            root,
            &[
                "remote",
                "add",
                "origin",
                &format!("https://github.com/{nwo}.git"),
            ],
        );
    }

    #[cfg(unix)]
    #[test]
    fn status_from_a_linked_worktree_uses_the_primary_config_and_attempts() {
        use super::super::ratification_attempts::{self, AttemptRecord, Ledger};
        use crate::cli::ratification_lane_cmd::status_from_cwd;
        use crate::git_utils::git_run;

        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().join("primary checkout");
        let linked = dir.path().join("linked checkout");
        std::fs::create_dir(&primary).unwrap();
        let git = |args: &[&str]| {
            let out = git_run(&primary, args).unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init"]);
        git(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
            "commit",
            "--allow-empty",
            "--no-gpg-sign",
            "-m",
            "fixture",
        ]);
        git(&["remote", "add", "origin", "https://github.com/o/r.git"]);
        git(&["worktree", "add", "--detach", linked.to_str().unwrap()]);
        let subdir = linked.join("src");
        std::fs::create_dir(&subdir).unwrap();

        let program = write_pass_gh(&primary, "[]");
        enable_status_lane(&primary);
        std::fs::create_dir(primary.join(".loom-local")).unwrap();
        std::fs::rename(primary.join(".loom/config.json"), primary.join(".loom-local/local.json"))
            .unwrap();
        let mut ledger = Ledger::default();
        for _ in 0..ratification_attempts::MAX_COUNTED_ATTEMPTS_PER_WINDOW {
            ledger.record(AttemptRecord {
                repo: "o/r".into(),
                pr: 7,
                head_sha: SHA.into(),
                key: "ee".into(),
                class: "output_missing".into(),
                at: chrono::Utc::now(),
            });
        }
        ratification_attempts::save(&ratification_attempts::ledger_path(&primary), &ledger)
            .unwrap();

        let _routing = lane_routing(&primary, program);
        let reader = fixture_reader(&primary);
        let _store = crate::forge_etag_store::install_test_route(move |_| reader.clone());
        let expected = status_from_cwd(&primary, None, 7).unwrap();
        assert!(expected.contains("LANE: ELIGIBLE"), "{expected}");
        assert!(expected.contains("ee: CAPPED") && expected.contains("3/3"), "{expected}");
        for cwd in [&linked, &subdir] {
            assert_eq!(status_from_cwd(cwd, None, 7).unwrap(), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn status_for_an_explicit_repo_uses_its_workspace_or_reports_unknown() {
        use crate::cli::ratification_lane_cmd::status_from_cwd;
        use crate::workspace_registry::REGISTRY_PATH_ENV;

        let caller = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        init_status_checkout(caller.path(), "o/caller");
        init_status_checkout(target.path(), "o/r");
        enable_status_lane(caller.path());
        let registry = caller.path().join("workspaces.json");
        let _env = crate::env_test_support::EnvGuard::set(REGISTRY_PATH_ENV, &registry);

        // Only the invoking checkout trusts this account. Its marker must
        // not satisfy a key for the requested repository.
        let config = caller.path().join(".loom/config.json");
        let mut settings: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
        settings["forge"] = json!({"trustedCommenters": ["caller-reviewer"]});
        std::fs::write(config, settings.to_string()).unwrap();
        let comments = json!([{
            "id": 11, "user": {"login":"caller-reviewer", "type":"User"}, "author_association":"NONE",
            "created_at":"2026-12-18T12:00:00Z", "html_url":"https://example.test/comment/11",
            "body":format!("<!-- ratify:key=ee sha={SHA} -->")
        }, {
            "id": 12, "user": {"login":"loom-fleet-dispatch[bot]", "type":"Bot"}, "author_association":"NONE",
            "created_at":"2026-12-18T12:01:00Z", "html_url":"https://example.test/comment/12",
            "body":format!("<!-- RATIFY-KEY: market verdict=competitive block=o/r#7 sha={SHA} reviewer=review-session date=2026-12-18 -->")
        }]);
        let gh = write_pass_gh(caller.path(), &comments.to_string());
        let _routing = lane_routing(caller.path(), gh);
        let reader = fixture_reader(caller.path());
        let _store = crate::forge_etag_store::install_test_route(move |_| reader.clone());
        let report = || status_from_cwd(caller.path(), Some("o/r"), 7).unwrap();

        let unknown = report();
        assert!(unknown.contains("LANE: unknown — workspace configuration for o/r"), "{unknown}");
        assert!(
            unknown.contains("ee: MISSING") && unknown.contains("market: effective"),
            "{unknown}"
        );
        assert!(unknown.contains("GATE: UNKNOWN"), "{unknown}");
        assert!(!unknown.contains("GATE: HOLD"), "{unknown}");
        assert!(unknown.contains("target workspace ledger unavailable"), "{unknown}");

        std::fs::write(&registry, json!({"workspaces":[{"root":target.path()}]}).to_string())
            .unwrap();
        let from_target = status_from_cwd(target.path(), None, 7).unwrap();
        assert!(from_target.contains("LANE: off"), "{from_target}");
        assert!(from_target.contains("ee: MISSING"), "{from_target}");
        assert_eq!(report(), from_target);
        assert_eq!(status_from_cwd(caller.path(), Some("O/R"), 7).unwrap(), from_target);
    }

    #[cfg(unix)]
    #[test]
    fn status_matches_completed_keys_and_attempts_across_repo_casing() {
        use crate::cli::ratification_lane_cmd::status_from_cwd;
        use crate::role_runner::ratification_attempts::{AttemptRecord, Ledger};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        init_status_checkout(root, "o/r");
        enable_status_lane(root);
        let comments = json!([{
            "id": 11, "user": {"login":"ee-reviewer", "type":"User"}, "author_association":"MEMBER",
            "created_at":"2026-12-18T12:00:00Z", "html_url":"https://example.test/comment/11",
            "body":format!("<!-- RATIFY-KEY: ee verdict=approve block=O/r#7 sha={SHA} reviewer=ee-session date=2026-12-18 -->")
        }, {
            "id": 12, "user": {"login":"market-reviewer", "type":"User"}, "author_association":"MEMBER",
            "created_at":"2026-12-18T12:01:00Z", "html_url":"https://example.test/comment/12",
            "body":format!("<!-- RATIFY-KEY: market verdict=competitive block=o/R#7 sha={SHA} reviewer=market-session date=2026-12-18 -->")
        }]);
        let mut ledger = Ledger::default();
        let now = chrono::Utc::now();
        for (repo, seconds_ago) in ["o/R", "O/r", "O/R"].into_iter().zip(0..) {
            ledger.record(AttemptRecord {
                repo: repo.into(),
                pr: 7,
                head_sha: SHA.into(),
                key: "ee".into(),
                class: "output_missing".into(),
                at: now - chrono::TimeDelta::seconds(seconds_ago),
            });
        }
        ratification_attempts::save(&ratification_attempts::ledger_path(root), &ledger).unwrap();

        let gh = write_pass_gh(root, &comments.to_string());
        let _routing = lane_routing(root, gh);
        let reader = fixture_reader(root);
        let _store = crate::forge_etag_store::install_test_route(move |_| reader.clone());

        let report = status_from_cwd(root, Some("o/r"), 7).unwrap();
        assert!(report.contains("GATE: PASS"), "{report}");
        assert!(report.contains("ee: CAPPED") && report.contains("3/3"), "{report}");
        assert!(!report.contains("LANE:"), "{report}");
        assert_eq!(status_from_cwd(root, Some("O/R"), 7).unwrap(), report);
    }

    #[cfg(unix)]
    #[test]
    fn a_head_without_a_listed_author_gets_the_same_decision_as_status() {
        use crate::cli::ratification_lane_cmd::status_from_cwd;

        let declaring = "Status: Proposed.\n\nMerging the PR that carries this record ratifies it with the operator's consent.";
        let deferred = "Status: PARTIALLY RATIFIED.\n\nRatification is a separate, operator-approved PR that flips this status line. Both independent reviews are required before that later PR merges.";
        for (head, body, token, row) in [
            (SHA, declaring, "eligible", "selection would dispatch: ee, market"),
            (
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                deferred,
                "clear",
                "LANE: not eligible",
            ),
            (
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "Status: Proposed. On merge, this PR ratifies the record with the operator's sign-off.",
                "eligible",
                "selection would dispatch: ee, market",
            ),
            (
                "cccccccccccccccccccccccccccccccccccccccc",
                "Status: Partially Ratified. Ratification is a separate, operator-approved PR that flips this status line. The remaining rows are ratified when that later PR is merged.",
                "clear",
                "LANE: not eligible",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            init_status_checkout(root, "o/r");
            enable_status_lane(root);
            let gh = write_pass_gh(root, "[]");
            let pr = json!({"number":7, "state":"open", "user":null, "head":{"sha":head}, "base":{"ref":"main"}});
            std::fs::write(root.join("pr.json"), pr.to_string()).unwrap();
            std::fs::write(root.join("listing.json"), json!([pr]).to_string()).unwrap();
            std::fs::write(root.join("head.txt"), body).unwrap();
            let _routing = lane_routing(root, gh);
            let reader = fixture_reader(root);
            let _store = crate::forge_etag_store::install_test_route(move |_| reader.clone());
            let policy = lane_policy();
            let source = GhPrSource::new(root, "o/r", &policy).with_read_class(ReadClass::Hygiene);
            let found = find_candidates_decided(&enabled(), None, &source);
            assert_eq!(found.decisions.len(), 1);
            let decision = &found.decisions[0];
            assert_eq!(
                (decision.pr, decision.head_sha.as_str(), decision.token()),
                (7, head, token)
            );
            assert_eq!(
                (found.selections.len(), found.unreadable),
                (usize::from(token == "eligible"), 0)
            );
            let report = status_from_cwd(root, None, 7).unwrap();
            assert!(report.contains("PR author: unknown") && report.contains(row), "{report}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn status_uses_one_comment_snapshot_and_only_selects_open_prs() {
        use crate::cli::ratification_lane_cmd::status_report;
        use crate::forge_etag_store;
        use std::cell::RefCell;
        use std::rc::Rc;

        // The gate, request row and lane row all describe the same history.
        // Count requests even when the conditional reader answers from cache.
        let request = json!({
            "id": 11, "user": {"login": "alice", "type": "User"}, "author_association": "OWNER",
            "created_at": "2026-12-18T12:00:00Z", "html_url": "https://example.test/comment/11",
            "body": format!("<!-- loom:ratification-key-request head={SHA} key=ee -->")
        });
        for state in ["open", "closed"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            init_status_checkout(root, "o/r");
            let program = write_pass_gh(root, &json!([request]).to_string());
            enable_status_lane(root);
            std::fs::write(
                root.join("pr.json"),
                json!({"state":state, "head":{"sha":SHA}}).to_string(),
            )
            .unwrap();
            if state == "open" {
                // A detector-clear PR can only dispatch the requested key.
                std::fs::write(root.join("files.json"), "[]").unwrap();
            }
            let _routing = lane_routing(root, program);
            let reader = fixture_reader(root);
            let reads = Rc::new(RefCell::new(Vec::new()));
            let recorded = reads.clone();
            let _store = forge_etag_store::install_test_route(move |req| {
                recorded
                    .borrow_mut()
                    .push(req.affinity_key.unwrap_or_default().to_owned());
                reader.clone()
            });
            let report = status_report(root, "o/r", 7).unwrap();
            let reads = reads.borrow();
            assert_eq!(
                reads
                    .iter()
                    .filter(|url| url.contains("/issues/7/comments"))
                    .count(),
                1,
                "{reads:?}"
            );
            assert!(
                report.contains("ee: MISSING") && report.contains("market: MISSING"),
                "{report}"
            );
            assert!(report.contains("pending"), "{report}");
            if state == "open" {
                assert!(report.contains("selection would dispatch: ee."), "{report}");
                assert!(report.contains("LANE: ELIGIBLE — an operator requested"), "{report}");
            } else {
                assert!(
                    report.contains("LANE: not eligible — the lane selects only open PRs"),
                    "{report}"
                );
                assert!(reads.iter().all(|url| !url.contains("/pulls/7/files")), "{reads:?}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn status_requires_a_verified_open_revision_after_the_file_read() {
        use crate::cli::ratification_lane_cmd::status_report;

        for (state, head, unavailable, reason) in [
            ("open", SHA, false, "LANE: ELIGIBLE"),
            ("closed", SHA, false, "PR #7 is closed"),
            ("open", SHA, true, "503"),
            ("open", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", false, "head moved"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let program = write_pass_gh(root, "[]");
            init_status_checkout(root, "o/r");
            enable_status_lane(root);
            let _routing = lane_routing(root, program);
            let reader = fixture_reader(root);
            let path = root.to_owned();
            let _store = crate::forge_etag_store::install_test_route(move |req| {
                if req.affinity_key.is_some_and(|url| url.contains("/files?")) {
                    std::fs::write(
                        path.join("pr.json"),
                        json!({
                            "state":state, "head":{"sha":head}, "base":{"ref":"main"}
                        })
                        .to_string(),
                    )
                    .unwrap();
                    if unavailable {
                        std::fs::write(path.join("pr-unavailable"), "").unwrap();
                    }
                }
                reader.clone()
            });
            let report = status_report(root, "o/r", 7).unwrap();
            let row = report
                .lines()
                .find(|line| line.starts_with("LANE:"))
                .unwrap();
            assert!(row.contains(reason), "{row}");
            if reason != "LANE: ELIGIBLE" {
                assert!(row.starts_with("LANE: unknown"), "{row}");
            }
            assert!(
                report.contains("GATE: HOLD") && report.contains("Attempts on this host"),
                "{report}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_unverified_file_list_neither_selects_nor_settles_the_listed_revision() {
        use crate::role_runner::ratification_settled::Remembered;
        for (head, base, unavailable) in [
            ("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "main", false),
            (SHA, "release", false),
            (SHA, "main", true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let program = write_pass_gh(root, "[]");
            let _routing = lane_routing(root, program);
            let reader = fixture_reader(root);
            let _store = crate::forge_etag_store::install_test_route(move |_| reader.clone());
            let policy = lane_policy();
            let source = GhPrSource::new(root, "o/r", &policy).with_read_class(ReadClass::Hygiene);
            let memory = std::sync::Mutex::new(LaneMemory::default());
            let tick = || {
                let apps = ReviewApps::default();
                let prs = Remembered::new(&source, &memory, "o/r", None, &chrono::Utc::now, &apps);
                find_candidates_decided(&enabled(), None, &prs)
            };
            let declaring = std::fs::read(root.join("files.json")).unwrap();
            let original = std::fs::read(root.join("pr.json")).unwrap();
            std::fs::write(
                root.join("files.json"),
                r#"[{"filename":"src/lib.rs","status":"modified"}]"#,
            )
            .unwrap();
            std::fs::write(
                root.join("pr.json"),
                json!({
                    "state":"open", "head":{"sha":head}, "base":{"ref":base}
                })
                .to_string(),
            )
            .unwrap();
            if unavailable {
                std::fs::write(root.join("pr-unavailable"), "").unwrap();
            }
            let first = tick();
            assert_eq!(first.decisions[0].head_sha, SHA);
            assert_eq!(first.decisions[0].outcome, Outcome::Unreadable(Unread::Files));
            assert!(first.selections.is_empty());
            assert!(memory.lock().unwrap().settled.is_empty());

            // The listed revision returns. The foreign code-only list must
            // not suppress this head's declaration on the next tick.
            std::fs::write(root.join("files.json"), declaring).unwrap();
            std::fs::write(root.join("pr.json"), original).unwrap();
            if unavailable {
                std::fs::remove_file(root.join("pr-unavailable")).unwrap();
            }
            let next = tick();
            assert!(
                matches!(&next.selections[..], [Selection::Candidate { head_sha, missing, .. }]
                if head_sha == SHA && missing == &[Key::Ee, Key::Market]),
                "{next:?}"
            );

            // The verified Hold reuses its files. A fresh record is needed
            // only alongside a fresh file list.
            std::fs::write(root.join("pr-unavailable"), "").unwrap();
            let reads = crate::gh_invocation::test_routing::seen().len();
            assert_eq!(tick().selections, next.selections);
            assert!(crate::gh_invocation::test_routing::seen()[reads..]
                .iter()
                .all(|s| !matches!(
                    s.op,
                    "ratification.pr_files" | "ratification.pr_head" | "ratification.raw"
                )));
        }
    }

    /// #15928: a shed read is an unread one, however far a pass gets before
    /// the router sheds. It selects nothing from what it could not read,
    /// counts the PR unread, launches and posts nothing, and keeps no verdict
    /// it did not positively read: a shed listing forgets nothing, a shed
    /// file list or head content settles nothing, and a shed comment history
    /// never completes a key. The last row is the same pass with nothing
    /// shed, for contrast.
    #[cfg(unix)]
    #[test]
    fn a_shed_read_fails_closed_and_settles_nothing() {
        use super::super::ratification_dispatch::GhInstructionSource;
        use crate::forge_etag_store as store;
        use crate::forge_identity::{ReadClass, RouteRequest};
        use crate::gh_invocation::cwd_route::{CwdAnswer, DeriveEnv};
        use crate::gh_invocation::test_routing::{self, TestRouting};
        use crate::role_runner::ratification_attempts::lock;
        use crate::role_runner::ratification_settled::{PrAt, Recall};
        use crate::role_runner::{RoleInvocationRunner, RoleTickOutcome};
        struct NoSink;
        impl CommentSink for NoSink {
            fn post(&self, _pr: u64, _body: &str) -> Result<(), String> {
                panic!("a pass that could not read the PR posts nothing")
            }
        }
        struct NoRunner;
        impl RoleInvocationRunner for NoRunner {
            fn invoke(&mut self, _role: &str, _prompt: &str) -> RoleTickOutcome {
                panic!("a pass that could not read the PR launches nothing")
            }
        }
        fn at(head: &str) -> PrAt<'_> {
            PrAt {
                repo: "o/r",
                pr: 7,
                head_sha: head,
                base_ref: Some("main"),
            }
        }
        let both_keys = json!([
            {"id": 1, "created_at": "2026-11-20T19:00:00Z", "html_url": "u1",
             "user":{"login":"fixture-owner","type":"User"}, "author_association":"OWNER",
             "body": format!("<!-- ratify:key=ee sha={SHA} -->")},
            {"id": 2, "created_at": "2026-11-20T19:01:00Z", "html_url": "u2",
             "user":{"login":"fixture-owner","type":"User"}, "author_association":"OWNER",
             "body": format!("<!-- ratify:key=market sha={SHA} -->")}
        ])
        .to_string();
        let cfg = enabled();
        let hold = cfg.hold.clone();
        // (name, the conditional read the router sheds, whether the head
        // content is shed, a verdict an earlier tick settled, what the pass
        // reads and counts unread, what memory answers afterwards, and how
        // many verdicts it keeps).
        for (name, shed_conditional, raw_shed, seeded, reads, unreadable, recall, kept) in [
            ("listing shed", Some("pulls?state=open"), false, true, 0, 0, Recall::Clear, 1),
            ("files shed", Some("/files?"), false, false, 1, 1, Recall::Unknown, 0),
            ("head content shed", None, true, false, 1, 1, Recall::Unknown, 0),
            (
                "comments shed",
                Some("/comments?"),
                false,
                false,
                1,
                1,
                Recall::Hold(Vec::new()),
                1,
            ),
            ("nothing shed", None, false, false, 1, 0, Recall::Complete, 1),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let program = write_pass_gh(dir.path(), &both_keys);
            let memory = std::sync::Mutex::new(LaneMemory::default());
            if seeded {
                let mut memo = lock(&memory);
                assert!(memo.settled.settle(
                    &at(SHA),
                    &hold,
                    &[file("src/lib.rs", "fn main(){}")],
                    chrono::Utc::now()
                ));
            }
            let fixture = fixture_reader(dir.path());
            let _store = store::install_test_route(move |req: &RouteRequest<'_>| {
                let shed = shed_conditional
                    .is_some_and(|needle| req.affinity_key.is_some_and(|url| url.contains(needle)));
                if shed {
                    readers_at_reserve()
                } else {
                    fixture.clone()
                }
            });
            let routing = TestRouting {
                decision: if raw_shed {
                    readers_at_reserve()
                } else {
                    fixture_reader(dir.path())
                },
                env: DeriveEnv::default(),
                checkout: CwdAnswer::Sole("o/r".into()),
            };
            let _facade = test_routing::install_with_program(routing, program);
            let policy = lane_policy();
            let source =
                GhPrSource::new(dir.path(), "o/r", &policy).with_read_class(ReadClass::Hygiene);
            let instructions = GhInstructionSource { root: dir.path() };
            let pass = run_lane_stats_with(
                &cfg,
                None,
                "o/r",
                &source,
                &instructions,
                &NoSink,
                &mut NoRunner,
                &LaneState {
                    memory: &memory,
                    ledger: None,
                    clock: &chrono::Utc::now,
                },
            );
            assert_eq!(
                (pass.read, pass.unreadable),
                (reads, unreadable),
                "{name}: what the pass read and counted unread"
            );
            let memo = lock(&memory);
            let answered = memo.settled.recall(&at(SHA), &hold, chrono::Utc::now());
            let answers = match recall {
                Recall::Hold(_) => matches!(answered, Recall::Hold(_)),
                other => answered == other,
            };
            assert!(answers, "{name}: memory answers {answered:?}");
            assert_eq!(memo.settled.len(), kept, "{name}: verdicts kept");
        }
    }

    /// A session that ends in a valid review for its key; `shed` is set as
    /// soon as a session starts, so from then on the router sheds the
    /// comment page.
    struct Reviewing<'a> {
        last: std::cell::Cell<Option<Key>>,
        calls: Vec<String>,
        shed: Option<&'a std::cell::Cell<bool>>,
    }
    impl crate::role_runner::RoleInvocationRunner for Reviewing<'_> {
        fn invoke(&mut self, role: &str, _prompt: &str) -> crate::role_runner::RoleTickOutcome {
            self.calls.push(role.to_string());
            self.last.set(Some(if role == "ratification-market" {
                Key::Market
            } else {
                Key::Ee
            }));
            if let Some(shed) = self.shed {
                shed.set(true);
            }
            crate::role_runner::RoleTickOutcome::Success
        }
        fn last_output(&self) -> Option<String> {
            Some(
                match self.last.get() {
                    Some(Key::Market) => {
                        "## Market-key review: fixture\n\n**Overall verdict:** competitive, priced below.\n"
                    }
                    _ => "## EE-key review: fixture\n\n**Overall verdict:** approve, small and sane.\n",
                }
                .to_string(),
            )
        }
    }

    #[derive(Default)]
    struct Posted(std::cell::RefCell<Vec<String>>);
    impl CommentSink for Posted {
        fn post(&self, _pr: u64, body: &str) -> Result<(), String> {
            self.0.borrow_mut().push(body.to_string());
            Ok(())
        }
    }

    /// #16859, #17855: the re-read right before a marker is posted is one
    /// more Hygiene read of the comment history. When the router sheds it,
    /// the pass posts no marker — never minting on an unread history — but
    /// the shed is the router's, not the forge's: the key is withheld as
    /// `read_shed`, no attempt is counted, and each parsed review is kept on
    /// the host. While the reads are still shed no session runs for it and
    /// nothing is counted, however many passes go by; and once the page is
    /// served — here after a daemon restart, from the file alone — both
    /// reviews post with no new session.
    #[cfg(unix)]
    #[test]
    fn a_shed_reread_before_the_post_withholds_the_marker() {
        use crate::forge_etag_store as store;
        use crate::forge_identity::{ReadClass, RouteRequest};
        use crate::gh_invocation::cwd_route::{CwdAnswer, DeriveEnv};
        use crate::gh_invocation::test_routing::{self, TestRouting};
        use crate::role_runner::ratification_attempts::{ledger_path, load, LaneMemory};
        use crate::role_runner::ratification_dispatch::GhInstructionSource;
        use crate::role_runner::ratification_kept::{self, kept_path};
        use std::cell::Cell;
        use std::rc::Rc;

        let dir = tempfile::tempdir().unwrap();
        let program = write_pass_gh(dir.path(), "[]");
        let fixture = fixture_reader(dir.path());
        // How many comment routes are served before the page is shed.
        let served = Rc::new(Cell::new(2u32));
        let comment_routes = Rc::new(Cell::new(0u32));
        let (route_served, route_routes) = (served.clone(), comment_routes.clone());
        let _store = store::install_test_route(move |req: &RouteRequest<'_>| {
            if req
                .affinity_key
                .is_some_and(|url| url.contains("/issues/7/comments?"))
            {
                let route = route_routes.get() + 1;
                route_routes.set(route);
                if route > route_served.get() {
                    return readers_at_reserve();
                }
            }
            fixture.clone()
        });
        let _facade = test_routing::install_with_program(
            TestRouting {
                decision: fixture_reader(dir.path()),
                env: DeriveEnv::default(),
                checkout: CwdAnswer::Sole("o/r".into()),
            },
            program,
        );
        let cfg = Config::from_effective(&json!({"ratificationLane": {
            "enabled": true,
            "ee": {"repo": "o/ee", "path": "i.md", "commit": SHA},
            "market": {"repo": "o/mk", "path": "i.md", "commit": SHA}
        }}));
        let policy = lane_policy();
        let source =
            GhPrSource::new(dir.path(), "o/r", &policy).with_read_class(ReadClass::Hygiene);
        let instructions = GhInstructionSource { root: dir.path() };
        let sink = Posted::default();
        let ledger = ledger_path(dir.path());
        let kept = kept_path(&ledger);
        let now = Cell::new(chrono::Utc::now());
        let memory = std::sync::Mutex::new(LaneMemory::default());
        let state = LaneState {
            memory: &memory,
            ledger: Some(&ledger),
            clock: &|| now.get(),
        };

        // Pass 1: selection reads the history and finds both keys missing;
        // the re-read before the dispatch is served and both sessions run;
        // the router sheds the comment page for each post-time re-read, so
        // neither marker is posted — and nothing is counted: the shed
        // reached no forge. Both reviews are kept on the host.
        let mut r = Reviewing {
            last: Cell::new(None),
            calls: Vec::new(),
            shed: None,
        };
        let pass =
            run_lane_stats_with(&cfg, None, "o/r", &source, &instructions, &sink, &mut r, &state);
        assert_eq!(r.calls, ["ratification-ee", "ratification-market"]);
        assert_eq!(comment_routes.get(), 4, "selection, the dispatch re-read, two shed re-reads");
        assert!(sink.0.borrow().is_empty(), "nothing was minted: {:?}", sink.0.borrow());
        assert_eq!((pass.results.len(), pass.deferred), (1, 0));
        for (key, post) in &pass.results[0].1 {
            match post {
                KeyPost::Withheld(WithheldClass::ReadShed, reason) => {
                    assert!(reason.contains("re-read was shed"), "{key:?}: {reason}");
                    assert!(reason.contains("kept on this host"), "{key:?}: {reason}");
                    assert!(reason.contains("loom-shed"), "{key:?}: {reason}");
                }
                other => panic!("expected a withheld post for {key:?}, got {other:?}"),
            }
        }
        let o = TickOutcome::from_pass(&pass);
        assert_eq!((o.posted, o.withheld, o.superseded), (0, 2, 0));
        assert!(load(&ledger).unwrap().attempts.is_empty(), "a shed read counts nothing");
        let reviews = &ratification_kept::load(&kept).unwrap().reviews;
        assert_eq!(reviews.len(), 2, "{reviews:?}");
        assert!(reviews.iter().all(|r| r.pr == 7 && r.head_sha == SHA), "{reviews:?}");

        // Pass 2: the reads are still shed. Selection's read is served and
        // the dispatch re-read is shed: no session runs, nothing is counted
        // and both reviews stay kept.
        served.set(5);
        let mut r = Reviewing {
            last: Cell::new(None),
            calls: Vec::new(),
            shed: None,
        };
        let pass =
            run_lane_stats_with(&cfg, None, "o/r", &source, &instructions, &sink, &mut r, &state);
        assert!(r.calls.is_empty(), "no session was dispatched: {:?}", r.calls);
        assert_eq!(comment_routes.get(), 6, "selection's read and the shed re-read");
        assert_eq!((pass.held, pass.results.len()), (1, 0));
        assert_eq!(pass.held_keys.len(), 2, "{:?}", pass.held_keys);
        for (key, post) in &pass.held_keys {
            assert!(
                matches!(post, KeyPost::Withheld(WithheldClass::ReadShed, _)),
                "{key:?}: {post:?}"
            );
        }
        assert!(load(&ledger).unwrap().attempts.is_empty(), "still nothing counted");
        assert_eq!(ratification_kept::load(&kept).unwrap().reviews.len(), 2, "both stay kept");

        // Pass 3, after a daemon restart on this host (a process memory
        // with nothing in it): with the page served again, each kept review
        // posts — the head is read once more, and no session runs.
        served.set(u32::MAX);
        let restarted = std::sync::Mutex::new(LaneMemory::default());
        let state = LaneState {
            memory: &restarted,
            ledger: Some(&ledger),
            clock: &|| now.get(),
        };
        let mut r = Reviewing {
            last: Cell::new(None),
            calls: Vec::new(),
            shed: None,
        };
        let pass =
            run_lane_stats_with(&cfg, None, "o/r", &source, &instructions, &sink, &mut r, &state);
        assert!(r.calls.is_empty(), "a kept review posts with no session: {:?}", r.calls);
        assert_eq!(comment_routes.get(), 8, "selection and the dispatch re-read, and no more");
        assert_eq!((pass.held, pass.results.len()), (1, 0));
        assert!(
            pass.held_keys.iter().all(|(_, p)| *p == KeyPost::Posted),
            "{:?}",
            pass.held_keys
        );
        assert_eq!(TickOutcome::from_pass(&pass).posted, 2);
        assert!(load(&ledger).unwrap().attempts.is_empty(), "nothing was ever counted");
        assert!(ratification_kept::load(&kept).unwrap().reviews.is_empty(), "posted, so gone");
        let posted = sink.0.borrow();
        assert!(posted[0].starts_with("<!-- RATIFY-KEY: ee "), "{posted:?}");
        assert!(posted[1].starts_with("<!-- RATIFY-KEY: market "), "{posted:?}");
    }

    /// #16859, #17855: the re-read right before a candidate's dispatch is
    /// one more Hygiene read. When the router sheds it, the pass dispatches
    /// nothing for that PR — no session, no instruction read — and withholds
    /// its keys as `read_shed`, never reviewing on a history it did not read.
    /// The shed is not the forge's refusal, so no attempt is counted and no
    /// backoff starts; once the page is served again both keys run and post.
    #[cfg(unix)]
    #[test]
    fn a_shed_reread_before_the_dispatch_withholds_the_sessions() {
        use crate::forge_etag_store as store;
        use crate::forge_identity::{ReadClass, RouteRequest};
        use crate::gh_invocation::cwd_route::{CwdAnswer, DeriveEnv};
        use crate::gh_invocation::test_routing::{self, TestRouting};
        use crate::role_runner::ratification_attempts::{ledger_path, load, LaneMemory};
        use crate::role_runner::ratification_dispatch::GhInstructionSource;
        use std::cell::Cell;
        use std::rc::Rc;

        let dir = tempfile::tempdir().unwrap();
        let program = write_pass_gh(dir.path(), "[]");
        let fixture = fixture_reader(dir.path());
        // How many comment routes are served before the page turns unreadable.
        let served = Rc::new(Cell::new(1u32));
        let comment_routes = Rc::new(Cell::new(0u32));
        let (route_served, route_routes) = (served.clone(), comment_routes.clone());
        let _store = store::install_test_route(move |req: &RouteRequest<'_>| {
            if req
                .affinity_key
                .is_some_and(|url| url.contains("/issues/7/comments?"))
            {
                let route = route_routes.get() + 1;
                route_routes.set(route);
                if route > route_served.get() {
                    return readers_at_reserve();
                }
            }
            fixture.clone()
        });
        let _facade = test_routing::install_with_program(
            TestRouting {
                decision: fixture_reader(dir.path()),
                env: DeriveEnv::default(),
                checkout: CwdAnswer::Sole("o/r".into()),
            },
            program,
        );
        let cfg = Config::from_effective(&json!({"ratificationLane": {
            "enabled": true,
            "ee": {"repo": "o/ee", "path": "i.md", "commit": SHA},
            "market": {"repo": "o/mk", "path": "i.md", "commit": SHA}
        }}));
        let policy = lane_policy();
        let source =
            GhPrSource::new(dir.path(), "o/r", &policy).with_read_class(ReadClass::Hygiene);
        let instructions = GhInstructionSource { root: dir.path() };
        let sink = Posted::default();
        let memory = std::sync::Mutex::new(LaneMemory::default());
        let ledger = ledger_path(dir.path());
        let now = Cell::new(chrono::Utc::now());
        let state = LaneState {
            memory: &memory,
            ledger: Some(&ledger),
            clock: &|| now.get(),
        };

        // Pass 1: selection reads the history and finds both keys missing;
        // the router sheds the re-read before the dispatch, so no session
        // runs and nothing is minted on the unread history.
        let mut r = Reviewing {
            last: Cell::new(None),
            calls: Vec::new(),
            shed: None,
        };
        let pass =
            run_lane_stats_with(&cfg, None, "o/r", &source, &instructions, &sink, &mut r, &state);
        assert!(r.calls.is_empty(), "no session was dispatched: {:?}", r.calls);
        assert_eq!(comment_routes.get(), 2, "selection's read and the shed re-read");
        assert!(sink.0.borrow().is_empty(), "nothing was minted: {:?}", sink.0.borrow());
        assert_eq!((pass.held, pass.results.len(), pass.deferred), (1, 0, 0));
        assert_eq!(pass.held_keys.len(), 2, "both keys were decided before any session");
        for (key, post) in &pass.held_keys {
            match post {
                KeyPost::Withheld(WithheldClass::ReadShed, reason) => {
                    assert!(reason.contains("re-read failed"), "{key:?}: {reason}");
                    assert!(reason.contains("could not be read"), "{key:?}: {reason}");
                    assert!(reason.contains("loom-shed"), "{key:?}: {reason}");
                }
                other => panic!("expected a withheld dispatch for {key:?}, got {other:?}"),
            }
        }
        let o = TickOutcome::from_pass(&pass);
        assert_eq!(
            (o.reason, o.selected, o.ran, o.posted, o.withheld, o.superseded),
            ("held", 1, 0, 0, 2, 0)
        );
        // A shed re-read is not a refused post (#17855): no session ran and
        // the forge refused nothing, so nothing is counted and no backoff
        // starts.
        assert!(load(&ledger).unwrap().attempts.is_empty(), "a shed read counts nothing");

        // Pass 2: with the page served again (the conditional reader's
        // `304`), nothing holds the keys back: both sessions run, and both
        // keys post.
        served.set(u32::MAX);
        let routes = comment_routes.get();
        let mut r = Reviewing {
            last: Cell::new(None),
            calls: Vec::new(),
            shed: None,
        };
        let pass =
            run_lane_stats_with(&cfg, None, "o/r", &source, &instructions, &sink, &mut r, &state);
        assert_eq!(r.calls, ["ratification-ee", "ratification-market"]);
        assert_eq!(
            comment_routes.get(),
            routes + 4,
            "selection, the re-read before the dispatch and two before the posts"
        );
        assert!(
            pass.results[0].1.iter().all(|(_, p)| *p == KeyPost::Posted),
            "{:?}",
            pass.results
        );
        assert_eq!(TickOutcome::from_pass(&pass).posted, 2);
        assert!(load(&ledger).unwrap().attempts.is_empty(), "nothing was ever counted");
        let posted = sink.0.borrow();
        assert!(posted[0].starts_with("<!-- RATIFY-KEY: ee "), "{posted:?}");
        assert!(posted[1].starts_with("<!-- RATIFY-KEY: market "), "{posted:?}");
    }

    /// #15928: the tick itself reads as Hygiene. An enabled root whose every
    /// forge read the router sheds still ticks: the pass selects nothing,
    /// and the one read it tried — the open-PR listing — asked for a
    /// `Hygiene` route. This is the wiring in `tick_inner`, which the
    /// source-level tests above cannot reach.
    #[cfg(unix)]
    #[test]
    fn the_tick_asks_for_a_hygiene_route() {
        use crate::forge_etag_store as store;
        use crate::forge_identity::{ReadClass, RouteRequest};
        use crate::role_runner::{RoleInvocationRunner, RoleTickOutcome};
        use std::cell::RefCell;
        use std::rc::Rc;
        struct NoRunner;
        impl RoleInvocationRunner for NoRunner {
            fn invoke(&mut self, _role: &str, _prompt: &str) -> RoleTickOutcome {
                panic!("a tick over a shed listing launches nothing")
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".loom")).unwrap();
        std::fs::write(
            root.join(".loom").join("config.json"),
            json!({"ratificationLane": {
                "enabled": true,
                "ee": {"repo": "o/ee", "path": "i.md", "commit": SHA},
                "market": {"repo": "o/mk", "path": "i.md", "commit": SHA}
            }})
            .to_string(),
        )
        .unwrap();
        for args in [
            &["init", "-q"][..],
            &["remote", "add", "origin", "https://github.com/o/r.git"][..],
        ] {
            let git = std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .unwrap();
            assert!(git.status.success(), "git {args:?}: {git:?}");
        }
        let asked: Rc<RefCell<Vec<ReadClass>>> = Rc::new(RefCell::new(Vec::new()));
        let recorder = asked.clone();
        let _store = store::install_test_route(move |req: &RouteRequest<'_>| {
            recorder.borrow_mut().push(req.class);
            readers_at_reserve()
        });
        let outcome = tick_for_root(root, &mut NoRunner);
        assert_eq!(outcome.reason, "nothing_to_do", "{outcome:?}");
        let asked = asked.borrow();
        assert!(!asked.is_empty(), "the tick listed the open PRs");
        assert!(asked.iter().all(|class| *class == ReadClass::Hygiene), "{asked:?}");
    }

    /// #15877: the trust filter runs on every row a cached page serves, not
    /// only on a fresh one — for selection and for the status report alike.
    #[cfg(unix)]
    #[test]
    fn the_trust_filter_applies_to_a_replayed_comment_page_too() {
        let dir = tempfile::tempdir().unwrap();
        let marker = marker_body(
            Key::Market,
            "competitive",
            "ratification-market",
            SHA,
            "r",
            "2026-11-20",
            None,
        );
        let comments = json!([
            {"id": 1, "created_at": "2026-11-20T19:00:00Z", "html_url": "u1",
             "user":{"login":"fixture-owner","type":"User"}, "author_association":"OWNER", "body":marker},
            {"id": 2, "created_at": "2026-11-20T19:01:00Z", "html_url": "u2",
             "user":{"login":"unknown[bot]","type":"Bot"}, "author_association":"NONE", "body":marker},
            {"id": 3, "created_at": "2026-11-20T19:02:00Z", "html_url": "u3",
             "user":null, "author_association":"NONE", "body":marker}
        ])
        .to_string();
        let (program, log) = write_lane_gh(dir.path(), "[]", &comments);
        let _routing = lane_routing(dir.path(), program);
        let policy = lane_policy();
        let source = GhPrSource::new(dir.path(), "o/r", &policy);
        let fresh = source.trusted_comments(7).expect("comments");
        assert_eq!(
            fresh,
            vec![Comment::by_operator(1, "fixture-owner", &marker)],
            "only the trusted author, judged an operator by the same policy (#17493)"
        );
        assert_eq!(
            source.trusted_comments(7).expect("comments"),
            fresh,
            "a 304 is filtered like a 200"
        );
        let linked = source.marker_comments(7).expect("comments");
        assert_eq!(linked.iter().map(|c| c.id).collect::<Vec<_>>(), [1]);
        let calls: Vec<String> = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert!(!calls[0].contains("If-None-Match"), "the first read is a 200: {calls:?}");
        assert!(calls[1].contains(r#"If-None-Match: W/"c1""#), "the rest are 304s: {calls:?}");
        assert!(calls[2].contains(r#"If-None-Match: W/"c1""#), "{calls:?}");
    }

    /// #17493: "operator" is the trust policy's judgement of the comment's
    /// author — never the login's spelling, never trust itself. The fleet
    /// App and the allowlist are trusted, and neither is an operator.
    #[test]
    fn trusted_comments_judge_the_operator_by_the_trust_policy() {
        use crate::comment_trust::TrustPolicy;
        use crate::fleet_store::admins::Admins;
        let dir = tempfile::tempdir().unwrap();
        let request = format!("<!-- loom:ratification-key-request head={SHA} -->");
        let row = |id: u64, login: &str, kind: &str, association: &str| {
            json!({
                "id": id,
                "created_at": "2026-12-18T10:00:00Z",
                "html_url": format!("https://example/pull/7#issuecomment-{id}"),
                "user":{"login": login, "type": kind},
                "author_association": association,
                "body": request
            })
        };
        let comments = json!([
            row(1, "fixture-owner", "User", "OWNER"),
            row(2, "fleet-bot[bot]", "Bot", "NONE"),
            row(3, "some-automation", "User", "NONE"),
            row(4, "fixture-admin", "User", "NONE")
        ])
        .to_string();
        let (program, _log) = write_lane_gh(dir.path(), "[]", &comments);
        let _routing = lane_routing(dir.path(), program);
        let policy = TrustPolicy::new(
            crate::forge_identity::FleetLogins::single("fleet-bot"),
            None,
            vec!["some-automation".to_string()],
        )
        .with_admins(Admins {
            logins: vec!["fixture-admin".to_string()],
            ..Admins::default()
        });
        let source = GhPrSource::new(dir.path(), "o/r", &policy);

        let trusted = source.trusted_comments(7).expect("comments");
        let authors: Vec<&str> = trusted.iter().map(|c| c.author.as_str()).collect();
        assert_eq!(
            authors,
            [
                "fixture-owner",
                "fleet-bot[bot]",
                "some-automation",
                "fixture-admin"
            ],
            "all four are trusted"
        );
        let operators: Vec<&str> = trusted
            .iter()
            .filter(|c| c.operator)
            .map(|c| c.author.as_str())
            .collect();
        assert_eq!(operators, ["fixture-owner", "fixture-admin"]);

        // The report's read carries the same judgement.
        let linked = source.marker_comments(7).expect("comments");
        let operators: Vec<&str> = linked
            .iter()
            .filter(|c| c.operator)
            .map(|c| c.author.as_str())
            .collect();
        assert_eq!(operators, ["fixture-owner", "fixture-admin"]);
    }

    #[test]
    fn changed_files_carries_the_record_the_hold_reads_and_no_head_content() {
        use crate::forge_pull_listing::FileRecord;
        let files = changed_files(vec![
            FileRecord {
                filename: "spec/a.md".into(),
                status: "added".into(),
                previous_filename: None,
            },
            FileRecord {
                filename: "b.md".into(),
                status: "renamed".into(),
                previous_filename: Some("spec/b.md".into()),
            },
            FileRecord {
                filename: "c.md".into(),
                status: "removed".into(),
                previous_filename: None,
            },
        ]);
        assert_eq!(files.len(), 3);
        assert_eq!(files[1].previous_filename.as_deref(), Some("spec/b.md"));
        assert_eq!(
            files.iter().map(|f| f.status.as_str()).collect::<Vec<_>>(),
            ["added", "renamed", "removed"],
            "status reaches is_candidate / scan unchanged"
        );
        assert!(files.iter().all(|f| f.head_content.is_none()));
        assert!(changed_files(Vec::new()).is_empty(), "a read, empty list is empty");
    }

    #[test]
    fn warn_dedup_logs_once_per_head_and_again_on_a_new_reason() {
        let mut d = WarnDedup::default();
        assert!(d.should_log(7, "aaa", "unreadable", "x (exit 1)"));
        assert!(!d.should_log(7, "aaa", "unreadable", "x (exit 1)"), "same tick repeat");
        assert!(d.should_log(7, "bbb", "unreadable", "x (exit 1)"), "new head");
        assert!(d.should_log(7, "aaa", "withheld:ee", "x (exit 1)"), "other kind");
        assert!(d.should_log(7, "aaa", "unreadable", "x (exit 4)"), "reason changed");
    }

    #[test]
    fn removed_request_does_not_match() {
        let mut f = file("ratification/requests/fft.md", DECLARES);
        f.status = "removed".into();
        assert!(!matches_pr(1, &[f], &ratification::Config::default()));
    }

    #[test]
    fn non_matching_pr_is_not_selected() {
        let src = one_pr("alice", vec![file("src/lib.rs", "fn main(){}")], vec![]);
        assert!(find_candidates(&enabled(), None, &src).is_empty());
    }

    fn marker(key: &str, sha: &str) -> Comment {
        Comment::new("loom[bot]", &format!("<!-- ratify:key={key} sha={sha} -->"))
    }

    #[test]
    fn both_keys_for_current_head_skips() {
        let src = one_pr("alice", request(), vec![marker("ee", SHA), marker("market", SHA)]);
        assert!(find_candidates(&enabled(), None, &src).is_empty());
    }

    #[test]
    fn one_key_or_stale_head_still_candidate() {
        let one = one_pr("alice", request(), vec![marker("ee", SHA)]);
        assert_eq!(
            find_candidates(&enabled(), None, &one),
            vec![Selection::Candidate {
                pr: 7,
                head_sha: SHA.into(),
                lifted: vec![],
                missing: vec![Key::Market],
                passed_over: false
            }]
        );
        let stale = "f".repeat(40);
        let old = one_pr("alice", request(), vec![marker("ee", &stale), marker("market", &stale)]);
        assert_eq!(
            find_candidates(&enabled(), None, &old),
            vec![Selection::Candidate {
                pr: 7,
                head_sha: SHA.into(),
                lifted: vec![],
                missing: vec![Key::Ee, Key::Market],
                passed_over: false
            }]
        );
    }

    #[test]
    fn unreadable_comment_list_is_counted_not_read_as_empty() {
        /// Fake whose comment read always fails (#14797).
        struct Deaf(Fake);
        impl PrSource for Deaf {
            fn open_prs(&self) -> Vec<OpenPr> {
                self.0.open_prs()
            }
            fn files(
                &self,
                at: PrAt<'_>,
                hold: &ratification::Config,
            ) -> Result<Vec<ChangedFile>, String> {
                self.0.files(at, hold)
            }
            fn trusted_comments(&self, _pr: u64) -> Result<Vec<Comment>, String> {
                Err("exit 1: HTTP 502".into())
            }
        }
        let src = Deaf(one_pr("alice", request(), vec![]));
        let (sel, unreadable) = find_candidates_counted(&enabled(), None, &src);
        assert!(sel.is_empty(), "an unreadable list authorizes no rerun");
        assert_eq!(unreadable, 1);
    }

    #[test]
    fn fleet_authored_pr_is_selected() {
        // Author equals the dispatching identity: no longer a reason to refuse.
        let src = one_pr("loom-bot[bot]", request(), vec![]);
        assert_eq!(
            find_candidates(&enabled(), Some("lane-1"), &src),
            vec![Selection::Candidate {
                pr: 7,
                head_sha: SHA.into(),
                lifted: vec![],
                missing: vec![Key::Ee, Key::Market],
                passed_over: false
            }]
        );
    }

    #[test]
    fn lane_session_that_built_the_pr_is_refused() {
        let lease = Comment::new(
            "loom-bot[bot]",
            "<!-- loom:pr-lease-released role=builder host=h sweep=step-builder-9-1 -->",
        );
        let src = one_pr("loom-bot[bot]", request(), vec![lease]);
        let got = find_candidates(&enabled(), Some("step-builder-9-1"), &src);
        match got.as_slice() {
            [Selection::Refused { pr: 7, reason }] => assert!(reason.contains("built the PR")),
            other => panic!("expected refusal, got {other:?}"),
        }
        // A different lane session is fine.
        assert_eq!(find_candidates(&enabled(), Some("lane-1"), &src).len(), 1);
    }

    /// #17492: the incident's decision record, reconstructed — an operator
    /// ruling ratifies part of the spec and leaves the rest proposed, so the
    /// status reads `PARTIALLY RATIFIED`, and the record's own head reviews
    /// and merge are the ratification act. The files live in a private repo
    /// and are not copied.
    const PARTIAL_DR: &str = "spec/decision-records/DR-0001-target-spec.md";
    const PARTIAL_RECORD: &str = "- **Status**: PARTIALLY RATIFIED — row 1 (supply) and the global\n  conditions of the target spec are ratified; rows 2–8 stay **proposed**\n  (operator ruling on PR #7, 2026-12-16: partial ratification). The ratification act is the EE and market\n  review recorded on that head, the operator's ratification, and the merge\n  commit; this line states the status that merges with them.";
    const ROW_STATUS: &str =
        "Status: row 1 and the verification conditions are ratified; rows 2–8 are proposed.";

    /// #17492: the detector read that head as `Clear`, so the lane keyed no
    /// head of the PR while the gate waited on both keys. With both markers
    /// at an older head only, the enabled lane selects it through its
    /// ordinary candidate path and each missing key reaches dispatch.
    #[test]
    fn a_partially_ratified_head_is_selected_and_both_missing_keys_reach_dispatch() {
        use crate::role_runner::ratification_dispatch::InstructionSource;
        use crate::role_runner::{RoleInvocationRunner, RoleTickOutcome};
        use std::cell::RefCell;

        struct Inputs;
        impl InstructionSource for Inputs {
            fn fetch(&self, _pin: &Pin) -> Result<String, String> {
                Ok("fixture instructions".into())
            }
            fn repo_is_private(&self, _repo: &str) -> Option<bool> {
                Some(false)
            }
        }
        #[derive(Default)]
        struct Sink(RefCell<Vec<(u64, String)>>);
        impl CommentSink for Sink {
            fn post(&self, pr: u64, body: &str) -> Result<(), String> {
                self.0.borrow_mut().push((pr, body.into()));
                Ok(())
            }
        }
        /// Both sessions write a valid review; the roles asked are kept.
        #[derive(Default)]
        struct Reviewing(Vec<String>);
        impl RoleInvocationRunner for Reviewing {
            fn invoke(&mut self, role: &str, _prompt: &str) -> RoleTickOutcome {
                self.0.push(role.into());
                RoleTickOutcome::Success
            }
            fn last_output(&self) -> Option<String> {
                Some(
                    match self.0.last().map(String::as_str) {
                        Some("ratification-market") => {
                            "## Market-key review: fixture\n\n**Overall verdict:** competitive\n"
                        }
                        _ => "## EE-key review: fixture\n\n**Overall verdict:** approve\n",
                    }
                    .into(),
                )
            }
        }

        // Both keys were keyed at an earlier head of this PR, never this one.
        let older = format!("75d386ad{}", "0".repeat(32));
        let src = one_pr(
            "alice",
            vec![
                file("spec/README.md", ROW_STATUS),
                file(PARTIAL_DR, PARTIAL_RECORD),
                file("spec/target-spec.md", "**Status**: PARTIALLY RATIFIED — by DR-0001"),
            ],
            vec![marker("ee", &older), marker("market", &older)],
        );
        let mut cfg = enabled();
        cfg.ee.as_mut().unwrap().commit = SHA.into();
        cfg.market.as_mut().unwrap().commit = SHA.into();
        assert_eq!(
            find_candidates(&cfg, None, &src),
            vec![Selection::Candidate {
                pr: 7,
                head_sha: SHA.into(),
                missing: vec![Key::Ee, Key::Market],
                lifted: vec![],
                passed_over: false,
            }]
        );

        let sink = Sink::default();
        let mut runner = Reviewing::default();
        let (results, refused, unreadable) =
            run_lane_stats(&cfg, None, "fixture/example", &src, &Inputs, &sink, &mut runner);
        assert_eq!((refused, unreadable), (0, 0));
        assert_eq!(runner.0, ["ratification-ee", "ratification-market"]);
        assert_eq!(
            results,
            vec![(7, vec![(Key::Ee, KeyPost::Posted), (Key::Market, KeyPost::Posted)])]
        );
        let posts = sink.0.borrow();
        assert_eq!(posts.len(), 2, "one marker per dispatched key: {posts:?}");
        for (key, verdict) in [("ee", "approve"), ("market", "competitive")] {
            assert!(
                posts
                    .iter()
                    .any(|(pr, body)| *pr == 7 && body.starts_with(&format!(
                        "<!-- RATIFY-KEY: {key} verdict={verdict} block=fixture/example#7 sha={SHA} "
                    ))),
                "{key}: {posts:?}"
            );
        }
    }

    /// #17492: every PR a pass looks at has a decision naming why it was
    /// selected or passed over, with the report's detail beside it, and the
    /// tick's `unreadable` count is the same set.
    #[test]
    fn every_pr_selection_looked_at_has_a_decision_and_a_reason() {
        /// A forge whose reads can fail per PR.
        #[derive(Default)]
        struct Failing {
            prs: Vec<OpenPr>,
            files: HashMap<u64, Result<Vec<ChangedFile>, String>>,
            comments: HashMap<u64, Result<Vec<Comment>, String>>,
        }
        impl PrSource for Failing {
            fn open_prs(&self) -> Vec<OpenPr> {
                self.prs.clone()
            }
            fn files(
                &self,
                at: PrAt<'_>,
                _hold: &ratification::Config,
            ) -> Result<Vec<ChangedFile>, String> {
                self.files.get(&at.pr).cloned().unwrap_or(Ok(Vec::new()))
            }
            fn trusted_comments(&self, pr: u64) -> Result<Vec<Comment>, String> {
                self.comments.get(&pr).cloned().unwrap_or(Ok(Vec::new()))
            }
            fn read_failure(&self, _pr: u64, path: &str) -> Option<String> {
                Some(format!("exit 1: HTTP 404 for {path}"))
            }
        }

        let lease = Comment::new(
            "loom-bot[bot]",
            "<!-- loom:pr-lease-released role=builder host=h sweep=step-builder-9-1 -->",
        );
        let mut unreadable = file("spec/target-spec.md", "");
        unreadable.head_content = None;
        let forge = Failing {
            prs: (1..=7)
                .map(|number| OpenPr {
                    number,
                    author: Some("alice".into()),
                    head_sha: SHA.into(),
                    base_ref: Some("main".into()),
                    updated_at: None,
                })
                .collect(),
            files: HashMap::from([
                (1, Ok(vec![file(PARTIAL_DR, PARTIAL_RECORD)])),
                (2, Ok(vec![file("src/lib.rs", "fn main(){}")])),
                (3, Ok(request())),
                (4, Ok(vec![unreadable])),
                (5, Err("exit 1: HTTP 502".into())),
                (6, Ok(request())),
                (7, Ok(request())),
            ]),
            comments: HashMap::from([
                (3, Ok(vec![marker("ee", SHA), marker("market", SHA)])),
                (6, Err("exit 1: HTTP 503".into())),
                (7, Ok(vec![lease])),
            ]),
        };
        let found = find_candidates_decided(&enabled(), Some("step-builder-9-1"), &forge);
        assert_eq!(found.unreadable, 3);
        let rows = |pass: &[Decision]| -> Vec<(u64, &'static str, Option<&'static str>, bool)> {
            pass.iter()
                .map(|d| (d.pr, d.token(), d.reason(), d.settled))
                .collect()
        };
        assert_eq!(
            rows(&found.decisions),
            [
                (1, "eligible", None, false),
                (2, "clear", None, false),
                (3, "complete", Some("marked"), false),
                (4, "unreadable", Some("content"), false),
                (5, "unreadable", Some("files"), false),
                (6, "unreadable", Some("comments"), false),
                (7, "refused", Some("builder_session"), false),
            ]
        );
        assert_eq!(
            found.decisions[0].outcome,
            Outcome::Eligible {
                missing: vec![Key::Ee, Key::Market],
                lifted: vec![],
            }
        );
        assert_eq!(
            found.decisions[0].files,
            [PARTIAL_DR],
            "the report names the file that declares"
        );
        assert_eq!(found.decisions[1].files, Vec::<String>::new());
        assert!(
            found.decisions[3]
                .why
                .contains("spec/target-spec.md (exit 1: HTTP 404"),
            "{}",
            found.decisions[3].why
        );
        assert_eq!(found.decisions[4].why, "exit 1: HTTP 502");
        assert_eq!(found.decisions[5].why, "exit 1: HTTP 503");
        // The selections are what the decisions say, no more.
        assert_eq!(found.selections.len(), 2);
        assert!(matches!(
            &found.selections[0],
            Selection::Candidate { pr: 1, head_sha, missing, .. }
                if head_sha == SHA && missing == &[Key::Ee, Key::Market]
        ));
        assert!(matches!(&found.selections[1], Selection::Refused { pr: 7, .. }));
        assert_eq!(find_candidates_decided(&Config::disabled(), None, &forge), Found::default());
    }

    // ---- the operator's key request (#17493) ----

    /// An operator's request at `head`, naming both keys or one.
    fn operator_request(head: &str, key: Option<&str>) -> Comment {
        let key = key.map(|k| format!(" key={k}")).unwrap_or_default();
        Comment::by_operator(
            1,
            "alice",
            &format!(
                "<!-- loom:ratification-key-request head={head}{key} -->\nRun them before the \
                 release cut."
            ),
        )
    }

    /// The consumption record the lane posts for `keys` at `head`.
    fn receipt(head: &str, keys: &[Key]) -> Comment {
        Comment::new(
            "loom[bot]",
            &super::super::ratification_request::consumed_body(head, keys, "alice"),
        )
    }

    /// [`Fake`] whose one PR's thread moved only when the test says so.
    struct Untouched(Fake);

    impl PrSource for Untouched {
        fn open_prs(&self) -> Vec<OpenPr> {
            self.0.open_prs()
        }
        fn files(
            &self,
            at: PrAt<'_>,
            hold: &ratification::Config,
        ) -> Result<Vec<ChangedFile>, String> {
            self.0.files(at, hold)
        }
        fn trusted_comments(&self, _pr: u64) -> Result<Vec<Comment>, String> {
            panic!("a passed-over PR whose thread did not move is not read")
        }
        fn thread_moved(&self, _pr: u64) -> bool {
            false
        }
    }

    #[test]
    fn a_request_selects_a_pr_the_predicate_passed_over() {
        // No file declares ratification-by-merge: not a candidate, until an
        // operator asks for the keys at the head.
        for (key, keys) in [
            (None, vec![Key::Ee, Key::Market]),
            (Some("ee"), vec![Key::Ee]),
            (Some("market"), vec![Key::Market]),
        ] {
            let src = one_pr("alice", vec![], vec![operator_request(SHA, key)]);
            assert_eq!(
                find_candidates(&enabled(), None, &src),
                vec![Selection::Candidate {
                    pr: 7,
                    head_sha: SHA.into(),
                    missing: keys.clone(),
                    lifted: keys,
                    passed_over: true,
                }],
                "key={key:?}"
            );
        }
        // Only the keys still missing: a key already marked at the head is
        // complete, request or no request.
        let src = one_pr("alice", vec![], vec![operator_request(SHA, None), marker("ee", SHA)]);
        assert_eq!(
            find_candidates(&enabled(), None, &src),
            vec![Selection::Candidate {
                pr: 7,
                head_sha: SHA.into(),
                missing: vec![Key::Market],
                lifted: vec![Key::Market],
                passed_over: true
            }]
        );
    }

    #[test]
    fn a_stale_or_untrusted_or_consumed_request_selects_nothing() {
        let stale = "f".repeat(40);
        for comments in [
            // Another head: the PR's head has moved since the request.
            vec![operator_request(&stale, None)],
            // Not an operator: an outsider's marker, a trusted App's and the
            // daemon's own are prose, however trusted their markers are.
            vec![Comment::new(
                "stranger",
                "<!-- loom:ratification-key-request head=0123456789abcdef0123456789abcdef01234567 -->",
            )],
            vec![Comment::new(
                "loom-fleet-dispatch[bot]",
                "<!-- loom:ratification-key-request head=0123456789abcdef0123456789abcdef01234567 -->",
            )],
            // A malformed marker is not a request.
            vec![Comment::by_operator(1,
                "alice",
                "<!-- loom:ratification-key-request head=0123456789abcdef0123456789abcdef0123456 key=both -->",
            )],
            // Honoured once: the record that spent it follows it.
            vec![operator_request(SHA, None), receipt(SHA, &[Key::Ee, Key::Market])],
            vec![operator_request(SHA, Some("ee")), receipt(SHA, &[Key::Ee])],
        ] {
            let src = one_pr("alice", vec![], comments.clone());
            assert!(
                find_candidates(&enabled(), None, &src).is_empty(),
                "{comments:?}"
            );
        }
        // A key the record did not name still stands.
        let src =
            one_pr("alice", vec![], vec![operator_request(SHA, None), receipt(SHA, &[Key::Ee])]);
        assert_eq!(
            find_candidates(&enabled(), None, &src),
            vec![Selection::Candidate {
                pr: 7,
                head_sha: SHA.into(),
                missing: vec![Key::Market],
                lifted: vec![Key::Market],
                passed_over: true
            }]
        );
    }

    #[test]
    fn a_passed_over_pr_is_read_for_a_request_only_once_its_thread_moved() {
        let src = Untouched(one_pr("alice", vec![], vec![operator_request(SHA, None)]));
        // The source vouches that nothing was added: the request cannot have
        // landed, and the comment read is never made.
        assert!(find_candidates(&enabled(), None, &src).is_empty());
    }

    #[test]
    fn an_unread_thread_on_a_passed_over_pr_is_not_counted_unreadable() {
        /// Fake whose comment read always fails.
        struct Deaf(Fake);
        impl PrSource for Deaf {
            fn open_prs(&self) -> Vec<OpenPr> {
                self.0.open_prs()
            }
            fn files(
                &self,
                at: PrAt<'_>,
                hold: &ratification::Config,
            ) -> Result<Vec<ChangedFile>, String> {
                self.0.files(at, hold)
            }
            fn trusted_comments(&self, _pr: u64) -> Result<Vec<Comment>, String> {
                Err("exit 1: HTTP 502".into())
            }
        }
        // Not a candidate by the predicate either way: the unread thread
        // cost the request check, which the next tick makes again, not a
        // verdict on a PR the hold would have held.
        let src = Deaf(one_pr("alice", vec![], vec![operator_request(SHA, None)]));
        assert_eq!(find_candidates_counted(&enabled(), None, &src), (vec![], 0));
    }

    #[test]
    fn a_request_on_a_held_pr_lifts_the_cap_and_nothing_else() {
        let src = one_pr("alice", request(), vec![operator_request(SHA, Some("ee"))]);
        assert_eq!(
            find_candidates(&enabled(), None, &src),
            vec![Selection::Candidate {
                pr: 7,
                head_sha: SHA.into(),
                missing: vec![Key::Ee, Key::Market],
                lifted: vec![Key::Ee],
                passed_over: false
            }]
        );
    }

    #[test]
    fn a_request_never_lifts_the_independence_rule() {
        let lease = Comment::new(
            "loom-bot[bot]",
            "<!-- loom:pr-lease-released role=builder host=h sweep=step-builder-9-1 -->",
        );
        let src = one_pr("loom-bot[bot]", vec![], vec![lease, operator_request(SHA, None)]);
        let got = find_candidates(&enabled(), Some("step-builder-9-1"), &src);
        match got.as_slice() {
            [Selection::Refused { pr: 7, reason }] => assert!(reason.contains("built the PR")),
            other => panic!("expected refusal, got {other:?}"),
        }
        // Another lane session runs the requested keys.
        assert_eq!(find_candidates(&enabled(), Some("lane-1"), &src).len(), 1);
    }
}
