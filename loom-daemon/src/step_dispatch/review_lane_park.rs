//! The repo-level breaker over the per-head bound's holds (#15971).
//!
//! The per-head bound ([`super::hold_release`], #15967) holds a PR for the
//! operator once its review passes at one head changed nothing. When one
//! repo-level cause blocks every PR of a repo — a check red on `main` — each
//! PR trips on its own, the operator gets one hold per PR, and the repo's
//! other PRs keep drawing Judge and Doctor steps that cannot reach a verdict.
//! This module counts the holds and trips once per cause.
//!
//! # The count
//!
//! [`super::hold_release::release_holds`] reads every held PR's standing
//! record on its own budget
//! ([`super::hold_release::MAX_HOLD_RELEASE_READS`] fresh reads per repo per
//! tick), so one tick's view is partial. It feeds what it saw into a per-repo
//! map ([`Holds`], [`observe_holds`]): a PR whose record was read replaces
//! its entry, one read without a standing record (or whose hold just lifted)
//! leaves, one that left `loom:operator` leaves with the next pass, and one
//! the budget skipped keeps its entry. No read is added. The map is
//! *settled* once every held PR has an entry or was read without a standing
//! record ([`Holds::settled`]); until then — a cold map after a start, a pass
//! the budget cut short — "no cause" means "not observed", and [`tick`]
//! touches nothing ([`lapsed`]): no item is closed, no suppression cleared.
//!
//! Two held PRs share a cause exactly when their records' `ci=` tokens are
//! equal: the token is [`backstop::HeadCi::fingerprint`] at the trip, a
//! digest of the head's failing checks. Only a countable token is a cause
//! ([`countable`]): a concluded head that could be read and has something
//! failing. Nothing failing is not a cause, and neither is a pending CI.
//!
//! # The park
//!
//! [`decide`] is the breaker: the cause ≥ K of `holds` are held on, when the
//! repo's `main` reads red ([`crate::work_finder::RedMainLane::is_red`]);
//! `None` otherwise. K is `rework.reviewLaneParkHolds` ([`DEFAULT_K`],
//! hot-applied). While parked the repo's Judge and Doctor steps are out of
//! the draw with [`super::item_draw::Exclusion::ReviewLaneParked`]; every
//! other step is untouched, and so is a red-main fix's own review
//! ([`crate::work_finder::step_item::Lane::RedMain`]), which is what turns
//! `main` green again.
//!
//! # The item
//!
//! One repo-level `loom:operator` issue names the cause — the failing checks,
//! the held PRs — and carries `<!-- loom:review-lane-parked ci=<token> -->`
//! ([`marker`]). It is found by that marker in the listing the gather already
//! read ([`open_items`]), so a second tick or a second daemon files nothing.
//! [`plan`] is the whole policy, pure, over a per-repo [`Memory`]:
//!
//! - a park edge files the item unless one is open, and logs once;
//! - the park clears when the cause stops tripping or `main` stops reading
//!   red: the item is closed with a comment and the lane is drawn next tick;
//! - a human closing the item while parked unparks the lane for that token
//!   until it stops tripping and trips again;
//! - an item of another token, or a second one of the same, is closed.
//!
//! Writes happen only on an edge, behind the write-scope gate (#9548) and
//! the rate-limit breaker, never on a stale listing, and each one is
//! retried on a later tick when it fails. Every park, unpark, file and close
//! is one `review_lane.park` span (repo, token, PRs held, action).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, Utc};

use crate::forge_listing::RestIssue;
use crate::judge_backstop::{self as backstop, PassRole};

/// `rework.reviewLaneParkHolds`: the PRs one cause must hold to park the
/// lane. Five held on one repo-level failure is a pattern; below that the
/// per-PR holds are cheap.
pub const DEFAULT_K: usize = 5;

/// The `ci=` token of a concluded head with nothing failing — the
/// fingerprint of an empty failing list. Not a cause.
pub const NOTHING_FAILING_TOKEN: &str = "p0:e3b0c44298fc1c14";

/// The labels of the repo-level item.
pub const ITEM_LABELS: [&str; 1] = [backstop::OPERATOR_LABEL];

