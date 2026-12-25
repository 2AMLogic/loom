//! Champion's merge-risk hold digest is neither a parked artifact (issue
//! #9397) nor work (issue #17660).
//!
//! Champion keeps one pinned issue per repository, overwritten every pass,
//! listing the PRs it is holding (`champion-pr-merge.md` § "Per-PR Digest").
//! It is informational: it has no deliverable, no blocker to cite, and never
//! will.
//!
//! # While it carries `loom:blocked` (#9397)
//!
//! Champion creates the digest with `loom:blocked` and never re-applies it:
//! a refresh edits the body and re-pins, nothing else. While the label is on,
//! every `loom:blocked` re-check would report the digest as an undocumented
//! block on every run. [`super::batch::gather_filtered`] therefore drops it
//! at **selection**, before any read. That covers every verdict (a digest row
//! quoting `Blocked by #N` would otherwise surface as stale or prose-only)
//! and every caller: the advisory, the cleared-blocker notifier, and the
//! release pass, which leaves the digest's label to people.
//!
//! # Whatever its labels (#17660)
//!
//! The label is not what keeps roles off the digest. A maintainer may remove
//! it (the digest is not a hold), and an unlabeled open issue is otherwise
//! Curator's: the step classifier sends it a Curator step and intake adds
//! `loom:triage`. Both therefore recognise the digest by identity,
//! [`is_trusted_digest`]:
//!
//! - **dispatch**: [`crate::step_dispatch::gather::build_inputs`] carries
//!   [`trusted_digests`] into the classifier, which passes the issue as
//!   `digest` whatever its labels. The worker's gather and the captain's
//!   [`crate::fleet_dispatch::queue::classify_repo`] both go through it;
//! - **intake**: [`crate::intake_reconcile::rows_from_listing`] leaves the
//!   digest out of the pass, inline and singleton alike, so it is never given
//!   `loom:triage` and never demoted to it.
//!
//! # The rule
//!
//! The fleet convention settled in 2AMLogic/2am#1507, and the one Champion's
//! own Step 0 uses to find the digest it overwrites (#7338): the exact title,
//! OR a body that starts with the marker. Both halves are needed: a digest
//! that predates the marker is title-only.

use std::collections::HashSet;

use super::Artifact;
use crate::comment_trust::{Author, TrustPolicy};
use crate::forge_listing::RestIssue;

/// The digest issue's title. Mirrors `DIGEST_TITLE` in `champion-pr-merge.md`;
/// the test below pins the two together.
pub const DIGEST_TITLE: &str = "Champion: Merge-Risk Hold Digest";

/// The marker Champion writes at position 0 of the digest body. Mirrors
/// `DIGEST_MARKER` in `champion-pr-merge.md`.
pub const DIGEST_MARKER: &str = "<!-- champion:merge-risk-hold-digest -->";

/// Whether an **issue** with this title and body is Champion's digest.
///
/// The title must match exactly and the marker must be at byte 0 of the body.
/// `starts_with`, never `contains`: an ordinary issue that quotes the marker
/// while discussing it is still an ordinary issue.
///
/// Both inputs are forge text anyone who can open an issue controls, so the
/// shape alone is never enough to act on: a caller adds its own proof of who
/// wrote it. [`excluded`] reads only rows that already carry `loom:blocked`,
/// which takes triage rights to apply; [`is_trusted_digest`] asks the trust
/// policy about the author.
#[must_use]
pub fn is_merge_risk_digest(title: &str, body: &str) -> bool {
    title == DIGEST_TITLE || body.starts_with(DIGEST_MARKER)
}

/// Whether the `loom:blocked` gatherer should drop this listing row. Issues
/// only: a pull request is never the digest, whatever its title says.
#[must_use]
pub fn excluded(kind: Artifact, row: &RestIssue) -> bool {
    kind == Artifact::Issue
        && is_merge_risk_digest(
            row.title.as_deref().unwrap_or_default(),
            row.body.as_deref().unwrap_or_default(),
        )
}

/// Whether dispatch and intake leave this open-items row alone as Champion's
/// digest (#17660): an issue (never a pull request) with the digest's title
/// or leading marker **whose author `policy` trusts**.
///
/// The row may carry no label at all, so the author is the only proof. An
/// outsider who copies the title or the marker has opened an ordinary issue:
/// it is triaged and curated like any other, and cannot hide from either by
/// looking like the digest. Champion writes the digest as a fleet App or a
/// repo insider, both of which the policy believes.
#[must_use]
pub fn is_trusted_digest(row: &RestIssue, policy: &TrustPolicy) -> bool {
    !row.is_pull_request
        && is_merge_risk_digest(
            row.title.as_deref().unwrap_or_default(),
            row.body.as_deref().unwrap_or_default(),
        )
        && policy.trusts(&Author::new(row.author.as_deref(), row.author_association.as_deref()))
}

