//! The ratification hold (#12992): Champion's hard hold on a PR whose merge
//! **is** the act that ratifies a spec or decision record.
//!
//! A chip repo's target spec or decision record can say "ratified on merge" /
//! "ratified only on human merge approval", or, with a status line, require the
//! two reviewer keys and the flip to `Ratified` of its own PR before that PR
//! merges (#15430). Merging such a PR decides something that belongs to the
//! operator, and every mechanical merge criterion can pass on it
//! (2AMLogic/sky130-dsp-fft#6 would have merged in the 2026-10-20 shadow run).
//! This module is the mechanical detector plus the hold's state machine;
//! `champion-ratification-hold.md` is the tick that applies [`decide`]'s
//! answer, `defaults/docs/ratification-hold.md` the rationale.
//!
//! # What makes it a *hard* hold
//!
//! - It is a pure function of the PR's **head contents** ([`scan`]), so a
//!   re-evaluation is deterministic.
//! - No `champion.standingAuthorizations` class is ever consulted for it
//!   (`standing_auth_eval` runs only inside `merge-risk`/`critical-files`), and the #12950
//!   self-release path skips it: the hold's own marker ([`HOLD_MARKER`]) is
//!   what [`super::standing_hold`] reads, and [`super::HoldKind::Ratification`]
//!   outranks the other holds there.
//! - It is released by a **person's comment** ([`release_due`]) or by the
//!   **two reviewer keys** approving the current head (#16711), never by the
//!   label's absence (the critical-file hold's #9016 rule is deliberately NOT
//!   reused): a hand-removed `loom:blocked` is re-asserted by the next tick.
//!
//! # Ratified by the keys (#16711)
//!
//! Operator ruling 2026-12-03 (#16708): the EE and market keys are enough to
//! ratify by merge, without operator sign-off; the operator keeps a 24-hour
//! **post-merge veto** (`defaults/docs/ratification-lane.md`). When both
//! trusted keys approve the PR's current head
//! ([`crate::role_runner::ratification_gate::evaluate_gate`]), [`decide`]
//! answers [`Action::Keys`]: the tick records [`RELEASED_MARKER`] with a
//! [`KEYS_LINE`] at this head — the same released state every reader already
//! honours — and continues to the other criteria. A separate standing hold
//! (merge-risk, critical-file, a permission increase) is not waived. A push
//! re-arms, since the keys name the old head.
//!
//! # The ee key's rejection goes to Doctor (#16715)
//!
//! A review can land after the hold notice. When the ee key's effective
//! marker at the head says `verdict=request-changes`, the PR is not one the
//! operator can release (the keys do not approve) and not one Doctor's queue
//! lists while it is held. [`decide`] then answers [`Action::Doctor`] instead
//! of `Hold`/`Stands` — on the first tick and on an already-held one alike —
//! and the tick moves the verdict labels (`loom:changes-requested` on,
//! `loom:pr` off) and posts one comment linking the ee review. It mirrors
//! 2am's `scripts/ratify-key.sh release` (2AMLogic/2am#9225), gates included
//! ([`routing_gate`]): a key whose reviewer is an author of the PR, or two
//! keys from one session, never routes a PR — the operator decides. A market
//! `escalate` / `uncompetitive` under an approving ee key stays with the
//! operator too. The routing notice opens with [`RELEASED_MARKER`] so every
//! reader of the released state already ends the episode; its [`DOCTOR_LINE`]
//! makes a repeat tick at that head answer [`Action::Routed`] (quiet, but the
//! pass stops: nothing may merge a head the ee key rejected) and a moved head
//! re-arm with a fresh hold for the keys to review.
//!
//! The marker strings are a wire format: they live in comments on open PRs.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::role_runner::ratification_lane::{KeyStatus, LaneStatus, Review, ReviewApps};

/// The hold notice's first line.
pub const HOLD_MARKER: &str = "<!-- champion:ratification-hold -->";
/// An episode closed because the head no longer declares ratification-by-merge.
pub const CLEARED_MARKER: &str = "<!-- champion:ratification-hold-cleared -->";
/// A trusted person released the hold (`clear the hold — …`).
pub const RELEASED_MARKER: &str = "<!-- champion:ratification-release-respected -->";
/// The second line of a [`RELEASED_MARKER`] notice the keys released
/// (#16711), followed by ` head=<sha> -->`. The notice still opens with
/// [`RELEASED_MARKER`], so every reader of the released state is unchanged;
/// this line tells the keys' release from a person's when auditing a veto.
pub const KEYS_LINE: &str = "<!-- champion:ratification-keys-pass";
/// The third line of a [`RELEASED_MARKER`] notice that routed the PR to
/// Doctor (#16715), followed by ` head=<sha> -->`. The notice opens with
/// [`RELEASED_MARKER`] on purpose: every reader of the released state
/// (`standing_hold`, the merge-queue clear gate, Doctor's and the digest's
/// selectors) already ends the hold's episode on it. This line tells the
/// routing from a release when the episode is read back — at the head it
/// records the PR is Doctor's ([`Action::Routed`]), never `None`, which
/// would let the pass continue.
pub const DOCTOR_LINE: &str = "<!-- champion:ratification-doctor";
/// The park record `reason` of the hold.
pub const HOLD_REASON: &str = "champion ratification hold";

/// Resolve both keys from the same complete, trusted REST listing that a hold
/// notice or a dispatch decision sees. A malformed record makes the status unknown.
pub fn trusted_key_status(nwo: &str, pr: u64, head: &str, records: &[Value]) -> Option<LaneStatus> {
    trusted_key_status_in_forms(&ReviewApps::default(), nwo, pr, head, records, Ok(&[]))
        .ok()
        .flatten()
}