/// The step roles the park keeps out of the draw
/// ([`super::item_draw::WeighContext::parked_roles`]): Judge and Doctor.
pub const PARKED_ROLES: [&str; 2] = ["judge", "doctor"];

/// [`PARKED_ROLES`] as the set the draw reads, for a repo parked this tick
/// (empty otherwise).
#[must_use]
pub fn parked_roles(parked: bool) -> BTreeSet<String> {
    if parked {
        PARKED_ROLES.iter().map(ToString::to_string).collect()
    } else {
        BTreeSet::new()
    }
}

/// The opening of the item's marker line: `<!-- loom:review-lane-parked ci=`.
pub const MARKER_PREFIX: &str = "<!-- loom:review-lane-parked ci=";

/// One held PR as the breaker reads it: its standing record, and what the
/// release pass learned about the head's CI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    /// The record's `ci=` token: the cause.
    pub ci: String,
    /// The comment carrying the record: a newer record replaces the entry.
    pub comment: u64,
    /// The comment's `updated_at`: when the hold began.
    pub began: DateTime<Utc>,
    /// The head the record names.
    pub head: String,
    /// The passes counted at the trip, and the role that made it trip.
    pub count: usize,
    pub role: PassRole,
    /// The failing checks behind `ci` ([`backstop::HeadCi::failing`]), once
    /// a read at the head answered with the same token.
    pub failing: Vec<String>,
}

/// The standing holds of one repo, by PR number.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Holds {
    holds: BTreeMap<u32, Held>,
    /// The last pass accounted for every PR carrying `loom:operator`: each
    /// has an entry or was read without a standing record. A map never
    /// observed is not settled ([`Holds::settled`]).
    settled: bool,
}

impl Holds {
    /// Fold one release pass into the map. `held` is every PR still carrying
    /// `loom:operator`; `seen` is each PR the pass read, with its standing
    /// record (`None`: none stands, or the hold just lifted). A PR the pass
    /// skipped keeps its entry, and the same record read again without its
    /// CI answer keeps what it learned. Pure.
    pub fn observe(
        &mut self,
        held: &BTreeSet<u32>,
        seen: impl IntoIterator<Item = (u32, Option<Held>)>,
    ) {
        self.holds.retain(|pr, _| held.contains(pr));
        let mut cleared: BTreeSet<u32> = BTreeSet::new();
        for (pr, seen) in seen {
            match seen {
                Some(mut new) => {
                    if new.failing.is_empty() {
                        if let Some(old) =
                            self.holds.get(&pr).filter(|old| old.comment == new.comment)
                        {
                            new.failing.clone_from(&old.failing);
                        }
                    }
                    self.holds.insert(pr, new);
                }
                None => {
                    self.holds.remove(&pr);
                    cleared.insert(pr);
                }
            }
        }
        self.settled = held
            .iter()
            .all(|pr| self.holds.contains_key(pr) || cleared.contains(pr));
    }

    /// Whether the map accounts for every held PR as of the last pass. A
    /// process that just started, or a pass the read budget cut short,
    /// leaves it unsettled: an absent cause is then "not observed", not "the
    /// cause cleared", and nothing may be closed on it. Pure.
    #[must_use]
    pub fn settled(&self) -> bool {
        self.settled
    }

    /// The PRs held on the cause.
    #[must_use]
    pub fn get(&self, pr: u32) -> Option<&Held> {
        self.holds.get(&pr)
    }

    /// How many PRs the map holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.holds.len()
    }

    /// Whether the map is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.holds.is_empty()
    }
}

/// The cause the lane parks on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cause {
    /// The `ci=` token every held PR shares.
    pub ci: String,
    /// The PRs held on it, by number.
    pub prs: BTreeMap<u32, Held>,
    /// The failing checks behind the token, when a held head's CI answered.
    pub failing: Vec<String>,
}

impl Cause {
    /// How many PRs are held on the cause.
    #[must_use]
    pub fn holds(&self) -> usize {
        self.prs.len()
    }
}

/// Whether a hold's `ci=` token names a repo-level cause: a concluded head
/// (`p0:`) that could be read and has something failing. Pure.
#[must_use]
pub fn countable(ci: &str) -> bool {
    ci != backstop::CI_UNREADABLE && ci != NOTHING_FAILING_TOKEN && ci.starts_with("p0:")
}

