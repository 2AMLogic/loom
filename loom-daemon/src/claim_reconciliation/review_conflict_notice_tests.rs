//! #17667: one notice per base conflict, however many hosts flag it.
//!
//! The end-to-end tests run whole passes against one shared fake forge
//! ([`Forge`]): every host has its own `gh` and its own workspace root, and
//! the PR's labels and comments live in files all of them read and write.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::super::{
    flag_comment_body, reconcile_review_conflicts, ReviewConflictStats, APPROVED,
    BASE_CONFLICT_CLEARED_MARKER, BASE_CONFLICT_MARKER, CHANGES_REQUESTED, MERGE_CONFLICT,
    REVIEW_CONFLICT_ENABLED_ENV, REVIEW_REQUESTED, VERDICT_MARKER_PREFIX,
};
use super::*;
use crate::claim_reconciliation::open_pr_listing::test_support::{listing, row};
use crate::env_test_support::EnvGuard;
use crate::exec_test_support::write_executable;
use serial_test::serial;
use std::path::PathBuf;

const PR: u32 = 7;
const HEAD: &str = "7777777777777777777777777777777777777777";
const OTHER: &str = "8888888888888888888888888888888888888888";
const FLEET: &str = "loom-fleet-dispatch[bot]";

// ---- the pure decisions ----

fn comment(id: u64, body: impl Into<String>) -> ThreadComment {
    ThreadComment {
        id: Some(id),
        author: Some(FLEET.to_string()),
        body: body.into(),
    }
}

fn notice(id: u64) -> ThreadComment {
    comment(id, flag_comment_body(HEAD))
}

fn verdict(id: u64) -> ThreadComment {
    comment(id, format!("ok\n{VERDICT_MARKER_PREFIX}{HEAD} verdict=approved -->"))
}

fn cleared(id: u64) -> ThreadComment {
    comment(id, format!("{BASE_CONFLICT_CLEARED_MARKER}\nback to review"))
}

fn standing_ids(thread: &[ThreadComment], head_sha: &str) -> Vec<u64> {
    standing(thread, head_sha)
        .notices
        .iter()
        .filter_map(|c| c.id)
        .collect()
}

#[test]
fn a_notice_stands_until_the_conflict_it_describes_has_ended() {
    let chatter = comment(9, "just a comment");
    assert_eq!(standing_ids(&[notice(1), chatter.clone()], HEAD), [1]);
    assert_eq!(standing_ids(&[notice(1), notice(2), chatter.clone()], HEAD), [1, 2]);
    // Cleared, or superseded by a verdict: the next conflict needs its own.
    assert!(standing_ids(&[notice(1), cleared(2)], HEAD).is_empty());
    assert!(standing_ids(&[notice(1), verdict(2)], HEAD).is_empty());
    // It got its own: only that one stands.
    assert_eq!(standing_ids(&[notice(1), cleared(2), notice(3)], HEAD), [3]);
    // Another head's notice is another conflict.
    assert!(standing_ids(&[notice(1)], OTHER).is_empty());
    assert!(standing_ids(&[chatter], HEAD).is_empty());
    assert!(standing_ids(&[], HEAD).is_empty());
}

#[test]
fn quoted_markers_do_not_end_a_standing_conflict() {
    for body in [
        format!("see this: {BASE_CONFLICT_MARKER}"),
        format!("see this:\n{}", flag_comment_body(HEAD)),
        format!("example:\n```\n{}\n```", flag_comment_body(HEAD)),
        format!("> {BASE_CONFLICT_MARKER}\n> {VERDICT_MARKER_PREFIX}{HEAD} verdict=approved -->"),
        format!("a quoted verdict: `{VERDICT_MARKER_PREFIX}{HEAD} verdict=approved -->`"),
    ] {
        let quote = comment(2, body);
        assert!(standing_ids(std::slice::from_ref(&quote), HEAD).is_empty());
        assert_eq!(standing_ids(&[notice(1), quote.clone()], HEAD), [1], "{:?}", quote.body);
    }
    // A real verdict can follow a quoted flag in the same comment.
    let body = format!("see this:\n{}\n\n{}", flag_comment_body(HEAD), verdict(2).body);
    assert!(standing_ids(&[notice(1), comment(2, body)], HEAD).is_empty());
}

#[test]
fn every_host_deletes_all_but_the_oldest() {
    let thread = [notice(1), notice(2), notice(3)];
    for own in 1..=3 {
        assert_eq!(surplus(&thread, HEAD, None, Some(own), |_| true), Some(vec![2, 3]), "{own}");
    }
    assert_eq!(surplus(&[notice(1)], HEAD, None, Some(1), |_| true), Some(vec![]));
    // An earlier conflict's notice is history, not a duplicate.
    assert_eq!(
        surplus(
            &[notice(1), cleared(2), notice(3), notice(4)],
            HEAD,
            Some(&cleared(2)),
            Some(4),
            |_| true
        ),
        Some(vec![4])
    );
}