/// [`trusted_key_status`] under the forms that count in `apps` (#17858):
/// the same [`resolve_status_in_forms`] the gate, the lane and the status
/// report read a key through. `reviews` is the PR's formal review history,
/// or why it could not be read — an unread one is `Err` under a config that
/// counts App reviews, and ignored under `Comments`. A malformed comment
/// record makes the status unknown (`None`).
pub fn trusted_key_status_in_forms(
    apps: &ReviewApps,
    nwo: &str,
    pr: u64,
    head: &str,
    records: &[Value],
    reviews: Result<&[Review], &str>,
) -> Result<Option<LaneStatus>, String> {
    use crate::role_runner::ratification_lane::{resolve_status_in_forms, MarkerComment};
    let comments = records
        .iter()
        .map(MarkerComment::from_record)
        .collect::<Option<Vec<_>>>();
    let Some(comments) = comments else {
        return Ok(None);
    };
    Ok(Some(resolve_status_in_forms(apps, head, nwo, pr, &comments, reviews)?))
}

/// Bind a notice to the two reviews it actually considered. Include the
/// verdict, reviewer and EE classification so an edit that changes the
/// gate wakes Champion — and so does a review landing as an App's where a
/// comment's stood, or the reverse. A comment marker serializes exactly as
/// it did before App reviews existed, so a standing notice over comment
/// markers still covers its reviews after the upgrade.
pub fn review_stamp(status: Option<&LaneStatus>) -> String {
    use crate::role_runner::ratification_lane::MarkerForm;
    let Some(status) = status else {
        return "unreadable".into();
    };
    let reviews = [&status.ee, &status.market].map(|key| {
        key.effective.as_ref().map(|m| {
            let fields = serde_json::json!([
                m.comment_id,
                &m.verdict,
                &m.reviewer,
                m.ee_classification,
                m.row_list
            ]);
            match m.form {
                MarkerForm::Comment => fields,
                MarkerForm::Review => {
                    let mut tagged = vec![serde_json::json!(m.form.wire())];
                    tagged.extend(fields.as_array().cloned().unwrap_or_default());
                    serde_json::Value::Array(tagged)
                }
            }
        })
    });
    crate::short_hash::short_sha16(&serde_json::json!(reviews).to_string())
}

/// Whether this notice recorded the current effective review pair.
pub fn notice_covers_reviews(body: &str, stamp: &str) -> bool {
    let marker = format!("<!-- champion:ratification-reviews {stamp} -->");
    body.lines().any(|line| line == marker)
}

/// Path globs of the files that can declare ratification. A pattern with a `/`
/// matches the whole path; one without matches the basename
/// ([`crate::main_health_gate::glob_matches`]).
pub const DEFAULT_PATHS: [&str; 5] = [
    "spec/**",
    "ratification/**",
    "decisions/**",
    "docs/decisions/**",
    "*decision*.md",
];

/// Built-in ratification phrases (regexes, matched case-insensitively against
/// the file with markdown emphasis stripped). A repo extends, never replaces,
/// this list (`champion.ratificationPhrases`).
pub const DEFAULT_PHRASES: [&str; 3] = [
    r"ratified\s+(on|by)\s+(merge|the\s+operator)",
    r"ratified\s+only\s+(on|by)",
    r"merging\s+this\s+pr\s+(is|ratifies)",
];

/// A `Status: Proposed|Ratified` line: a hold only when the file also carries
/// a ratification clause ([`CLAUSE`]), so a bare status line never holds.
/// `Partially Ratified` is that status too (#17492): an operator ruling can
/// ratify part of a record and leave the rest proposed, and the record's own
/// clause still decides whether its merge is the ratification act.
pub(crate) const STATUS: &str = r"status:\s*(proposed|ratified|partially[\s-]+ratified)\b";
/// The record can identify its own PR directly or by what that PR carries.
const CURRENT_PR: &str = concat!(
    r"(?:\b(?:this|the\s+current|(?:that|the|its|their|this)\s+(?:same|own|record['’]s\s+own))",
    r"\s+(?:pr|pull\s+request)\b",
    r"|\bthe\s+(?:pr|pull\s+request)\s+(?:(?:that|which)\s+carries|carrying)",
    r"\s+(?:it|(?:this|the)\s+(?:decision(?:\s+record)?|record|spec(?:ification)?))\b)",
);
/// "ratif…" within one clause of a merge / approval / operator. The caller
/// bounds a clause at paragraph and sentence ends and opens its soft wraps,
/// so the same words match however an editor wrapped them
/// (#17492).
static CLAUSE: LazyLock<Regex> = LazyLock::new(|| {
    let act =
        r"ratif\w*[^.\n]{0,80}\b(merge|merging|merged|approv\w*|operator(?:['’]s)?\s+ratif\w*)\b";
    let subject = format!(
        r"(?:\b(?:merge\s+of|merging)\s+{CURRENT_PR}|{CURRENT_PR}['’]s\s+merge|\bon\s+merge,?\s+{CURRENT_PR})"
    );
    compile(&format!(
        r"{act}|{subject}\s+(?:ratifies|will\s+ratify|is\s+the\s+ratification)\b"
    ))
});

/// A Markdown blank line, including a whitespace-only line or a CRLF break.
static PARAGRAPH_BREAK: LazyLock<Regex> = LazyLock::new(|| compile(r"\n\s*\n"));

/// Complete denials and deferrals in proposed decision records. Both anchors
/// matter: a qualifier or a second declaration makes the passage ambiguous.
static EXPLICIT_DEFERRAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\A(?:",
        r"(?:it\s+is\s+)?not\s+ratified\s+by\s+merging\s+this\s+pr",
        r"|(?:this\s+pr\s+)?does\s+not\s+ratify\s+on\s+merge",
        r"|(?:it\s+is\s+not\s+ratified,\s+and\s+)?",
        r"merging\s+(?:this\s+pr|the\s+pr\s+that\s+carries\s+it)\s+does\s+not\s+ratify\s+it",
        r"(?:\s+or\s+complete\s+t[0-9]+\s+item\s+[0-9]+)?",
        r"|ratification\s+is\s+a\s+separate(?:,\s+operator-approved)?\s+pr",
        r"(?:\s+that\s+flips\s+this\s+status\s+line)?",
        r")\z",
    ))
    .expect("static deferral regex")
});