/// The breaker ([module docs](self#the-park)): the cause at least `k` of
/// `holds` are held on, when `main` reads red; `None` otherwise. Two causes
/// past `k` go to the one holding more PRs, then the lower token. Pure.
#[must_use]
pub fn decide(holds: &Holds, k: usize, main_red: bool) -> Option<Cause> {
    if !main_red {
        return None;
    }
    let mut groups: BTreeMap<&str, Cause> = BTreeMap::new();
    for (pr, held) in &holds.holds {
        if !countable(&held.ci) {
            continue;
        }
        let cause = groups.entry(held.ci.as_str()).or_insert_with(|| Cause {
            ci: held.ci.clone(),
            prs: BTreeMap::new(),
            failing: Vec::new(),
        });
        if cause.failing.is_empty() {
            cause.failing.clone_from(&held.failing);
        }
        cause.prs.insert(*pr, held.clone());
    }
    groups
        .into_values()
        .filter(|c| c.holds() >= k)
        .max_by_key(|c| (c.holds(), std::cmp::Reverse(c.ci.clone())))
}

/// The item's marker line for `ci`.
#[must_use]
pub fn marker(ci: &str) -> String {
    format!("{MARKER_PREFIX}{ci} -->")
}

/// The `ci=` a body's marker names: the first line that opens with the
/// marker. A marker quoted mid-sentence does not count.
#[must_use]
pub fn body_ci(body: &str) -> Option<&str> {
    body.lines().find_map(|l| {
        let rest = l.trim_start().strip_prefix(MARKER_PREFIX)?;
        let (ci, _) = rest.split_once("-->")?;
        let ci = ci.trim();
        (!ci.is_empty()).then_some(ci)
    })
}

/// The repo-level items among a listing's rows: the open issues labelled
/// `loom:operator` whose body carries the marker, by an author `trusts` (an
/// outsider's marker is content, not control), by number. Pure.
#[must_use]
pub fn open_items(rows: &[RestIssue], trusts: impl Fn(&RestIssue) -> bool) -> Vec<(u32, &str)> {
    let mut out: Vec<_> = rows
        .iter()
        .filter(|r| !r.is_pull_request)
        .filter(|r| r.labels.iter().any(|l| l == backstop::OPERATOR_LABEL))
        .filter(|r| trusts(r))
        .filter_map(|r| Some((r.number, body_ci(r.body.as_deref()?)?)))
        .collect();
    out.sort_by_key(|(n, _)| *n);
    out
}

/// Why the lane left, or would leave, its park on a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnparkWhy {
    /// The cause stopped tripping, or `main` stopped reading red.
    Cleared,
    /// Another cause trips while this one was parked.
    CauseChanged,
    /// A human closed the repo-level item while parked.
    OperatorClosed,
}

impl UnparkWhy {
    /// The wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cleared => "cleared",
            Self::CauseChanged => "cause_changed",
            Self::OperatorClosed => "operator_closed",
        }
    }
}

/// One forge change [`plan`] asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// A park edge: the lane parks on `cause`. The item is filed unless one
    /// is open (`item`).
    Park { cause: Cause, item: Option<u32> },
    /// Still parked on `cause`; the item is filed when `item` is `None`.
    Stay { cause: Cause, item: Option<u32> },
    /// The lane left its park on `ci`.
    Unpark { ci: String, why: UnparkWhy },
    /// Close the item `issue` of token `ci`: the lane is no longer parked on
    /// it (`why`).
    Close {
        issue: u32,
        ci: String,
        why: UnparkWhy,
    },
    /// A second item of the parked token: close it, keeping `of`.
    CloseDuplicate { issue: u32, ci: String, of: u32 },
}

/// The park a host remembers for one token.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ParkedOn {
    /// The token parked on.
    ci: String,
    /// The repo item once filed or seen: a failed file is retried, a filed
    /// one is not repeated.
    item: Option<u32>,
    /// The item was seen open in a listing: its absence from a later fresh
    /// listing is a human's close.
    seen: bool,
}

/// Per-repo memory across ticks on this host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Memory {
    parked: Option<ParkedOn>,
    /// Tokens whose item a human closed: not parked again until the token
    /// stops tripping.
    suppressed: BTreeSet<String>,
}