#[test]
fn a_read_older_than_the_post_decides_nothing() {
    for thread in [vec![], vec![notice(3)], vec![notice(1)]] {
        assert_eq!(surplus(&thread, HEAD, None, Some(2), |_| true), None);
    }
}

#[test]
fn a_read_missing_the_conflict_boundary_cannot_remove_the_new_notice() {
    let boundary = cleared(51);
    for thread in [vec![notice(50)], vec![notice(50), notice(101)]] {
        assert_eq!(surplus(&thread, HEAD, Some(&boundary), Some(101), |_| true), None);
    }
    assert_eq!(
        surplus(
            &[notice(50), boundary.clone(), notice(101)],
            HEAD,
            Some(&boundary),
            Some(101),
            |_| true
        ),
        Some(vec![])
    );
    // A later clear does not make a read missing the earlier boundary safe.
    assert_eq!(
        surplus(
            &[
                notice(50),
                notice(101),
                cleared(102),
                notice(103),
                notice(104)
            ],
            HEAD,
            Some(&boundary),
            Some(101),
            |_| true
        ),
        None
    );
}

#[test]
fn a_read_of_a_finished_conflict_only_cleans_up_that_conflict() {
    let boundary = cleared(51);
    let next_boundary = cleared(103);
    let thread = [
        notice(50),
        boundary.clone(),
        notice(101),
        notice(102),
        next_boundary.clone(),
        notice(104),
        notice(105),
    ];
    // The pre-post boundary and our post are both visible. Even after a
    // newer conflict starts, we can safely delete our conflict's duplicate.
    assert_eq!(surplus(&thread, HEAD, Some(&boundary), Some(101), |_| true), Some(vec![102]));
    assert_eq!(surplus(&thread, HEAD, Some(&boundary), Some(102), |_| true), Some(vec![102]));
    assert_eq!(
        surplus(&thread, HEAD, Some(&next_boundary), Some(105), |_| true),
        Some(vec![105])
    );
    // A conflict with just one notice needs no deletion, even if the later
    // conflict has duplicates of its own.
    let single = [
        notice(50),
        boundary.clone(),
        notice(101),
        next_boundary,
        notice(104),
        notice(105),
    ];
    assert_eq!(surplus(&single, HEAD, Some(&boundary), Some(101), |_| true), Some(vec![]));
}

#[test]
fn an_unknown_accounts_notice_is_left_alone_but_our_own_is_not() {
    let thread = [notice(1), notice(2), notice(3)];
    assert_eq!(surplus(&thread, HEAD, None, Some(2), |_| false), Some(vec![2]));
    assert_eq!(surplus(&thread, HEAD, None, Some(1), |_| false), Some(vec![]));
    // `gh` printed no id: what the fleet wrote is still tidied.
    assert_eq!(surplus(&thread, HEAD, None, None, |_| true), Some(vec![2, 3]));
    assert_eq!(surplus(&[], HEAD, None, None, |_| true), None);
}

#[test]
fn the_posted_id_is_the_one_in_the_url_gh_prints() {
    let url = b"https://github.com/o/r/pull/7#issuecomment-7979582334\n";
    assert_eq!(posted_id(url), Some(7_979_582_334));
    assert_eq!(posted_id(b""), None);
    assert_eq!(posted_id(b"https://github.com/o/r/pull/7"), None);
}

// ---- whole passes against one shared forge ----

/// The shared fake forge. The open-PR listing is frozen at `new()`; the
/// single-PR read, the comments and every write act on the live files.
///
/// Switches, each a file in the state directory (`<h>` is a host number):
/// `barrier` (N: every host captures its first comments read before any
/// can post, and every host posts before any can relabel), `lag-<h>`
/// (N: after its post, the host's next N comments reads answer the pre-post
/// snapshot or the supplied `stale-thread-<h>`), and `fail-<verb>-<h>` (N: the host's
/// Nth such call from now fails; the verbs are `pull`, `comments`, `edit` and
/// `delete`). The first thread read and the post can change live PR state
/// using the `after-read-labels-<h>`, `after-post-labels-<h>` and
/// `after-post-head-<h>` fixtures. `stale-first-<h>` answers the host's first
/// comments read. The timeline interleaves the comments with the labels taken
/// off (`unlabeled`: the newest comment id at the time, then the label);
/// `fail-timeline-<h>` and `fail-comment-<h>` fail it and the post.
struct Forge {
    dir: tempfile::TempDir,
    _env: EnvGuard,
}