/// The numbers of the rows [`is_trusted_digest`] accepts.
#[must_use]
pub fn trusted_digests(rows: &[RestIssue], policy: &TrustPolicy) -> HashSet<u32> {
    rows.iter()
        .filter(|r| is_trusted_digest(r, policy))
        .map(|r| r.number)
        .collect()
}

/// The #17660 acceptance table as one open-items listing, shared by the
/// dispatch and intake tests so all four entry points read the same rows:
/// open issues old enough for intake, with zero labels and no linked PR.
#[cfg(test)]
pub(crate) mod fixtures {
    #![allow(clippy::unwrap_used)]

    use super::{DIGEST_MARKER, DIGEST_TITLE};
    use crate::comment_trust::TrustPolicy;
    use crate::forge_identity::{FleetLogins, Roster};
    use crate::forge_listing::RestIssue;

    /// The fleet-authored digest, as 2AMLogic/loom#6877 is listed: its title
    /// and leading marker, no labels, a fleet App that is only a
    /// `CONTRIBUTOR`. Never Curator's, never triaged.
    pub(crate) const DIGEST: u32 = 6877;
    /// An ordinary unlabeled issue.
    pub(crate) const ORDINARY: u32 = 7001;
    /// An untrusted author's issue with the exact digest title only.
    pub(crate) const UNTRUSTED_TITLE: u32 = 7002;
    /// An untrusted author's issue with the leading digest marker only.
    pub(crate) const UNTRUSTED_MARKER: u32 = 7003;
    /// The rows that stay Curator's and intake's, oldest first.
    pub(crate) const CURATOR_OWNED: [u32; 3] = [ORDINARY, UNTRUSTED_TITLE, UNTRUSTED_MARKER];

    /// The listing as the REST API answers it.
    pub(crate) fn listing_json() -> String {
        let issue = |number: u32, day: u32, title: &str, body: &str, login: &str, assoc: &str| {
            serde_json::json!({
                "number": number,
                "state": "open",
                "title": title,
                "body": body,
                "labels": [],
                "comments": 0,
                "created_at": format!("2026-09-{day:02}T00:00:00Z"),
                "updated_at": "2026-10-01T00:00:00Z",
                "user": {"login": login},
                "author_association": assoc,
            })
        };
        let digest_body = format!(
            "{DIGEST_MARKER}\n# Merge-Risk Hold Digest\n\n| PR | Hold reason | Status | Base |\n\
             |---|---|---|---|\n| _none_ | _none_ | _none_ | _none_ |\n"
        );
        let copied = format!("{DIGEST_MARKER}\nCopied from the pinned issue.\n");
        serde_json::json!([
            issue(DIGEST, 1, DIGEST_TITLE, &digest_body, "loom-fleet-dispatch[bot]", "CONTRIBUTOR"),
            issue(ORDINARY, 2, "Log rotation drops the last line", "It does.", "alice", "MEMBER"),
            issue(UNTRUSTED_TITLE, 3, DIGEST_TITLE, "Not Champion's.", "mallory", "NONE"),
            issue(UNTRUSTED_MARKER, 4, "Please look at this", &copied, "mallory", "CONTRIBUTOR"),
        ])
        .to_string()
    }

    /// The listing's rows.
    pub(crate) fn rows() -> Vec<RestIssue> {
        crate::forge_listing::parse_rest_issues(&listing_json()).unwrap()
    }