/// This tick's actions, and whether the lane is parked
/// ([module docs](self#the-item)). `want` is [`decide`]'s answer, `open` the
/// repo-level items the listing shows ([`open_items`]); on a `stale` listing
/// nothing is closed and no absence is read as a close. Pure.
pub fn plan(
    want: Option<Cause>,
    open: &[(u32, String)],
    stale: bool,
    mem: &mut Memory,
) -> (Vec<Action>, Option<Cause>) {
    let mut actions = Vec::new();
    let Some(cause) = want else {
        // The breaker reset: the token stopped tripping, or `main` reads green.
        mem.suppressed.clear();
        if let Some(parked) = mem.parked.take() {
            actions.push(Action::Unpark {
                ci: parked.ci,
                why: UnparkWhy::Cleared,
            });
        }
        if !stale {
            actions.extend(open.iter().map(|(n, ci)| Action::Close {
                issue: *n,
                ci: ci.clone(),
                why: UnparkWhy::Cleared,
            }));
        }
        return (actions, None);
    };
    let ci = cause.ci.as_str();
    // The oldest item of the token is the one kept, whatever order `open` is in.
    let mut mine: Vec<u32> = open
        .iter()
        .filter(|(_, c)| c == ci)
        .map(|(n, _)| *n)
        .collect();
    mine.sort_unstable();
    let was = mem.parked.take();
    let same = was.clone().filter(|p| p.ci == cause.ci);
    let why = if same.is_some() || was.is_none() {
        UnparkWhy::Cleared
    } else {
        UnparkWhy::CauseChanged
    };
    // The items the lane is no longer parked on: another token's, and the
    // token's own duplicates. Nothing is closed on a stale listing.
    let closes = |why: UnparkWhy| -> Vec<Action> {
        if stale {
            return Vec::new();
        }
        let mut closes: Vec<Action> = open
            .iter()
            .filter(|(_, c)| c != ci)
            .map(|(n, c)| Action::Close {
                issue: *n,
                ci: c.clone(),
                why,
            })
            .collect();
        if let Some(&of) = mine.first() {
            closes.extend(mine[1..].iter().map(|&n| Action::CloseDuplicate {
                issue: n,
                ci: cause.ci.clone(),
                of,
            }));
        }
        closes
    };
    if let Some(parked) = was.as_ref().filter(|_| same.is_none()) {
        actions.push(Action::Unpark {
            ci: parked.ci.clone(),
            why,
        });
    }
    if let Some(mut parked) = same {
        parked.item = mine.first().copied().or(parked.item);
        parked.seen |= !mine.is_empty();
        if parked.seen && mine.is_empty() && !stale {
            // The item a listing showed open is gone from a fresh one: a
            // human closed it, and the lane is drawn again for this token.
            mem.suppressed.insert(cause.ci.clone());
            actions.push(Action::Unpark {
                ci: cause.ci.clone(),
                why: UnparkWhy::OperatorClosed,
            });
            actions.extend(closes(UnparkWhy::Cleared));
            return (actions, None);
        }
        let item = parked.item;
        mem.parked = Some(parked);
        actions.push(Action::Stay {
            cause: cause.clone(),
            item,
        });
        actions.extend(closes(UnparkWhy::Cleared));
        return (actions, Some(cause));
    }
    if mem.suppressed.contains(&cause.ci) {
        actions.extend(closes(why));
        return (actions, None);
    }
    let item = mine.first().copied();
    mem.parked = Some(ParkedOn {
        ci: cause.ci.clone(),
        item,
        seen: item.is_some(),
    });
    actions.push(Action::Park {
        cause: cause.clone(),
        item,
    });
    actions.extend(closes(why));
    (actions, Some(cause))
}

/// The title of the repo-level item.
#[must_use]
pub fn title_for(cause: &Cause) -> String {
    format!(
        "Review lane parked: main red, {} PR{} held for one cause",
        cause.holds(),
        if cause.holds() == 1 { "" } else { "s" }
    )
}