const GH: &str = r##"#!/usr/bin/env bash
S='@STATE@'; H='@HOST@'
printf '%s\n' "$H ${*//$'\n'/ }" >> "$S/log"
lock() { until mkdir "$S/lock" 2>/dev/null; do sleep 0.01; done; }
unlock() { rmdir "$S/lock"; }
rendezvous() {
  [ -e "$S/barrier" ] || return 0
  local phase="$1" hosts peers
  hosts=$(cat "$S/barrier")
  # The caller has made its own marker before arriving. Wait for the other
  # hosts, without holding the forge lock. The facade bounds each gh call.
  while :; do
    peers=("$S/$phase-"*)
    [ "${#peers[@]}" -ge "$hosts" ] && return 0
    sleep 0.01
  done
}
fail_once() {
  local f="$S/fail-$1-$H" n
  [ -e "$f" ] || return 0
  n=$(cat "$f")
  if [ "$n" -gt 1 ]; then echo $((n - 1)) > "$f"; return 0; fi
  rm "$f"; echo 'gh: Bad Gateway (HTTP 502)' >&2; exit 1
}
thread() {
  local out='' f
  for f in $(ls "$S/comments" | sort -n); do out="$out${out:+,}$(cat "$S/comments/$f")"; done
  echo "[$out]"
}
case "$*" in
  api*'pulls?state=open'*)
    printf 'HTTP/2.0 200 OK\r\n\r\n'; cat "$S/listing.json" ;;
  api*'/pulls/7'*)
    fail_once pull
    lock
    labels=$(sed 's/.*/{"name":"&"}/' "$S/labels" | paste -sd, -)
    printf 'HTTP/2.0 200 OK\r\n\r\n'
    echo "{\"number\":7,\"state\":\"$(cat "$S/state")\",\"mergeable\":$(cat "$S/mergeable"),\"labels\":[$labels],\"head\":{\"sha\":\"$(cat "$S/head")\"}}"
    unlock ;;
  api*'/issues/7/timeline?per_page='*)
    fail_once timeline
    lock
    out=''
    for f in $( (ls "$S/comments"; cut -d' ' -f1 "$S/unlabeled" 2>/dev/null) | sort -nu); do
      if [ -e "$S/comments/$f" ]; then out="$out${out:+,}{\"event\":\"commented\",\"id\":$f}"; fi
      while read -r at label; do
        if [ "$at" = "$f" ]; then
          out="$out${out:+,}{\"event\":\"unlabeled\",\"label\":{\"name\":\"$label\"}}"
        fi
      done < <(cat "$S/unlabeled" 2>/dev/null)
    done
    echo "[$out]"; unlock ;;
  api*'/issues/7/comments?per_page='*)
    fail_once comments
    if [ -s "$S/lag-$H" ] && [ -e "$S/posted-$H" ]; then
      left=$(cat "$S/lag-$H")
      if [ "$left" -gt 0 ]; then
        echo $((left - 1)) > "$S/lag-$H"
        if [ -e "$S/stale-thread-$H" ]; then cat "$S/stale-thread-$H"; else cat "$S/seen-$H"; fi
        exit 0
      fi
    fi
    if [ -e "$S/stale-first-$H" ]; then
      mv "$S/stale-first-$H" "$S/now-$H"
    else
      lock; thread > "$S/now-$H"; unlock
    fi
    if [ ! -e "$S/seen-$H" ]; then
      cp "$S/now-$H" "$S/seen-$H"
      if [ -e "$S/after-read-labels-$H" ]; then cp "$S/after-read-labels-$H" "$S/labels"; fi
      rendezvous seen
    fi
    cat "$S/now-$H" ;;
  'pr comment 7 --body '*)
    fail_once comment
    lock
    id=$(($(cat "$S/next") + 1)); echo "$id" > "$S/next"
    printf '{"id":%s,"user":{"login":"loom-fleet-dispatch[bot]","type":"Bot"},"body":"%s"}\n' "$id" "${5//$'\n'/\\n}" > "$S/comments/$id"
    : > "$S/posted-$H"
    if [ -e "$S/after-post-labels-$H" ]; then cp "$S/after-post-labels-$H" "$S/labels"; fi
    if [ -e "$S/after-post-head-$H" ]; then cp "$S/after-post-head-$H" "$S/head"; fi
    unlock
    rendezvous posted
    echo "https://github.com/o/r/pull/7#issuecomment-$id" ;;
  'pr edit 7 '*)
    if [ -e "$S/freeze-on-edit-$H" ]; then
      rm "$S/freeze-on-edit-$H"; echo loom:frozen >> "$S/labels"
      echo 'gh: Resource not accessible by integration (HTTP 403)' >&2; exit 1
    fi
    fail_once edit
    lock
    shift 3
    while [ $# -ge 2 ]; do
      if [ "$1" = --remove-label ] && grep -qxF -- "$2" "$S/labels"; then
        echo "$(cat "$S/next") $2" >> "$S/unlabeled"
      fi
      grep -vxF -- "$2" "$S/labels" > "$S/labels.new"
      if [ "$1" = --add-label ]; then echo "$2" >> "$S/labels.new"; fi
      mv "$S/labels.new" "$S/labels"; shift 2
    done
    unlock ;;
  api*'/issues/comments/'*' --method DELETE')
    fail_once delete
    id="${2##*/}"
    lock
    if rm "$S/comments/$id" 2>/dev/null; then unlock
    else unlock; echo 'gh: Not Found (HTTP 404)' >&2; exit 1; fi ;;
  *) echo "unexpected: $*" >&2; exit 97 ;;