/// The repo's additions to the detector (`champion.ratificationPaths`,
/// `champion.ratificationPhrases`). Additive only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Config {
    pub paths: Vec<String>,
    pub phrases: Vec<String>,
}

impl Config {
    /// From the effective config document (`champion.*`). Absent or
    /// non-string entries are ignored.
    #[must_use]
    pub fn from_effective(effective: &Value) -> Self {
        let list = |key: &str| -> Vec<String> {
            crate::config_resolver::get_path(effective, key)
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        };
        Config {
            paths: list("champion.ratificationPaths"),
            phrases: list("champion.ratificationPhrases"),
        }
    }
}

/// One file of a PR's change list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    pub filename: String,
    pub previous_filename: Option<String>,
    /// The REST `status` (`added`, `modified`, `removed`, `renamed`, …).
    pub status: String,
    /// The file's content at the PR head. `None` when it could not be read.
    pub head_content: Option<String>,
}

/// What [`scan`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// No changed file declares ratification-by-merge.
    Clear,
    /// These files do (head path of each).
    Hold(Vec<String>),
    /// A candidate file's head content could not be read. Fail closed: never a
    /// `Clear`.
    Unreadable(Vec<String>),
}

fn compile(pat: &str) -> Regex {
    Regex::new(&format!("(?is){pat}"))
        .or_else(|_| Regex::new(&format!("(?is){}", regex::escape(pat))))
        .expect("an escaped literal is always a valid regex")
}

/// The text immediately before a period can end in a Markdown list marker.
/// Allow indentation, block quotes and enclosing list markers on the same line.
fn ends_in_list_ordinal(passage: &str) -> bool {
    let line = passage.rsplit(['\r', '\n']).next().unwrap_or(passage);
    line.ends_with(|c: char| c.is_ascii_digit())
        && line.bytes().all(|b| {
            b.is_ascii_digit() || matches!(b, b' ' | b'\t' | b'>' | b'-' | b'+' | b'.' | b')')
        })
}

/// Whether the file (or the name it was renamed from) is a spec/decision path.
#[must_use]
pub fn is_candidate(f: &ChangedFile, cfg: &Config) -> bool {
    let globs: Vec<&str> = DEFAULT_PATHS
        .iter()
        .copied()
        .chain(cfg.paths.iter().map(String::as_str))
        .collect();
    std::iter::once(f.filename.as_str())
        .chain(f.previous_filename.as_deref())
        .any(|p| {
            globs
                .iter()
                .any(|g| crate::main_health_gate::glob_matches(g, p))
        })
}

/// #15430: the reviewer pair a record can require of its own PR — the lane's
/// two keys, or the "two independent reviews" of the chip repos' rule. A plain
/// `two reviews` or `two code reviews` is an ordinary review request.
/// #15456: `key(s)` names the pair by itself, so up to two words may sit
/// between it and `both` / `two` (`two keys`, `both ratification keys`,
/// `both of the keys`), and the named pair needs no quantifier (`the EE and
/// market keys`). `review(s)` keeps its closed adjective set. `independent
/// review` matches in the singular too: the false hold costs one operator
/// comment.
const KEY_REVIEWS: &str = concat!(
    r"\b(?:",
    r"both\s+(?:(?:independent|reviewer|key)\s+)*(?:keys?|reviews?)",
    r"|two\s+(?:(?:independent|key|reviewer)\s+)+",
    r"(?:ee\s+and\s+market\s+)?(?:keys?|reviews?|reviewers?)",
    r"|independent\s+(?:ee\s+and\s+market\s+)?",
    r"(?:reviewer\s+)?(?:keys?|reviews?|reviewers?)",
    r"|(?:both|two)\s+(?:\w+\s+){0,2}keys?",
    r"|(?:the\s+)?ee\s+and\s+market\s+(?:\w+\s+){0,2}keys?",
    r")\b",
);

/// #15430: the record's own PR — its merge, or the PR named as such. A
/// "separate" or "later" PR is a deferral, not this PR.
static OWN_PR: LazyLock<Regex> = LazyLock::new(|| compile(CURRENT_PR));
static MERGE: LazyLock<Regex> = LazyLock::new(|| compile(r"\b(?:merges?|merging|merged)\b"));
static RATIFICATION: LazyLock<Regex> = LazyLock::new(|| compile(r"ratif\w*"));
const FUTURE_PR: &str = concat!(
    r"\b(?:(?:a|the|that)\s+)?(?:later|separate|future|subsequent|next|another|follow[- ]up)",
    r"(?:,\s*operator-approved)?\s+(?:pr|pull\s+request)\b",
);
static OTHER_PR: LazyLock<Regex> = LazyLock::new(|| compile(FUTURE_PR));

/// Bind a future PR to the action it performs or supplies. A reference to a
/// future PR elsewhere in the clause does not defer a current merge.
static FUTURE_PR_ACTION: LazyLock<Regex> = LazyLock::new(|| {
    compile(&format!(
        concat!(
            r"\b(?:merge\s+of|approval\s+of|merging|approving|ratified\s+(?:in|on|by)",
            r"|ratification\s+(?:is(?:\s+deferred\s+to)?|(?:happens|occurs)\s+in))\s+{pr}",
            r"|{pr}(?:['’]s\s+(?:merge|approval)",
            r"|\s+(?:(?:is|gets|has\s+been|will(?:\s+be)?)\s+)?",
            r"(?:merge[ds]?|approve[ds]?|ratif(?:y|ies)))\b",
        ),
        pr = FUTURE_PR,
    ))
});