/// The body of the repo-level item: the operator's reason line first (a
/// `label-state-machine.md` "Routing to a human" hold), then the marker,
/// then the evidence.
#[must_use]
pub fn body_for(cause: &Cause, k: usize) -> String {
    let mut out = format!(
        "Operator reason: decision — `main` reads red and {} open PR{} in this repo {} held for \
         the same cause, so Judge and Doctor are not drawn here until it clears.\n\n{}\n\n",
        cause.holds(),
        if cause.holds() == 1 { "" } else { "s" },
        if cause.holds() == 1 { "is" } else { "are" },
        marker(&cause.ci)
    );
    out.push_str(
        "**Held for the operator (#15971).** Each PR below carries its own `loom:operator` hold \
         (#15967): its review passes at one head ended without a change. They all fail the same \
         way, so this item names the cause once for all of them, and the repo's other PRs stop \
         spending Judge and Doctor passes that cannot reach a verdict.\n\n",
    );
    out.push_str("| PR | Head | Passes | Role |\n|---|---|---|---|\n");
    for (pr, held) in &cause.prs {
        out.push_str(&format!(
            "| #{pr} | `{}` | {} | {} |\n",
            held.head.chars().take(12).collect::<String>(),
            held.count,
            held.role.as_str()
        ));
    }
    out.push_str("\n**Failing at the held heads:** ");
    if cause.failing.is_empty() {
        out.push_str(&format!("not read; the cause is CI token `{}`.\n", cause.ci));
    } else {
        let failing: Vec<String> = cause.failing.iter().map(|c| format!("`{c}`")).collect();
        out.push_str(&format!("{}\n", failing.join(", ")));
    }
    out.push_str(&format!(
        "\nOptions, best first:\n\n\
         1. **Fix `main`.** With the check green, each held PR's hold lifts on its own CI \
         change and its review reaches a verdict.\n\
         2. **Close this item** to draw Judge and Doctor again for this cause. The per-PR holds \
         stay; the lane parks again once fewer than {k} PRs are held on it and {k} are again.\n\n\
         The daemon closes this item when `main` no longer reads red or fewer than {k} PRs are \
         held on this cause. Threshold: `hyperparameters.rework.reviewLaneParkHolds` (default \
         {DEFAULT_K}).\n"
    ));
    out
}

/// The comment the daemon leaves on the item it closes.
#[must_use]
pub fn close_comment(why: UnparkWhy, k: usize) -> String {
    match why {
        UnparkWhy::Cleared => format!(
            "`main` no longer reads red, or fewer than {k} PRs are held on this cause. The \
             review lane is drawn again; closed by the daemon (#15971)."
        ),
        UnparkWhy::CauseChanged => {
            "Another cause now trips the breaker; its item replaces this one. The review lane \
             is drawn again for this cause; closed by the daemon (#15971)."
                .to_string()
        }
        UnparkWhy::OperatorClosed => String::new(),
    }
}

/// The forge I/O a reconcile needs, so tests run without a network.
pub trait ParkForge {
    /// Create the repo-level item; its number.
    fn create(&mut self, title: &str, body: &str, labels: &[String]) -> Result<u32, String>;
    /// Post a comment on `issue`.
    fn comment(&mut self, issue: u32, body: &str) -> Result<(), String>;
    /// Close `issue` as completed.
    fn close(&mut self, issue: u32) -> Result<(), String>;
}

/// What [`apply`] did: the log and span unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    /// The lane parked on `ci`, which holds `holds` PRs.
    Parked { ci: String, holds: usize },
    /// The repo item `issue` of `ci` was filed.
    Filed { ci: String, issue: u32 },
    /// The lane left its park on `ci`.
    Unparked { ci: String, why: UnparkWhy },
    /// The repo item `issue` of `ci` was closed.
    Closed {
        ci: String,
        issue: u32,
        why: UnparkWhy,
    },
    /// A second item of `ci`, `issue`, was closed as a duplicate of `of`.
    ClosedDuplicate { ci: String, issue: u32, of: u32 },
}

/// [`plan`] and [`apply`] in one step: this tick's changes, and whether the
/// lane is parked — which the plan alone decides, so a write that fails
/// leaves the item for the next tick.
pub fn reconcile<F: ParkForge>(
    forge: Option<&mut F>,
    want: Option<Cause>,
    open: &[(u32, String)],
    stale: bool,
    k: usize,
    mem: &mut Memory,
) -> (Vec<Applied>, Option<Cause>) {
    let (actions, park) = plan(want, open, stale, mem);
    (apply(forge, &actions, k, mem), park)
}