esac
"##;

impl Forge {
    /// PR 7, conflicting at [`HEAD`] with `labels`, listed and live alike.
    fn new(labels: &[&str]) -> Self {
        let forge = Self {
            dir: tempfile::tempdir().unwrap(),
            _env: EnvGuard::clear(&[REVIEW_CONFLICT_ENABLED_ENV, "LOOM_REPO"]),
        };
        std::fs::create_dir_all(forge.state("comments")).unwrap();
        let rows = [row(PR, labels).sha(HEAD)];
        forge.set("listing.json", &listing(&rows));
        forge.set("head", HEAD);
        forge.set("state", "open");
        forge.set("mergeable", "false");
        forge.set("next", "100");
        forge.labelled(labels);
        for host in 1..=4 {
            let gh = GH
                .replace("@STATE@", &forge.dir.path().display().to_string())
                .replace("@HOST@", &host.to_string());
            write_executable(&forge.gh(host), gh);
            std::fs::create_dir_all(forge.root(host)).unwrap();
        }
        forge
    }

    fn state(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
    fn set(&self, name: &str, value: &str) {
        std::fs::write(self.state(name), value).unwrap();
    }
    fn labelled(&self, labels: &[&str]) {
        self.set("labels", &labels.iter().map(|l| format!("{l}\n")).collect::<String>());
    }
    fn gh(&self, host: u32) -> PathBuf {
        self.state(&format!("host-{host}/gh"))
    }
    fn root(&self, host: u32) -> PathBuf {
        self.state(&format!("host-{host}/repo"))
    }

    /// One whole pass on `host`.
    fn pass(&self, host: u32) -> ReviewConflictStats {
        reconcile_review_conflicts(&self.gh(host), &self.root(host))
    }

    /// One pass on each of `hosts` hosts at once; every host reads the thread
    /// before any of them posts, and posts before any changes the labels.
    fn passes_at_once(&self, hosts: u32) -> Vec<ReviewConflictStats> {
        self.set("barrier", &hosts.to_string());
        let stats = std::thread::scope(|s| {
            let running: Vec<_> = (1..=hosts).map(|h| s.spawn(move || self.pass(h))).collect();
            running.into_iter().map(|t| t.join().unwrap()).collect()
        });
        std::fs::remove_file(self.state("barrier")).unwrap();
        // Certify that the fixture exercised both rendezvous. Fail with the
        // actual call trace if a host aborted before reaching either gate.
        for host in 1..=hosts {
            for phase in ["seen", "posted"] {
                assert!(
                    self.state(&format!("{phase}-{host}")).is_file(),
                    "host {host} did not reach {phase}:\n{}",
                    std::fs::read_to_string(self.state("log")).unwrap_or_default()
                );
            }
        }
        stats
    }

    fn put(&self, c: &ThreadComment) {
        let id = c.id.unwrap();
        let body = serde_json::json!({
            "id": id, "user": {"login": c.author, "type": "Bot"}, "body": c.body,
        });
        self.set(&format!("comments/{id}"), &body.to_string());
    }

    /// The ids of the notices on the thread, oldest first.
    fn notices(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = std::fs::read_dir(self.state("comments"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                let comment: serde_json::Value =
                    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
                matches!(
                    comment["body"].as_str().and_then(conflict_comment),
                    Some(ConflictComment::Flagged(_))
                )
            })
            .map(|p| p.file_name().unwrap().to_str().unwrap().parse().unwrap())
            .collect();
        ids.sort_unstable();
        ids
    }

    fn labels(&self) -> Vec<String> {
        let text = std::fs::read_to_string(self.state("labels")).unwrap();
        let mut labels: Vec<_> = text.lines().map(str::to_string).collect();
        labels.sort();
        labels
    }

    /// How many calls contained `needle`, over all hosts.
    fn calls(&self, needle: &str) -> usize {
        let log = std::fs::read_to_string(self.state("log")).unwrap_or_default();
        log.lines().filter(|l| l.contains(needle)).count()
    }
    fn writes(&self) -> usize {
        self.calls("pr comment") + self.calls("pr edit") + self.calls("--method DELETE")
    }
}

const FLAGGED: [&str; 2] = [CHANGES_REQUESTED, MERGE_CONFLICT];

#[test]
#[serial]
fn a_single_host_flags_once() {
    let forge = Forge::new(&[REVIEW_REQUESTED]);
    assert_eq!(forge.pass(1).flagged, 1);
    assert_eq!(
        (forge.notices(), forge.labels()),
        (vec![101], FLAGGED.map(String::from).to_vec())
    );
    assert_eq!(forge.calls("--method DELETE"), 0);
}

/// Both hosts listed the PR before either acted; the second pass runs after
/// the first has finished.
#[test]
#[serial]
fn a_second_pass_on_the_same_stale_listing_writes_nothing() {
    let forge = Forge::new(&[APPROVED]);
    assert_eq!(forge.pass(1).flagged, 1);
    let after_first = forge.writes();
    assert_eq!(forge.pass(2).flagged, 0);
    assert_eq!(forge.writes(), after_first, "the second pass wrote nothing");
    assert_eq!(
        (forge.notices(), forge.labels()),
        (vec![101], FLAGGED.map(String::from).to_vec())
    );
}

#[test]
#[serial]
fn hosts_that_all_look_before_any_posts_leave_one_notice() {
    for hosts in [2, 4] {
        let forge = Forge::new(&[REVIEW_REQUESTED]);
        let stats = forge.passes_at_once(hosts);
        assert_eq!(forge.notices(), [101], "{hosts} hosts");
        assert_eq!(forge.labels(), FLAGGED, "{hosts} hosts");
        assert!(stats.iter().any(|s| s.flagged == 1), "{stats:?}");
    }
}

/// Neither host sees its own post at first (a lagging replica), so neither
/// may conclude that it is alone.
#[test]
#[serial]
fn a_lagging_comments_read_does_not_leave_a_duplicate() {
    let forge = Forge::new(&[REVIEW_REQUESTED]);
    forge.set("lag-1", "2");
    forge.set("lag-2", "2");
    forge.passes_at_once(2);
    assert_eq!(forge.notices(), [101]);
}

/// Inject different first reads for the hosts and then lag each host after
/// it posts. The snapshots used by lag must be the ones these hosts actually
/// saw before posting, including the explicitly stale first read.
#[test]
#[serial]
fn concurrent_reads_keep_each_hosts_pre_post_snapshot() {
    let forge = Forge::new(&[REVIEW_REQUESTED]);
    forge.put(&verdict(99));
    forge.set("stale-first-1", "[]");
    forge.set("lag-1", "2");
    forge.set("lag-2", "2");
    let live = listed(&forge, &[99]);

    forge.passes_at_once(2);
    assert_eq!(
        std::fs::read_to_string(forge.state("seen-1"))
            .unwrap()
            .trim(),
        "[]"
    );
    assert_eq!(
        std::fs::read_to_string(forge.state("seen-2"))
            .unwrap()
            .trim(),
        live
    );
    for host in 1..=2 {
        assert_eq!(
            std::fs::read_to_string(forge.state(&format!("lag-{host}")))
                .unwrap()
                .trim(),
            "0"
        );
    }
    assert_eq!(forge.notices(), [101]);
}

#[test]
#[serial]
fn a_failed_delete_or_read_is_tried_again_in_the_same_pass() {
    let forge = Forge::new(&[REVIEW_REQUESTED]);
    forge.set("fail-delete-1", "1");
    forge.set("fail-delete-2", "1");
    forge.passes_at_once(2);
    assert_eq!(forge.notices(), [101]);
}

/// The first host stops between its two writes: the notice stands, the labels
/// never moved.
#[test]
#[serial]
fn a_later_pass_finishes_a_half_done_flag_without_a_second_notice() {
    let forge = Forge::new(&[REVIEW_REQUESTED]);
    forge.set("fail-edit-1", "1");
    assert_eq!(forge.pass(1).flagged, 0);
    assert_eq!(
        (forge.notices(), forge.labels()),
        (vec![101], vec![REVIEW_REQUESTED.to_string()])
    );

    assert_eq!(forge.pass(2).flagged, 1);
    assert_eq!(forge.calls("pr comment"), 1, "no second notice");
    assert_eq!(
        (forge.notices(), forge.labels()),
        (vec![101], FLAGGED.map(String::from).to_vec())
    );
}

#[test]
#[serial]
fn quoting_a_standing_notice_does_not_make_the_next_pass_post_again() {
    let forge = Forge::new(&[REVIEW_REQUESTED]);
    forge.put(&notice(50));
    forge.put(&comment(51, format!("see this: {BASE_CONFLICT_MARKER}")));

    assert_eq!(forge.pass(1).flagged, 1);
    assert_eq!(forge.calls("pr comment"), 0);
    assert_eq!(forge.notices(), [50]);
    assert_eq!(forge.labels(), FLAGGED);
}

#[test]
#[serial]
fn an_untrusted_notice_cannot_suppress_a_real_flag() {
    let forge = Forge::new(&[REVIEW_REQUESTED]);
    let mut forged = notice(50);
    forged.author = Some("unrelated[bot]".into());
    forge.put(&forged);

    assert_eq!(forge.pass(1).flagged, 1);
    assert_eq!(forge.calls("pr comment"), 1);
    assert_eq!(forge.notices(), [50, 101]);
    assert_eq!(forge.labels(), FLAGGED);
}

#[test]
#[serial]
fn a_claim_during_the_thread_read_prevents_both_flag_writes() {
    for existing_notice in [false, true] {
        let forge = Forge::new(&[REVIEW_REQUESTED]);
        if existing_notice {
            forge.put(&notice(50));
        }
        forge.set("after-read-labels-1", "loom:review-requested\nloom:reviewing\n");
        assert_eq!(forge.pass(1).flagged, 0);
        assert_eq!(forge.writes(), 0);
        assert_eq!(forge.labels(), [REVIEW_REQUESTED, "loom:reviewing"]);
    }
}

#[test]
#[serial]
fn a_claim_or_head_move_after_posting_prevents_relabeling() {
    for (fixture, value, labels) in [
        (
            "after-post-labels-1",
            "loom:review-requested\nloom:reviewing\n",
            &[REVIEW_REQUESTED, "loom:reviewing"][..],
        ),
        (
            "after-post-labels-1",
            "loom:blocked\nloom:review-requested\n",
            &["loom:blocked", REVIEW_REQUESTED][..],
        ),
        (
            "after-post-labels-1",
            "loom:review-requested\nloom:sequenced\n",
            &[REVIEW_REQUESTED, "loom:sequenced"][..],
        ),
        ("after-post-head-1", OTHER, &[REVIEW_REQUESTED][..]),
    ] {
        let forge = Forge::new(&[REVIEW_REQUESTED]);
        forge.set(fixture, value);
        assert_eq!(forge.pass(1).flagged, 0, "{fixture}={value}");
        assert_eq!(forge.calls("pr comment"), 1);
        assert_eq!(forge.calls("pr edit"), 0);
        assert_eq!(forge.notices(), [101]);
        assert_eq!(forge.labels(), labels);
    }
}

#[test]
#[serial]
fn a_pr_that_moved_on_since_the_listing_gets_nothing() {
    let labels: [&[&str]; 6] = [
        &[REVIEW_REQUESTED, "loom:reviewing"],
        &[REVIEW_REQUESTED, "loom:treating"],
        &[REVIEW_REQUESTED, "loom:operator"],
        &[REVIEW_REQUESTED, "loom:blocked"],
        &[CHANGES_REQUESTED],
        &[],
    ];
    for now in labels {
        let forge = Forge::new(&[REVIEW_REQUESTED]);
        forge.labelled(now);
        assert_eq!(forge.pass(1).flagged, 0, "{now:?}");
        assert_eq!(forge.writes(), 0, "{now:?}");
    }
    for (what, value) in [
        ("head", OTHER),
        ("state", "closed"),
        ("mergeable", "true"),
        ("mergeable", "null"),
    ] {
        let forge = Forge::new(&[REVIEW_REQUESTED]);
        forge.set(what, value);
        assert_eq!(forge.pass(1).flagged, 0, "{what}={value}");
        assert_eq!(forge.writes(), 0, "{what}={value}");
    }
}

/// Approved between the listing and the write: the label to take off is the
/// one the PR carries now.
#[test]
#[serial]
fn the_labels_removed_are_the_live_ones() {
    for after_post in [false, true] {
        let forge = Forge::new(&[REVIEW_REQUESTED]);
        if after_post {
            forge.set("after-post-labels-1", "loom:pr\n");
        } else {
            forge.labelled(&[APPROVED]);
        }
        assert_eq!(forge.pass(1).flagged, 1);
        assert_eq!(forge.labels(), FLAGGED);
    }
}

#[test]
#[serial]
fn a_conflict_that_returns_at_the_same_head_gets_a_new_notice() {
    for ended_by in [cleared(51), verdict(51)] {
        let forge = Forge::new(&[REVIEW_REQUESTED]);
        forge.put(&notice(50));
        forge.put(&ended_by);
        assert_eq!(forge.pass(1).flagged, 1);
        assert_eq!(forge.notices(), [50, 101], "{}", ended_by.body);

        // The same race on the second conflict: its own notice survives, and
        // so does the first conflict's.
        let forge = Forge::new(&[REVIEW_REQUESTED]);
        forge.put(&notice(50));
        forge.put(&ended_by);
        forge.passes_at_once(2);
        assert_eq!(forge.notices(), [50, 101], "{}", ended_by.body);
    }
}

#[test]
#[serial]
fn cleanup_that_only_sees_the_previous_conflict_keeps_the_new_notice() {
    let forge = Forge::new(&[REVIEW_REQUESTED]);
    forge.put(&notice(50));
    forge.put(&cleared(51));
    let old_comment = std::fs::read_to_string(forge.state("comments/50")).unwrap();
    forge.set("stale-thread-1", &format!("[{old_comment}]"));
    forge.set("lag-1", &SETTLE_READS.to_string());

    assert_eq!(forge.pass(1).flagged, 1);
    assert_eq!(forge.notices(), [50, 101]);
    assert_eq!(forge.calls("--method DELETE"), 0);

    forge.set("mergeable", "true");
    forge.set("listing.json", &listing(&[row(PR, &FLAGGED).sha(HEAD)]));
    assert_eq!(forge.pass(2).cleared, 1);
    assert_eq!(forge.labels(), [REVIEW_REQUESTED]);
}

/// An unreadable PR or thread writes nothing, and nothing is left behind that
/// would stop the next pass.
#[test]
#[serial]
fn a_failed_read_leaves_the_conflict_for_the_next_pass() {
    // The three `pull` reads precede the comment: mergeability, transition
    // eligibility, and the check after reading the thread.
    for (read, nth) in [
        ("pull", "1"),
        ("pull", "2"),
        ("pull", "3"),
        ("comments", "1"),
    ] {
        let forge = Forge::new(&[REVIEW_REQUESTED]);
        forge.set(&format!("fail-{read}-1"), nth);
        assert_eq!(forge.pass(1).flagged, 0, "{read}");
        assert_eq!(forge.writes(), 0, "{read}");
        assert_eq!(forge.pass(1).flagged, 1, "{read}");
        assert_eq!(
            (forge.notices().len(), forge.labels()),
            (1, FLAGGED.map(String::from).to_vec())
        );
    }
}

#[test]
#[serial]
fn a_failed_post_comment_recheck_leaves_the_labels_for_a_later_pass() {
    let forge = Forge::new(&[REVIEW_REQUESTED]);
    forge.set("fail-pull-1", "4");
    assert_eq!(forge.pass(1).flagged, 0);
    assert_eq!(forge.calls("pr edit"), 0);
    assert_eq!(forge.notices(), [101]);

    assert_eq!(forge.pass(2).flagged, 1);
    assert_eq!(forge.calls("pr comment"), 1);
    assert_eq!(forge.labels(), FLAGGED);
}

/// The thread as `gh` lists it, holding only `comments`.
fn listed(forge: &Forge, ids: &[u64]) -> String {
    let bodies: Vec<_> = ids
        .iter()
        .map(|id| std::fs::read_to_string(forge.state(&format!("comments/{id}"))).unwrap())
        .collect();
    format!("[{}]", bodies.join(","))
}

/// The conflict clears and then returns at the same head.
fn conflict_returns(forge: &Forge) {
    forge.set("mergeable", "false");
    forge.set("listing.json", &listing(&[row(PR, &[REVIEW_REQUESTED]).sha(HEAD)]));
}

fn base_is_clean(forge: &Forge) {
    forge.set("mergeable", "true");
    forge.set("listing.json", &listing(&[row(PR, &FLAGGED).sha(HEAD)]));
}

#[test]
#[serial]
fn a_read_predating_the_clear_does_not_reuse_the_spent_notice() {
    let forge = Forge::new(&[REVIEW_REQUESTED]);
    assert_eq!(forge.pass(1).flagged, 1);
    base_is_clean(&forge);
    assert_eq!(forge.pass(1).cleared, 1);

    conflict_returns(&forge);
    forge.set("stale-first-2", &listed(&forge, &[101]));
    assert_eq!(forge.pass(2).flagged, 1);
    assert_eq!(forge.notices(), [101, 103]);

    base_is_clean(&forge);
    assert_eq!(forge.pass(2).cleared, 1);
    assert_eq!(forge.labels(), [REVIEW_REQUESTED]);
}

/// The clear restored the review label but its comment never landed.
#[test]
#[serial]
fn an_interrupted_clear_does_not_leave_its_notice_standing() {
    for lagging_first_read in [false, true] {
        let forge = Forge::new(&[REVIEW_REQUESTED]);
        assert_eq!(forge.pass(1).flagged, 1);
        base_is_clean(&forge);
        forge.set("fail-comment-1", "1");
        assert_eq!(forge.pass(1).cleared, 0);
        assert_eq!(forge.labels(), [REVIEW_REQUESTED]);

        conflict_returns(&forge);
        if lagging_first_read {
            forge.set("stale-first-2", "[]");
        }
        assert_eq!(forge.pass(2).flagged, 1);
        assert_eq!(forge.notices(), [101, 102], "lagging={lagging_first_read}");
    }
}

#[test]
#[serial]
fn an_unreadable_timeline_does_not_reuse_a_notice() {
    let forge = Forge::new(&[REVIEW_REQUESTED]);
    forge.put(&notice(50));
    forge.set("fail-timeline-1", "1");
    assert_eq!(forge.pass(1).flagged, 0);
    assert_eq!(forge.writes(), 0);
    assert_eq!(forge.pass(1).flagged, 1);
    assert_eq!(forge.notices(), [50]);
}

/// A verdict lands after the hosts' first reads (or those reads miss it), and
/// both then post: the two notices are one conflict, the one after it.
#[test]
#[serial]
fn a_verdict_the_first_reads_missed_does_not_stop_the_cleanup() {
    let forge = Forge::new(&[REVIEW_REQUESTED]);
    forge.put(&verdict(99));
    forge.set("stale-first-1", "[]");
    forge.set("stale-first-2", "[]");
    forge.passes_at_once(2);
    assert_eq!(forge.notices(), [101]);
}

/// The first label edit is refused and the PR is frozen before the retry.
#[test]
#[serial]
fn a_label_retry_leaves_a_newly_frozen_pr_alone() {
    for (labels, mergeable) in [
        (&[APPROVED, "loom:operator"][..], "false"),
        (&[APPROVED, MERGE_CONFLICT][..], "true"),
        (&[REVIEW_REQUESTED, MERGE_CONFLICT][..], "true"),
    ] {
        let forge = Forge::new(labels);
        forge.set("mergeable", mergeable);
        forge.set("freeze-on-edit-1", "");
        forge.pass(1);
        assert_eq!(forge.calls("pr edit"), 1, "{labels:?}");
        let mut want: Vec<_> = labels.iter().copied().chain(["loom:frozen"]).collect();
        want.sort_unstable();
        assert_eq!(forge.labels(), want);
    }
}

/// Host 1's label edit failed and an approval landed: host 2's first read
/// shows only the notice, so only the read before relabeling can tell.
#[test]
#[serial]
fn a_verdict_after_the_reused_notice_stops_the_relabel() {
    let forge = Forge::new(&[REVIEW_REQUESTED]);
    forge.put(&notice(50));
    forge.put(&verdict(51));
    forge.set("stale-first-1", &listed(&forge, &[50]));
    assert_eq!(forge.pass(1).flagged, 0);
    assert_eq!(forge.writes(), 0);
    assert_eq!(forge.labels(), [REVIEW_REQUESTED]);
    assert_eq!(forge.pass(1).flagged, 1);
    assert_eq!(forge.notices(), [50, 101]);
}

#[test]
#[serial]
fn a_clear_that_lands_late_does_not_end_a_newer_conflict() {
    let forge = Forge::new(&[REVIEW_REQUESTED]);
    forge.put(&notice(50));
    forge.put(&notice(60));
    forge.put(&comment(
        70,
        format!("{BASE_CONFLICT_CLEARED_MARKER}\n<!-- loom:base-conflict-resolves flag=50 -->\n"),
    ));
    forge.labelled(&FLAGGED);
    base_is_clean(&forge);
    assert_eq!(forge.pass(1).cleared, 1);
    assert_eq!(forge.labels(), [REVIEW_REQUESTED]);
    let posted = std::fs::read_to_string(forge.state("comments/101")).unwrap();
    assert!(posted.contains("loom:base-conflict-resolves flag=60"), "{posted}");
}

#[test]
fn cleanup_covers_its_own_conflict_after_that_has_ended() {
    let thread = [notice(101), notice(102), verdict(103)];
    assert_eq!(surplus(&thread, HEAD, None, Some(101), |_| true), Some(vec![102]));
    assert_eq!(surplus(&thread, HEAD, None, Some(102), |_| true), Some(vec![102]));
    // A verdict between the posts makes them two conflicts.
    let thread = [notice(101), verdict(102), notice(103)];
    for own in [101, 103] {
        assert_eq!(surplus(&thread, HEAD, None, Some(own), |_| true), Some(vec![]), "{own}");
    }
}

#[test]
#[serial]
fn cleanup_deletes_nothing_from_a_frozen_pr() {
    let forge = Forge::new(&[REVIEW_REQUESTED]);
    forge.put(&notice(101));
    forge.put(&notice(102));
    for (writable, left) in [(Some(false), 2), (None, 2), (Some(true), 1)] {
        settle(&forge.gh(1), &forge.root(1), PR, HEAD, None, Some(102), || writable);
        assert_eq!(forge.notices().len(), left, "{writable:?}");
    }
}