/// Whether `content` declares that merging ratifies it, or that the record
/// requires the reviewer pair of its own PR before it merges. Markdown
/// emphasis and code ticks are dropped first (`ratified **on merge**`); a
/// phrase inside a fence or quote still counts: a false hold costs one
/// operator comment, a false pass ratifies a spec.
#[must_use]
pub fn declares_ratification(content: &str, cfg: &Config) -> bool {
    let text = strip_emphasis(content);
    let phrases = DEFAULT_PHRASES
        .iter()
        .copied()
        .chain(cfg.phrases.iter().map(String::as_str));
    if phrases.map(compile).any(|re| re.is_match(&text)) {
        return true;
    }
    let status = compile(STATUS);
    if !status.is_match(&text) {
        return false;
    }
    let mut conditional_heading = None;
    let mut conditional_lead = false;
    for paragraph in PARAGRAPH_BREAK.split(content) {
        let blocks = clause_blocks(paragraph);
        let ratification = blocks
            .iter()
            .any(|block| RATIFICATION.is_match(&block.text));
        let mut reviews = ReviewRequirement::default();
        for block in blocks {
            let condition = ends_with_condition(&block);
            if let Some(level) = block.heading_level {
                // A subheading inherits its parent's condition. A sibling or
                // higher heading starts a section outside that condition.
                if conditional_heading.is_none_or(|parent| level <= parent) {
                    conditional_heading = condition.then_some(level);
                }
                conditional_lead = false;
            }
            if ratification
                && declares_in_block(
                    &block.text,
                    conditional_heading.is_some() || conditional_lead,
                    &status,
                    &mut reviews,
                )
            {
                return true;
            }
            conditional_lead = condition;
        }
        if reviews.pair && reviews.own_merge_or_pr {
            return true;
        }
    }
    false
}

/// Identify the condition governing a heading's section or a prose lead's next block.
/// In prose a dot followed by a lowercase continuation (e.g. "Acme Inc.
/// withholds consent") is ambiguous, so keep it in the lead.
fn ends_with_condition(block: &ClauseBlock) -> bool {
    static CONDITION: LazyLock<Regex> = LazyLock::new(|| {
        compile(
            r"\b(if|unless|when|until|should|provided|once|except|only|whether|without|absent|lacking|failing)\b",
        )
    });
    // A lead that ends in a colon introduces what follows; abbreviation dots
    // ("Dr. Smith") inside it must not cut the condition off.
    let text = &block.text;
    if block.heading_level.is_some() || text.ends_with(':') {
        return CONDITION.is_match(text);
    }
    let start = text
        .rmatch_indices(['.', '!', '?'])
        .find(|(i, mark)| {
            let tail = &text[i + 1..];
            tail.starts_with(char::is_whitespace)
                && (*mark != "."
                    || (tail.trim_start().starts_with(char::is_uppercase)
                        && !ends_in_abbreviation(&text[..*i])))
        })
        .map_or(0, |(i, _)| i + 1);
    CONDITION.is_match(&text[start..])
}

/// Whether the text before a dot ends in a common abbreviation or initial.
fn ends_in_abbreviation(before: &str) -> bool {
    const ABBREVIATIONS: &[&str] = &[
        "dr", "mr", "mrs", "ms", "prof", "inc", "ltd", "llc", "corp", "co", "st", "jr", "sr", "vs",
        "etc", "no", "gen", "sen", "rep", "hon",
    ];
    let word = before
        .rsplit(|c: char| !c.is_alphanumeric())
        .next()
        .unwrap_or("");
    word.chars().count() == 1 || ABBREVIATIONS.contains(&word.to_lowercase().as_str())
}