/// The forge changes [`plan`] asked for. A file that fails leaves `item`
/// `None`, so the next tick files again; a close is closed first and
/// explained after, so a close that keeps failing posts nothing.
pub fn apply<F: ParkForge>(
    mut forge: Option<&mut F>,
    actions: &[Action],
    k: usize,
    mem: &mut Memory,
) -> Vec<Applied> {
    let mut applied = Vec::new();
    for action in actions {
        match action {
            Action::Park { cause, item } => {
                applied.push(Applied::Parked {
                    ci: cause.ci.clone(),
                    holds: cause.holds(),
                });
                if item.is_none() {
                    if let Some(f) = forge.as_deref_mut() {
                        file(f, cause, k, mem, &mut applied);
                    }
                }
            }
            Action::Stay { cause, item: None } => {
                if let Some(f) = forge.as_deref_mut() {
                    file(f, cause, k, mem, &mut applied);
                }
            }
            Action::Stay { .. } => {}
            Action::Unpark { ci, why } => applied.push(Applied::Unparked {
                ci: ci.clone(),
                why: *why,
            }),
            Action::Close { issue, ci, why } => {
                let Some(f) = forge.as_deref_mut() else {
                    continue;
                };
                match f.close(*issue) {
                    Ok(()) => {
                        applied.push(Applied::Closed {
                            ci: ci.clone(),
                            issue: *issue,
                            why: *why,
                        });
                        if let Err(e) = f.comment(*issue, &close_comment(*why, k)) {
                            log::warn!("review_lane_park: comment on closed #{issue} failed: {e}");
                        }
                    }
                    Err(e) => log::warn!("review_lane_park: closing #{issue} failed: {e}"),
                }
            }
            Action::CloseDuplicate { issue, ci, of } => {
                let Some(f) = forge.as_deref_mut() else {
                    continue;
                };
                match f.close(*issue) {
                    Ok(()) => {
                        applied.push(Applied::ClosedDuplicate {
                            ci: ci.clone(),
                            issue: *issue,
                            of: *of,
                        });
                        let body = format!(
                            "Duplicate of #{of}: two hosts filed the repo item for the same cause \
                             at once, and the older one is kept (#15971)."
                        );
                        if let Err(e) = f.comment(*issue, &body) {
                            log::warn!("review_lane_park: comment on closed #{issue} failed: {e}");
                        }
                    }
                    Err(e) => log::warn!("review_lane_park: closing #{issue} failed: {e}"),
                }
            }
        }
    }
    applied
}

fn file<F: ParkForge>(
    forge: &mut F,
    cause: &Cause,
    k: usize,
    mem: &mut Memory,
    applied: &mut Vec<Applied>,
) {
    let labels: Vec<String> = ITEM_LABELS.iter().map(ToString::to_string).collect();
    match forge.create(&title_for(cause), &body_for(cause, k), &labels) {
        Ok(issue) => {
            if let Some(parked) = mem.parked.as_mut().filter(|p| p.ci == cause.ci) {
                parked.item = Some(issue);
            }
            applied.push(Applied::Filed {
                ci: cause.ci.clone(),
                issue,
            });
        }
        Err(e) => {
            log::warn!("review_lane_park: filing the repo item for ci={} failed: {e}", cause.ci)
        }
    }
}

// ---------------------------------------------------------------------------
// The production wiring
// ---------------------------------------------------------------------------

type HeldMaps = BTreeMap<String, Holds>;

fn held_maps() -> &'static Mutex<HeldMaps> {
    static MAPS: OnceLock<Mutex<HeldMaps>> = OnceLock::new();
    MAPS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Fold one release pass of `slug` into its holds ([`Holds::observe`]). The
/// lock is held for the fold only.
pub fn observe_holds(
    slug: &str,
    held: &BTreeSet<u32>,
    seen: impl IntoIterator<Item = (u32, Option<Held>)>,
) {
    held_maps()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(slug.to_string())
        .or_default()
        .observe(held, seen);
}