    /// The repository's author-trust filter with nothing configured: repo
    /// insiders and the fleet's Apps, nobody else.
    pub(crate) fn policy() -> TrustPolicy {
        TrustPolicy::new(FleetLogins::of(&Roster::default()), None, Vec::new())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::super::batch::{gather_all, gather_filtered, Gathering, Options};
    use super::super::batch_tests::{fleet, issue, row, state, Fake};
    use super::super::budget::Floor;
    use super::super::notify::gather_cited;
    use super::super::{classify, Verdict};
    use super::*;

    const PROMPT: &str =
        include_str!("../../../defaults/.claude/commands/loom/champion-pr-merge.md");

    fn titled(mut r: RestIssue, title: &str) -> RestIssue {
        r.title = Some(title.to_string());
        r
    }

    fn opts(limit: u32) -> Options {
        Options {
            limit,
            no_prs: false,
            floor: Floor::default(),
        }
    }

    fn numbers(g: &Gathering) -> Vec<i64> {
        g.items.iter().map(|i| i.number).collect()
    }

    /// A marker digest with comments, a title-only digest with comments and an
    /// empty body, and one ordinary undocumented issue.
    fn two_digests_and_one_ordinary() -> Fake {
        let mut fake = Fake::default();
        let marker_body = format!("{DIGEST_MARKER}\n| PR | reason |\n");
        fake.rows
            .push(titled(row(10, &marker_body, 3, false, &["loom:blocked"]), "renamed digest"));
        fake.rows
            .push(titled(row(11, "", 2, false, &["loom:blocked"]), DIGEST_TITLE));
        fake.rows.push(issue(12, "nothing cited"));
        fake
    }

    #[test]
    fn constants_match_the_champion_prompt() {
        for line in [
            format!("DIGEST_TITLE=\"{DIGEST_TITLE}\""),
            format!("DIGEST_MARKER=\"{DIGEST_MARKER}\""),
        ] {
            assert!(
                PROMPT.lines().any(|l| l.trim() == line),
                "champion-pr-merge.md no longer assigns `{line}`; update \
                 stale_blocked::digest to match, or the digest is reported as \
                 an undocumented block again (#9397)"
            );
        }
    }

    #[test]
    fn exact_title_or_leading_marker_is_a_digest() {
        let marked = format!("{DIGEST_MARKER}\n\n| PR |");
        assert!(is_merge_risk_digest(DIGEST_TITLE, ""));
        assert!(is_merge_risk_digest(DIGEST_TITLE, "any body at all"));
        assert!(is_merge_risk_digest("any title", &marked));
        assert!(is_merge_risk_digest("any title", DIGEST_MARKER));
        assert!(is_merge_risk_digest(DIGEST_TITLE, &marked));
    }

    #[test]
    fn a_marker_anywhere_but_position_zero_is_not_a_digest() {
        for body in [
            format!(" {DIGEST_MARKER}"),
            format!("\n{DIGEST_MARKER}"),
            format!("Intro line\n{DIGEST_MARKER}\n"),
            format!("The marker is `{DIGEST_MARKER}`."),
            String::new(),
        ] {
            assert!(!is_merge_risk_digest("some issue", &body), "{body:?}");
        }
    }

    #[test]
    fn a_title_that_only_contains_the_digest_title_is_not_a_digest() {
        for title in [
            format!("Re: {DIGEST_TITLE}"),
            format!("{DIGEST_TITLE} is reported as undocumented"),
            format!("{DIGEST_TITLE} "),
            DIGEST_TITLE.to_lowercase(),
            String::new(),
        ] {
            assert!(!is_merge_risk_digest(&title, "nothing"), "{title:?}");
        }
    }

    /// #17660: of the four unlabeled rows only the fleet-authored one is the
    /// digest. The title or the marker from an untrusted author is not.
    #[test]
    fn only_a_trusted_authors_issue_is_the_digest() {
        let (rows, policy) = (fixtures::rows(), fixtures::policy());
        let believed: Vec<u32> = rows
            .iter()
            .filter(|r| is_trusted_digest(r, &policy))
            .map(|r| r.number)
            .collect();
        assert_eq!(believed, vec![fixtures::DIGEST]);
        assert_eq!(trusted_digests(&rows, &policy), HashSet::from([fixtures::DIGEST]));
        // Three rows have the digest's shape. Only the author tells the real
        // one from the two copies.
        let shaped = |r: &&RestIssue| excluded(Artifact::Issue, r);
        assert_eq!(rows.iter().filter(shaped).count(), 3);
    }

    #[test]
    fn the_author_is_judged_by_the_trust_policy() {
        let policy = fixtures::policy();
        let by = |login: Option<&str>, association: Option<&str>| RestIssue {
            author: login.map(str::to_string),
            author_association: association.map(str::to_string),
            ..titled(row(10, "", 0, false, &[]), DIGEST_TITLE)
        };
        // A repo insider (Champion on an operator's own account) and a fleet
        // App, whatever the App's association.
        assert!(is_trusted_digest(&by(Some("octocat"), Some("OWNER")), &policy));
        assert!(is_trusted_digest(&by(Some("loom-fleet-dispatch[bot]"), Some("NONE")), &policy));
        // A user account that registered the App's bare slug, a contributor,
        // another installation's App, and an author the listing did not name.
        for (login, association) in [
            (Some("loom-fleet-dispatch"), Some("CONTRIBUTOR")),
            (Some("octocat"), Some("CONTRIBUTOR")),
            (Some("someone-elses-app[bot]"), Some("NONE")),
            (None, None),
        ] {
            assert!(!is_trusted_digest(&by(login, association), &policy), "{login:?}");
        }
        // A policy that knows no fleet believes insiders only.
        let insiders_only = TrustPolicy::default();
        assert!(is_trusted_digest(&by(Some("octocat"), Some("MEMBER")), &insiders_only));
        assert!(!is_trusted_digest(
            &by(Some("loom-fleet-dispatch[bot]"), Some("CONTRIBUTOR")),
            &insiders_only
        ));
    }

    #[test]
    fn a_trusted_authors_pull_request_is_never_the_digest() {
        let policy = fixtures::policy();
        let pr = RestIssue {
            author_association: Some("OWNER".to_string()),
            ..titled(row(20, DIGEST_MARKER, 0, true, &[]), DIGEST_TITLE)
        };
        assert!(!is_trusted_digest(&pr, &policy));
        assert!(trusted_digests(&[pr], &policy).is_empty());
    }

    #[test]
    fn digests_are_dropped_and_an_ordinary_undocumented_issue_is_still_reported() {
        let mut fake = two_digests_and_one_ordinary();
        let g = gather_all(&mut fake, &fleet(), opts(1000));
        assert_eq!(numbers(&g), vec![12]);
        let evidence = g.items[0].evidence.as_ref().expect("evaluated");
        assert_eq!(classify(evidence), Verdict::Undocumented);
    }

    #[test]
    fn a_digest_costs_no_comment_read() {
        let mut fake = two_digests_and_one_ordinary();
        gather_all(&mut fake, &fleet(), opts(1000));
        assert!(fake.comment_calls.is_empty(), "{:?}", fake.comment_calls);
    }

    #[test]
    fn a_digest_does_not_count_against_the_limit() {
        let mut fake = two_digests_and_one_ordinary();
        let g = gather_all(&mut fake, &fleet(), opts(1));
        assert_eq!(numbers(&g), vec![12]);
    }

    #[test]
    fn a_digest_citing_a_closed_blocker_is_still_dropped() {
        let mut fake = Fake::default();
        let body = format!("{DIGEST_MARKER}\n| #40 | Blocked by #77 |\n");
        fake.rows.push(issue(10, &body));
        fake.rows
            .push(titled(issue(11, "Blocked by #77"), DIGEST_TITLE));
        fake.states.insert((None, 77), state("CLOSED"));
        let g = gather_all(&mut fake, &fleet(), opts(1000));
        assert!(g.items.is_empty(), "{:?}", numbers(&g));
        assert!(fake.state_calls.is_empty(), "{:?}", fake.state_calls);
        assert!(fake.closing_calls.is_empty(), "{:?}", fake.closing_calls);
    }

    #[test]
    fn a_pull_request_with_the_digest_title_or_marker_is_not_dropped() {
        let mut fake = Fake::default();
        fake.rows
            .push(titled(row(20, "nothing cited", 0, true, &["loom:blocked"]), DIGEST_TITLE));
        fake.rows
            .push(row(21, DIGEST_MARKER, 0, true, &["loom:blocked"]));
        let g = gather_all(&mut fake, &fleet(), opts(1000));
        assert_eq!(numbers(&g), vec![20, 21]);
        assert!(g.items.iter().all(|i| i.kind == Artifact::Pr));
    }

    /// The release pass and the notifier both select through `keep`.
    #[test]
    fn a_filtered_gather_never_offers_a_digest_to_its_caller() {
        let mut fake = two_digests_and_one_ordinary();
        let mut offered: Vec<i64> = Vec::new();
        let g = gather_filtered(&mut fake, &fleet(), opts(1000), &mut |_, n, _| {
            offered.push(n);
            true
        });
        assert_eq!(offered, vec![12]);
        assert_eq!(numbers(&g), vec![12]);
    }

    #[test]
    fn the_cleared_blocker_notifier_never_returns_a_digest() {
        let mut fake = Fake::default();
        let body = format!("{DIGEST_MARKER}\nBlocked by #77\n");
        fake.rows.push(issue(10, &body));
        fake.rows.push(issue(12, "Blocked by #77"));
        fake.states.insert((None, 77), state("CLOSED"));
        let out = gather_cited(&mut fake, &fleet(), opts(1000), &[77]);
        assert_eq!(numbers(&out.gathering), vec![12]);
        let cited: Vec<i64> = out.cited.keys().map(|(_, n)| *n).collect();
        assert_eq!(cited, vec![12]);
    }
}