fn strip_emphasis(text: &str) -> String {
    // Whole-file phrase matching must keep a star bullet between words in
    // different list items. Only the emphasis and code delimiters disappear.
    static MARKUP: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?m)^([ \t]*\*[ \t])|[*_`]").expect("static markdown delimiter regex")
    });
    MARKUP.replace_all(text, "$1").into_owned()
}

struct ClauseBlock {
    text: String,
    heading_level: Option<usize>,
}

/// Open soft wraps. Read block boundaries from the Markdown source before
/// stripping emphasis: a leading `* ` starts a new bullet.
fn clause_blocks(passage: &str) -> Vec<ClauseBlock> {
    let mut blocks: Vec<ClauseBlock> = Vec::new();
    let mut starts_block = true;
    for raw in passage.lines() {
        let backslashes = raw.bytes().rev().take_while(|&b| b == b'\\').count();
        let escaped_break = !backslashes.is_multiple_of(2);
        let line = if escaped_break {
            &raw[..raw.len() - 1]
        } else {
            raw
        }
        .trim();
        if line.is_empty() {
            continue;
        }
        let title = line.trim_start_matches('#');
        let level = line.len() - title.len();
        let heading_level = ((1..=6).contains(&level)
            && (title.is_empty() || title.starts_with([' ', '\t'])))
        .then_some(level);
        let bullet = line
            .strip_prefix(['-', '*', '+'])
            .and_then(|item| item.strip_prefix([' ', '\t']));
        let ordered_item = line.split_once(['.', ')']).is_some_and(|(n, rest)| {
            !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && rest.starts_with(' ')
        });
        let text = strip_emphasis(bullet.unwrap_or(line).trim_start());
        if starts_block || heading_level.is_some() || bullet.is_some() || ordered_item {
            blocks.push(ClauseBlock {
                text,
                heading_level,
            });
        } else if let Some(block) = blocks.last_mut() {
            block.text.push(' ');
            block.text.push_str(&text);
        }
        starts_block = heading_level.is_some() || escaped_break || raw.ends_with("  ");
    }
    blocks
}

/// A reviewer requirement follows the PR named in the prose. After a
/// deferral, "before it merges" still refers to that other PR.
#[derive(Default)]
struct ReviewRequirement {
    other_pr: bool,
    pair: bool,
    own_merge_or_pr: bool,
}

impl ReviewRequirement {
    /// Accumulate requirements for this PR and identify the action attached
    /// to another PR. "When it is merged" can refer back to that PR.
    fn observe(&mut self, part: &str) -> Option<&'static Regex> {
        static PAIR: LazyLock<Regex> = LazyLock::new(|| compile(KEY_REVIEWS));
        static MERGE_REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
            compile(
                r"\b(?:(?:it|that\s+(?:pr|pull\s+request))\s+(?:merges|(?:is|gets)\s+merged)|its\s+merge)\b",
            )
        });
        let own = OWN_PR.is_match(part);
        let future_action = if FUTURE_PR_ACTION.is_match(part) {
            Some(&*FUTURE_PR_ACTION)
        } else if !own && self.other_pr && MERGE_REFERENCE.is_match(part) {
            Some(&*MERGE_REFERENCE)
        } else {
            None
        };
        if own || OTHER_PR.is_match(part) {
            self.other_pr = future_action.is_some() || !own;
        }
        if !self.other_pr {
            self.pair |= PAIR.is_match(part);
            self.own_merge_or_pr |= own || MERGE.is_match(part);
        }
        future_action
    }
}

fn declares_in_block(
    text: &str,
    conditional: bool,
    status: &Regex,
    reviews: &mut ReviewRequirement,
) -> bool {
    static COORDINATION: LazyLock<Regex> =
        LazyLock::new(|| compile(r";|,\s*(?:and|while)\s+|\s+\b(?:but|whereas)\s+"));
    static PR_COORDINATION: LazyLock<Regex> = LazyLock::new(|| {
        compile(&format!(r"(?:,\s*|\s+)\b(?:and|while)\s+({CURRENT_PR}|{FUTURE_PR})"))
    });
    // "When that PR merges" names the future merge. An exception or
    // prerequisite can leave the current PR's obligation ambiguous.
    static DEFERRAL_QUALIFIER: LazyLock<Regex> =
        LazyLock::new(|| compile(r"\b(?:if|unless|provided|except|without)\b"));
    let mut previous = "";
    for sentence in sentences(text) {
        let mut deferred = false;
        let mut independent_act = false;
        // A conjunction introducing a PR can start a new clause without a
        // comma. Keep conjunctions inside phrases like "EE and market keys".
        let clauses = PR_COORDINATION.replace_all(sentence, "; $1");
        for part in COORDINATION.split(&clauses) {
            let future_action = reviews.observe(part);
            if let Some(future_action) =
                future_action.filter(|_| !conditional && !DEFERRAL_QUALIFIER.is_match(part))
            {
                deferred = true;
                // Evaluate either side of the future action independently.
                // Its merge cannot supply the merge evidence for this PR.
                independent_act |= future_action
                    .split(part)
                    .any(|rest| merge_act(rest.trim(), previous, conditional, status));
            } else {
                independent_act |= merge_act(part.trim(), previous, conditional, status);
            }
        }
        // Scope a later PR's ratifying act and reviews to that PR. Check
        // independent clauses for a declaration about this merge. A complete
        // denial still needs the whole-sentence check for ambiguous periods.
        let holds = if deferred && !EXPLICIT_DEFERRAL.is_match(sentence) {
            independent_act
        } else {
            merge_act(sentence, previous, conditional, status)
        };
        if holds {
            return true;
        }
        previous = sentence;
    }
    false
}

fn merge_act(passage: &str, previous: &str, conditional: bool, status: &Regex) -> bool {
    static RATIFY_WITH_OPERATOR_APPROVAL: LazyLock<Regex> = LazyLock::new(|| {
        compile(concat!(
            r"\b(?:ratifies|ratify)\b[^.\n]{0,80}",
            r"\b(?:operator['’]s\s+(?:consent|sign[- ]off)",
            r"|(?:consent|sign[- ]off)\s+of\s+the\s+operator)\b",
        ))
    });
    let operator_approval = RATIFY_WITH_OPERATOR_APPROVAL.is_match(passage)
        && (OWN_PR.is_match(passage) || MERGE.is_match(passage));
    if !CLAUSE.is_match(passage) && !operator_approval {
        return false;
    }
    if conditional || !EXPLICIT_DEFERRAL.is_match(passage) {
        return true;
    }
    // A word-final dot can belong to an abbreviation ("Acme Inc. this PR ...").
    // An ordered list marker ("1. This PR ...") can introduce a conditional list.
    (previous.ends_with(char::is_alphabetic) || ends_in_list_ordinal(previous))
        && !status
            .find_iter(previous)
            .any(|m| m.end() == previous.len())
        && !EXPLICIT_DEFERRAL.is_match(previous)
}

/// Split at sentence-ending dots. Ellipses (including spaced ones) and dots
/// inside tokens such as item 5.1 keep the surrounding condition together.
fn sentences(text: &str) -> impl Iterator<Item = &str> {
    let mut start = 0;
    text.match_indices('.')
        .map(|(dot, _)| dot)
        .chain(std::iter::once(text.len()))
        .filter_map(move |end| {
            let before = &text[start..end];
            if let Some(after) = text.get(end + 1..) {
                if before.trim_end().ends_with('.')
                    || after.trim_start().starts_with('.')
                    || !(after.is_empty() || after.starts_with(char::is_whitespace))
                {
                    return None;
                }
            }
            start = end + 1;
            Some(before.trim())
        })
}

/// Scan a PR's change list. Only files the PR adds, modifies or renames count:
/// a deleted file, or a file whose head no longer carries the clause, does not
/// hold; a PR that merely cites a spec touches none.
#[must_use]
pub fn scan(files: &[ChangedFile], cfg: &Config) -> Verdict {
    let mut hits = Vec::new();
    let mut unreadable = Vec::new();
    for f in files
        .iter()
        .filter(|f| f.status != "removed" && is_candidate(f, cfg))
    {
        match &f.head_content {
            Some(c) if declares_ratification(c, cfg) => hits.push(f.filename.clone()),
            Some(_) => {}
            None => unreadable.push(f.filename.clone()),
        }
    }
    if !hits.is_empty() {
        Verdict::Hold(hits)
    } else if !unreadable.is_empty() {
        Verdict::Unreadable(unreadable)
    } else {
        Verdict::Clear
    }
}

/// The candidate files whose head content could not be read — [`scan`]'s
/// selection minus every readable file. The ratification verb fails closed
/// on a non-empty result (exit 3, the read-failed path) instead of printing
/// a truncated `files=` evidence list at rc=0 (#13932): a hold must state
/// why it is armed, completely.
#[must_use]
pub fn unreadable_candidates(files: &[ChangedFile], cfg: &Config) -> Vec<String> {
    files
        .iter()
        .filter(|f| f.head_content.is_none() && f.status != "removed" && is_candidate(f, cfg))
        .map(|f| f.filename.clone())
        .collect()
}

/// A verdict for dispatch, caching or reporting declaring paths requires
/// every candidate to be readable, even when a readable file already holds.
#[must_use]
pub fn scan_complete(files: &[ChangedFile], cfg: &Config) -> Verdict {
    let unreadable = unreadable_candidates(files, cfg);
    if unreadable.is_empty() {
        scan(files, cfg)
    } else {
        Verdict::Unreadable(unreadable)
    }
}

/// A PR comment, as the hold reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comment {
    /// Forge-assigned issue comment ID, when present.
    pub id: Option<u64>,
    /// The author's login (an App is `x[bot]`).
    pub author: String,
    pub body: String,
    /// Whether the workspace's trust policy judges the author an
    /// **operator**: a human account with authority over the repository
    /// (`comment_trust::TrustPolicy::is_operator`), never an App. Only the
    /// ratification lane reads it, for the operator's key request (#17493);
    /// a `Comment` built without a policy says `false`.
    pub operator: bool,
}

impl Comment {
    #[must_use]
    pub fn new(author: &str, body: &str) -> Self {
        Comment {
            id: None,
            author: author.into(),
            body: body.into(),
            operator: false,
        }
    }

    /// A comment whose author the trust policy judged an operator.
    #[must_use]
    pub fn by_operator(id: u64, author: &str, body: &str) -> Self {
        Comment {
            id: Some(id),
            operator: true,
            ..Comment::new(author, body)
        }
    }

    /// From a REST comment record (`user.login`, `body`).
    #[must_use]
    pub fn from_record(v: &Value) -> Option<Self> {
        Some(Comment {
            id: v.get("id").and_then(Value::as_u64),
            author: v
                .pointer("/user/login")
                .and_then(Value::as_str)?
                .to_string(),
            body: v.get("body").and_then(Value::as_str)?.to_string(),
            operator: false,
        })
    }

    /// Posted by a person: not an App, and not one of Champion's own markers.
    fn by_person(&self) -> bool {
        !self.author.to_ascii_lowercase().ends_with("[bot]")
            && !self.body.trim_start().starts_with("<!-- champion:")
    }
}

/// Whether `body` opens with a release instruction: `clear|lift|override [the|
/// this] hold` as the leading clause (first sentence of the first line, minus
/// an `@mention` / `please` courtesy prefix), and that clause is not a
/// question. Narrower than `merge-risk`'s `RELEASE_DEFS`: "merge anyway" and
/// "ok to merge" do not release a ratification, only an explicit hold clear.
#[must_use]
pub fn is_release_instruction(body: &str) -> bool {
    let first = body.trim_start().lines().next().unwrap_or("");
    let lead = Regex::new(r"^[^.?!]*[.?!]?")
        .expect("static")
        .find(first)
        .map_or("", |m| m.as_str());
    let lead = Regex::new(r"^@[A-Za-z0-9_-]+\s+")
        .expect("static")
        .replace(lead, "");
    let lead = Regex::new(r"(?i)^please\s*,?\s*")
        .expect("static")
        .replace(&lead, "")
        .into_owned();
    if lead.trim_end().ends_with('?') {
        return false;
    }
    Regex::new(r"(?i)^(clear|clearing|cleared|lift|lifting|lifted|override|overriding)\s+(this\s+|the\s+)?hold\b")
        .expect("static")
        .is_match(&lead)
}

/// The head SHA a marker comment records (`champion:hold-state head=<sha>`).
fn recorded_head(body: &str) -> Option<String> {
    crate::merge_pr::hold_state::recorded_head(body)
}

/// Where a PR's ratification episode stands, from its **trusted** comments,
/// oldest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Episode {
    /// No open episode (never held, or cleared).
    None,
    /// A hold notice stands; `head` is the head it recorded.
    Held {
        head: Option<String>,
        /// Champion must retry the Doctor handoff while this hold still stands.
        retry_pending: bool,
    },
    /// A person released it at `head`.
    Released { head: Option<String> },
    /// The keys released it at `head` while both effective reviews approved.
    KeysReleased { head: Option<String> },
    /// The ee key requested changes at `head` (#16715): Doctor owns the next
    /// step. Released-shaped, so every reader ends the episode; distinct, so
    /// a repeat tick at that head stops rather than continues.
    Routed { head: Option<String> },
}

/// Read the latest trusted notice and the decision it recorded.
#[must_use]
pub fn episode(comments: &[Comment]) -> Episode {
    latest_episode(comments.iter().map(|c| c.body.as_str())).map_or(Episode::None, |(ep, _)| ep)
}

pub(super) fn latest_episode<'a>(
    mut bodies: impl DoubleEndedIterator<Item = &'a str>,
) -> Option<(Episode, &'a str)> {
    let notice = bodies.rfind(|body| {
        [HOLD_MARKER, CLEARED_MARKER, RELEASED_MARKER]
            .iter()
            .any(|m| body.starts_with(m))
    })?;
    let head = recorded_head(notice);
    let ep = if notice.starts_with(HOLD_MARKER) {
        Episode::Held {
            head,
            retry_pending: notice
                .lines()
                .any(|line| line == "<!-- champion:ratification-doctor-pending -->"),
        }
    } else if notice.starts_with(CLEARED_MARKER) {
        Episode::None
    } else if has_head_line(notice, DOCTOR_LINE) {
        Episode::Routed { head }
    } else if has_head_line(notice, KEYS_LINE) {
        Episode::KeysReleased { head }
    } else {
        Episode::Released { head }
    };
    Some((ep, notice))
}