type Memories = BTreeMap<String, Memory>;

fn memories() -> &'static Mutex<Memories> {
    static MEMS: OnceLock<Mutex<Memories>> = OnceLock::new();
    MEMS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Whether `want == None` is only "not observed": the map has not accounted
/// for every held PR, so it cannot say the cause cleared. A cause that does
/// show (`Some`) is real whatever else is unread. Pure.
#[must_use]
pub fn lapsed(holds: &Holds, want: Option<&Cause>) -> bool {
    want.is_none() && !holds.settled()
}

/// Whether an action writes to the forge: a file or a close.
fn needs_write(action: &Action) -> bool {
    match action {
        Action::Park { item: None, .. } | Action::Stay { item: None, .. } => true,
        Action::Close { .. } | Action::CloseDuplicate { .. } => true,
        Action::Park { .. } | Action::Stay { .. } | Action::Unpark { .. } => false,
    }
}

/// The production forge: `gh` through the counted facade, writes as `--input`
/// JSON ([`crate::forge_comment`]), never a token in argv.
struct GhForge<'a> {
    gh: &'a Path,
    root: &'a Path,
    nwo: &'a str,
}

impl ParkForge for GhForge<'_> {
    fn create(&mut self, title: &str, body: &str, labels: &[String]) -> Result<u32, String> {
        let payload = serde_json::json!({ "title": title, "body": body, "labels": labels });
        let out = crate::forge_comment::gh_api_write_json(
            self.gh.as_os_str(),
            Some(self.root),
            "issue.create",
            crate::forge_call_stats::ops::ISSUE_CREATE,
            &format!("repos/{}/issues", self.nwo),
            None,
            &payload.to_string(),
        )
        .map_err(|e| e.replace("{what}", "issue create"))?;
        serde_json::from_str::<serde_json::Value>(&out)
            .ok()
            .and_then(|v| v.get("number")?.as_u64())
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| "the create response carried no issue number".to_string())
    }

    // Only ever after the close, so no later pass writes it: held, it is owed.
    fn comment(&mut self, issue: u32, body: &str) -> Result<(), String> {
        crate::gh_invocation::owed::post_comment(self.gh, self.root, self.nwo, issue, false, body)
    }

    fn close(&mut self, issue: u32) -> Result<(), String> {
        let payload = serde_json::json!({ "state": "closed", "state_reason": "completed" });
        crate::forge_comment::gh_api_write_json(
            self.gh.as_os_str(),
            Some(self.root),
            "issue.close",
            crate::forge_call_stats::ops::ISSUE_CLOSE_WITH_REASON,
            &format!("repos/{}/issues/{issue}", self.nwo),
            Some("PATCH"),
            &payload.to_string(),
        )
        .map(|_| ())
        .map_err(|e| e.replace("{what}", &format!("close #{issue}")))
    }
}