/// A release records its source on a dedicated line. Ignore prose quoting it.
fn has_head_line(body: &str, marker: &str) -> bool {
    body.lines().any(|l| {
        l.trim_end()
            .strip_prefix(marker)
            .is_some_and(|rest| rest.starts_with(" head="))
    })
}

/// Whether a person has released the standing hold: a comment after the latest
/// hold notice, by a non-bot author, that [`is_release_instruction`]. Label
/// state is not an input: a hand-removed `loom:blocked` is not a release.
#[must_use]
pub fn release_due(comments: &[Comment]) -> bool {
    let Some(at) = comments
        .iter()
        .rposition(|c| c.body.starts_with(HOLD_MARKER))
    else {
        return false;
    };
    comments[at + 1..]
        .iter()
        .any(|c| c.by_person() && is_release_instruction(&c.body))
}

/// What the tick does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Nothing: not held, or released at this very head.
    None,
    /// Open or re-arm a hold at this head: notice + `loom:blocked` + park record.
    Hold,
    /// A hold stands at this very head: re-assert `loom:blocked` and the park
    /// record, no comment.
    Stands,
    /// A person released it: post [`RELEASED_MARKER`], remove `loom:blocked`.
    Release,
    /// Both trusted keys approve this head (#16711): post [`RELEASED_MARKER`]
    /// with [`KEYS_LINE`], remove `loom:blocked` unless another hold stands.
    Keys,
    /// The ee key requested changes at this head (#16715): route to Doctor —
    /// `loom:changes-requested` on, `loom:pr` off, one comment linking the ee
    /// review; `loom:blocked` off unless another Champion hold stands.
    Doctor,
    /// The EE rejection closes a granted Doctor pass at its handback head.
    /// Keep the park while moving the verdict labels.
    Capped,
    /// Already routed at this very head (#16715): Doctor owns the next step.
    /// Nothing to write, but the pass stops — never `None`.
    Routed,
    /// The head no longer declares it: post [`CLEARED_MARKER`], remove the label.
    Clear,
}

impl Action {
    /// Apply the one-cycle bound after resolving the ordinary key eligibility
    /// and the installed tick's handoff capability.
    pub(crate) fn after_grant(
        self,
        trusted: &[Value],
        policy: &crate::comment_trust::TrustPolicy,
        head: &str,
        block_id: &str,
    ) -> Self {
        if self == Self::Doctor
            && super::doctor_grant::read(trusted, policy, block_id)
                .consumed
                .is_some_and(|c| c.handed_back_at(Some(head)))
        {
            Self::Capped
        } else {
            self
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Action::None => "none",
            Action::Hold => "hold",
            Action::Stands => "stands",
            Action::Release => "release",
            Action::Keys => "keys",
            Action::Doctor => "doctor",
            Action::Capped => "capped",
            Action::Routed => "routed",
            Action::Clear => "clear",
        }
    }
}

/// What the trusted reviewer keys say at the head (#16711, #16715), as the
/// verb reads them off the PR's trusted markers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Keys {
    /// Both keys approve this head (#16711).
    pub pass: bool,
    /// The ee key's effective marker says `request-changes` at this head and
    /// no gate withholds the routing (#16715, [`routing_gate`]).
    pub request_changes: bool,
}

impl Keys {
    /// No key moves the hold.
    pub const NONE: Keys = Keys {
        pass: false,
        request_changes: false,
    };
    /// Both keys approve.
    pub const PASS: Keys = Keys {
        pass: true,
        request_changes: false,
    };
}

/// The tick's decision from the detector's verdict, the trusted comments and
/// the current head. The release is scoped to a head: a push after it that
/// still declares ratification re-arms the hold, because the text the operator
/// released may not be the text now on the PR.
///
/// The hold is head-scoped the same way (#14833): `Stands` — the quiet,
/// no-comment answer — is returned only when the standing notice records this
/// very head. A notice at an older head (or a legacy one with no head) was
/// written against a text that has since moved; a `Hold` verdict at the new
/// head re-arms with a fresh notice recording it, so the marker an audited
/// `merge-pr.sh --release-hold` reads back always names the head it refuses
/// or authorizes. Without this, a Doctor push followed by a re-hold left the
/// newest `champion:hold-state` record at the old head and the release was
/// refused forever.
///
/// `keys` is what the trusted reviewer keys say at **this** head. When both
/// approve ([`Keys::pass`], #16711), a held or never-held PR answers
/// [`Action::Keys`] instead of `Hold`/`Stands`: no operator sign-off, no
/// pre-merge delay. When the ee key alone says `request-changes`
/// ([`Keys::request_changes`], #16715), the same PRs answer [`Action::Doctor`]:
/// the hold notice may have gone out while that key was pending, so the
/// handoff must fire on the repeat tick too. A person's pending release still
/// answers `Release` (their act is recorded as theirs), and a clear verdict
/// is unaffected. Keys that say neither change nothing.
///
/// A [`Verdict::Unreadable`] cannot reach `decide` from the CLI: the verb
/// fails closed on it first (#13932). If one arrives anyway, it falls through
/// to `Hold`/`Stands` — fail closed, never a silent pass, whatever the keys.
#[must_use]
pub fn decide(verdict: &Verdict, comments: &[Comment], head: &str, keys: Keys) -> Action {
    match (verdict, episode(comments)) {
        (_, Episode::Released { head: Some(h) })
        | (Verdict::Clear, Episode::KeysReleased { head: Some(h) })
            if h == head =>
        {
            Action::None
        }
        (Verdict::Hold(_), Episode::KeysReleased { head: Some(h) }) if h == head && keys.pass => {
            Action::None
        }
        // A repeat tick at a head already routed is quiet as well, but it
        // stops the pass: Doctor owns the next step, and nothing here may
        // merge a head the ee key rejected.
        (_, Episode::Routed { head: Some(h) }) if h == head => Action::Routed,
        (Verdict::Clear, Episode::None) => Action::None,
        (Verdict::Clear, _) => Action::Clear,
        (_, Episode::Held { .. }) if release_due(comments) => Action::Release,
        (Verdict::Hold(_), _) if keys.pass => Action::Keys,
        (Verdict::Hold(_), _) if keys.request_changes => Action::Doctor,
        // A repeat tick is quiet only at the head the standing notice records.
        (
            _,
            Episode::Held {
                head: Some(h),
                retry_pending: false,
            },
        ) if h == head => Action::Stands,
        // A moved head (or a legacy notice with none): re-arm with a fresh
        // notice that records this head (#14833).
        _ => Action::Hold,
    }
}