/// The production entry, once per repo per gather: the breaker over the
/// repo's holds, the repo item reconciled against `rows` (the listing the
/// gather read), and whether the lane is parked. `gh_bin` is the forge's
/// binary for `root`, `slug` its `owner/repo`; a `stale_listing` is the last
/// good one, so nothing is written and no absence is read as a close.
pub fn tick(
    slug: &str,
    root: &Path,
    gh_bin: &Path,
    rows: &[RestIssue],
    main_red: bool,
    stale_listing: bool,
) -> Option<Cause> {
    let k = crate::hyperparams::review_lane_park_holds(root);
    let holds = held_maps()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(slug)
        .cloned()
        .unwrap_or_default();
    let want = decide(&holds, k, main_red);
    if lapsed(&holds, want.as_ref()) {
        // Not observed yet (a cold map after a start, or a pass the read
        // budget cut short): the park state, the item and the suppression
        // memory stay as they are, and nothing is written — as on a stale
        // listing, no absence is read as the cause clearing.
        return None;
    }
    let policy = crate::comment_trust::TrustPolicy::for_root(root);
    let open: Vec<(u32, String)> = open_items(rows, |r| {
        policy.trusts(&crate::comment_trust::Author::new(
            r.author.as_deref(),
            r.author_association.as_deref(),
        ))
    })
    .into_iter()
    .map(|(n, ci)| (n, ci.to_string()))
    .collect();
    // Taken out of the map for the reconcile, so no lock is held across
    // forge I/O; put back on every path.
    let mut mem = memories()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(slug)
        .unwrap_or_default();
    // The forge gates — the rate-limit breaker (which counts a skipped pass)
    // and the write scope (which logs a denial) — are consulted only when
    // there is something to write.
    let (actions, park) = plan(want, &open, stale_listing, &mut mem);
    let writes = !stale_listing
        && actions.iter().any(needs_write)
        && !crate::rate_limit_breaker::global_skip_pass("review_lane_park")
        && crate::write_scope::gate_repo_with(root, slug, gh_bin, "review-lane park item (#15971)");
    let applied = if writes {
        apply(
            Some(&mut GhForge {
                gh: gh_bin,
                root,
                nwo: slug,
            }),
            &actions,
            k,
            &mut mem,
        )
    } else {
        apply(None::<&mut GhForge<'_>>, &actions, k, &mut mem)
    };
    memories()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(slug.to_string(), mem);
    for a in &applied {
        let (ci, holds, action, issue) = match a {
            Applied::Parked { ci, holds } => {
                log::warn!("work_finder: {slug} parked: main red, {holds} PRs held (#15971)");
                (ci, *holds, "parked", None)
            }
            Applied::Filed { ci, issue } => {
                log::warn!(
                    "work_finder: {slug}: filed repo item #{issue} for the parked review lane \
                     (#15971)"
                );
                (ci, 0, "filed", Some(*issue))
            }
            Applied::Unparked { ci, why } => {
                log::warn!(
                    "work_finder: {slug} unparked: {} (#15971)",
                    match why {
                        UnparkWhy::Cleared => "main no longer red or fewer PRs held",
                        UnparkWhy::CauseChanged => "another cause trips the breaker",
                        UnparkWhy::OperatorClosed => "the operator closed the repo item",
                    }
                );
                (ci, 0, "unparked", None)
            }
            Applied::Closed { ci, issue, why } => {
                log::warn!(
                    "work_finder: {slug}: closed repo item #{issue} ({}) (#15971)",
                    why.as_str()
                );
                (ci, 0, "closed", Some(*issue))
            }
            Applied::ClosedDuplicate { ci, issue, of } => {
                log::warn!(
                    "work_finder: {slug}: closed repo item #{issue} as a duplicate of #{of} \
                     (#15971)"
                );
                (ci, 0, "closed_duplicate", Some(*issue))
            }
        };
        emit(slug, ci, holds, action, issue);
    }
    park
}

/// One `review_lane.park` span: the repo, the cause's token, how many PRs it
/// holds, what changed, and the item.
fn emit(slug: &str, ci: &str, holds: usize, action: &str, issue: Option<u32>) {
    use crate::telemetry::trace::{
        SpanName, SpanRecord, SpanStatus, TraceAttributes, TraceContext,
    };
    if !crate::observability::ops::spans_exported() {
        return;
    }
    let at = Utc::now();
    let name = SpanName::ReviewLanePark;
    let issue_key = issue.map_or_else(|| "-".to_string(), |n| n.to_string());
    let holds = holds.to_string();
    let instant = crate::telemetry::trace::instant(at);
    let context = TraceContext::derived(name.as_str(), &[slug, ci, &issue_key, action, &instant]);
    let mut attributes = TraceAttributes::new();
    attributes.insert("loom.repo".into(), slug.to_string());
    attributes.insert("loom.review_lane_park.ci".into(), ci.to_string());
    attributes.insert("loom.review_lane_park.holds".into(), holds);
    attributes.insert("loom.review_lane_park.action".into(), action.to_string());
    if let Some(n) = issue {
        attributes.insert("loom.issue".into(), n.to_string());
    }
    crate::telemetry::trace::provenance::stamp(&mut attributes);
    crate::observability::ops::emit_span(SpanRecord {
        context,
        parent_span_id: None,
        name,
        started_at: at,
        ended_at: at,
        status: SpanStatus::Ok,
        attributes,
        events: Vec::new(),
        links: Vec::new(),
    });
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "review_lane_park_tests.rs"]
mod tests;