/// A login as the author set and a marker's `reviewer=` compare (2am's
/// `norm_login`): no whitespace, no leading `@`, lowercase.
#[must_use]
pub fn norm_login(login: &str) -> String {
    let squeezed: String = login.chars().filter(|c| !c.is_whitespace()).collect();
    let bare = squeezed.strip_prefix('@').unwrap_or(&squeezed);
    bare.to_ascii_lowercase()
}

/// One commit of the PR branch, as the author set reads it: the forge logins
/// of its author and committer, and its message (for `Co-authored-by:`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Commit {
    pub author: Option<String>,
    pub committer: Option<String>,
    pub message: String,
}

static DESIGN_AUTHOR_TRAILER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^[ \t]*Design-Authors?:[ \t]*(.*)$").expect("static trailer regex")
});
static DESIGN_REF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(^|[^[:alnum:]_-])(closes|closed|close|fixes|fixed|fix|resolves|resolved|resolve",
        r"|ratifies|ratified|ratify|ratification of)",
        r"[[:space:]]+([A-Za-z0-9._-]+/[A-Za-z0-9._-]+)?#[0-9]+"
    ))
    .expect("static design-ref regex")
});
static CO_AUTHORED_BY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)co-authored-by:[^<]*<([^>]+)>").expect("static regex"));
static NOREPLY_ADDRESS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A([0-9]+\+)?([A-Za-z0-9._-]+)@users\.noreply\.github\.com\z")
        .expect("static regex")
});

/// The `Design-Author:` / `Design-Authors:` trailer values of a PR body,
/// normalized (2am's rule (a)).
#[must_use]
pub fn design_authors(body: &str) -> Vec<String> {
    DESIGN_AUTHOR_TRAILER
        .captures_iter(body)
        .flat_map(|c| {
            c[1].split([',', ';'])
                .flat_map(str::split_whitespace)
                .map(norm_login)
                .collect::<Vec<String>>()
        })
        .collect()
}

/// The issues a PR body closes or ratifies (2am's rule (d)): the
/// `owner/name`, `None` for a bare `#N`, and the number. `Part of #N` and
/// the like are not design authorship.
#[must_use]
pub fn design_refs(body: &str) -> Vec<(Option<String>, u64)> {
    DESIGN_REF
        .captures_iter(body)
        .filter_map(|c| {
            let token = c.get(0)?.as_str().split_whitespace().next_back()?;
            let (repo, n) = token.rsplit_once('#')?;
            let n = n.parse().ok()?;
            Some(((!repo.is_empty()).then(|| repo.to_string()), n))
        })
        .collect()
}

/// The `Co-authored-by:` logins of a commit message whose address is a
/// GitHub noreply address (`<login>@…` or `<id>+<login>@…`), the only form
/// a login can be derived from without guessing (2am's rule (c)).
fn co_authored_logins(message: &str) -> Vec<String> {
    CO_AUTHORED_BY
        .captures_iter(message)
        .filter_map(|c| {
            let address = NOREPLY_ADDRESS.captures(&c[1])?;
            Some(norm_login(&address[2]))
        })
        .collect()
}

/// The author set of a PR — 2am's "WHO COUNTS AS AN AUTHOR", which its
/// `release` checks the keys' reviewer sessions against: the PR author, the
/// `Design-Author:` trailers, every commit author and committer login, the
/// `Co-authored-by:` noreply logins, and the authors of the issues the body
/// closes or ratifies. Logins are normalized ([`norm_login`]); an empty or
/// `null` one is nobody.
#[must_use]
pub fn author_set(
    pr_author: &str,
    body: &str,
    commits: &[Commit],
    issue_authors: &[String],
) -> BTreeSet<String> {
    let mut logins: Vec<String> = vec![pr_author.into()];
    logins.extend(design_authors(body));
    for c in commits {
        logins.extend(c.author.iter().cloned());
        logins.extend(c.committer.iter().cloned());
        logins.extend(co_authored_logins(&c.message));
    }
    logins.extend(issue_authors.iter().cloned());
    logins
        .iter()
        .map(|l| norm_login(l))
        .filter(|l| !l.is_empty() && l != "null")
        .collect()
}

/// Why an ee `request-changes` is not routed to Doctor: one of the release
/// decision's two independence checks fired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// A key's reviewer session is in the PR's author set (2am#388).
    SelfAuthor,
    /// Both keys name one session (2am#378).
    SameSession,
}

impl Gate {
    /// The verb's `gate=` token.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Gate::SelfAuthor => "self-author",
            Gate::SameSession => "same-session",
        }
    }
}

/// The gate on routing this head's ee `request-changes` to Doctor (#16715):
/// `Some` when a key that does not count would otherwise move the PR. Both
/// checks run in 2am's order, and a key the author set disqualifies is
/// checked before the session one, exactly as in `release`.
#[must_use]
pub fn routing_gate(status: &LaneStatus, authors: &BTreeSet<String>) -> Option<Gate> {
    fn reviewer(k: &KeyStatus) -> Option<&str> {
        k.effective.as_ref().and_then(|m| m.reviewer.as_deref())
    }
    let is_author = |r: &str| authors.contains(&norm_login(r));
    if [reviewer(&status.ee), reviewer(&status.market)]
        .into_iter()
        .flatten()
        .any(is_author)
    {
        return Some(Gate::SelfAuthor);
    }
    if let (Some(e), Some(m)) = (reviewer(&status.ee), reviewer(&status.market)) {
        let (e, m) = (norm_login(e), norm_login(m));
        if !e.is_empty() && e == m {
            return Some(Gate::SameSession);
        }
    }
    None
}

#[cfg(test)]
mod tests;
