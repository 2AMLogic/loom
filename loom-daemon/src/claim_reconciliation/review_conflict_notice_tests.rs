//! #17667: one notice per base conflict, however many hosts flag it.
//!
//! The end-to-end tests run whole passes against one shared fake forge
//! ([`Forge`]): every host has its own `gh` and its own workspace root, and
//! the PR's labels and comments live in files all of them read and write.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::super::{
    flag_comment_body, reconcile_review_conflicts, ReviewConflictStats, APPROVED,
    BASE_CONFLICT_CLEARED_MARKER, CHANGES_REQUESTED, MERGE_CONFLICT, REVIEW_CONFLICT_ENABLED_ENV,
    REVIEW_REQUESTED,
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

fn ids(notices: &[&ThreadComment]) -> Vec<u64> {
    notices.iter().filter_map(|c| c.id).collect()
}

#[test]
fn a_notice_stands_until_the_conflict_it_describes_has_ended() {
    let chatter = comment(9, "just a comment");
    assert_eq!(ids(&standing(&[notice(1), chatter.clone()], HEAD)), [1]);
    assert_eq!(ids(&standing(&[notice(1), notice(2), chatter.clone()], HEAD)), [1, 2]);
    // Cleared, or superseded by a verdict: the next conflict needs its own.
    assert!(standing(&[notice(1), cleared(2)], HEAD).is_empty());
    assert!(standing(&[notice(1), verdict(2)], HEAD).is_empty());
    // It got its own: only that one stands.
    assert_eq!(ids(&standing(&[notice(1), cleared(2), notice(3)], HEAD)), [3]);
    // Another head's notice is another conflict.
    assert!(standing(&[notice(1)], OTHER).is_empty());
    assert!(standing(&[chatter], HEAD).is_empty());
    assert!(standing(&[], HEAD).is_empty());
}

#[test]
fn a_comment_quoting_a_notice_is_not_one() {
    let quote = comment(1, format!("see this:\n{}", flag_comment_body(HEAD)));
    assert!(standing(&[quote], HEAD).is_empty());
}

#[test]
fn every_host_deletes_all_but_the_oldest() {
    let thread = [notice(1), notice(2), notice(3)];
    for own in 1..=3 {
        assert_eq!(surplus(&thread, HEAD, Some(own), |_| true), Some(vec![2, 3]), "{own}");
    }
    assert_eq!(surplus(&[notice(1)], HEAD, Some(1), |_| true), Some(vec![]));
    // An earlier conflict's notice is history, not a duplicate.
    assert_eq!(
        surplus(&[notice(1), cleared(2), notice(3), notice(4)], HEAD, Some(4), |_| true),
        Some(vec![4])
    );
}

#[test]
fn a_read_older_than_the_post_decides_nothing() {
    assert_eq!(surplus(&[], HEAD, Some(2), |_| true), None);
    assert_eq!(surplus(&[notice(3)], HEAD, Some(2), |_| true), None);
    // An older notice settles it, whether or not our own is visible yet.
    assert_eq!(surplus(&[notice(1)], HEAD, Some(2), |_| true), Some(vec![2]));
}

#[test]
fn an_unknown_accounts_notice_is_left_alone_but_our_own_is_not() {
    let thread = [notice(1), notice(2), notice(3)];
    assert_eq!(surplus(&thread, HEAD, Some(2), |_| false), Some(vec![2]));
    assert_eq!(surplus(&thread, HEAD, Some(1), |_| false), Some(vec![]));
    // `gh` printed no id: what the fleet wrote is still tidied.
    assert_eq!(surplus(&thread, HEAD, None, |_| true), Some(vec![2, 3]));
    assert_eq!(surplus(&[], HEAD, None, |_| true), Some(vec![]));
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
/// `barrier` (N: a host's first comments read waits until N hosts have made
/// theirs), `lag-<h>` (N: after its post, the host's next N comments reads
/// still answer what it read before), and `fail-<verb>-<h>` (N: the host's
/// Nth such call from now fails; the verbs are `pull`, `comments`, `edit` and
/// `delete`).
struct Forge {
    dir: tempfile::TempDir,
    _env: EnvGuard,
}

const GH: &str = r##"#!/usr/bin/env bash
S='@STATE@'; H='@HOST@'
printf '%s\n' "$H ${*//$'\n'/ }" >> "$S/log"
lock() { until mkdir "$S/lock" 2>/dev/null; do sleep 0.01; done; }
unlock() { rmdir "$S/lock"; }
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
    labels=$(sed 's/.*/{"name":"&"}/' "$S/labels" | paste -sd, -)
    printf 'HTTP/2.0 200 OK\r\n\r\n'
    echo "{\"number\":7,\"state\":\"$(cat "$S/state")\",\"mergeable\":$(cat "$S/mergeable"),\"labels\":[$labels],\"head\":{\"sha\":\"$(cat "$S/head")\"}}" ;;
  api*'/issues/7/comments?per_page='*)
    fail_once comments
    if [ -s "$S/lag-$H" ] && [ -e "$S/posted-$H" ]; then
      left=$(cat "$S/lag-$H")
      if [ "$left" -gt 0 ]; then echo $((left - 1)) > "$S/lag-$H"; cat "$S/seen-$H"; exit 0; fi
    fi
    lock; thread > "$S/now-$H"; unlock
    if [ ! -e "$S/seen-$H" ]; then
      cp "$S/now-$H" "$S/seen-$H"
      if [ -e "$S/barrier" ]; then
        : > "$S/arrived-$H"
        until [ "$(ls "$S" | grep -c '^arrived-')" -ge "$(cat "$S/barrier")" ]; do sleep 0.01; done
      fi
    fi
    cat "$S/now-$H" ;;
  'pr comment 7 --body '*)
    lock
    id=$(($(cat "$S/next") + 1)); echo "$id" > "$S/next"
    printf '{"id":%s,"user":{"login":"loom-fleet-dispatch[bot]","type":"Bot"},"body":"%s"}\n' "$id" "${5//$'\n'/\\n}" > "$S/comments/$id"
    : > "$S/posted-$H"
    unlock
    echo "https://github.com/o/r/pull/7#issuecomment-$id" ;;
  'pr edit 7 '*)
    fail_once edit
    lock
    shift 3
    while [ $# -ge 2 ]; do
      grep -vxF -- "$2" "$S/labels" > "$S/labels.new"
      if [ "$1" = --add-label ]; then echo "$2" >> "$S/labels.new"; fi
      mv "$S/labels.new" "$S/labels"; shift 2
    done
    unlock ;;
  api*'/issues/comments/'*' --method DELETE')
    fail_once delete
    id="${2##*/}"
    rm "$S/comments/$id" 2>/dev/null || { echo 'gh: Not Found (HTTP 404)' >&2; exit 1; } ;;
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
    /// before any of them posts.
    fn passes_at_once(&self, hosts: u32) -> Vec<ReviewConflictStats> {
        self.set("barrier", &hosts.to_string());
        let stats = std::thread::scope(|s| {
            let running: Vec<_> = (1..=hosts).map(|h| s.spawn(move || self.pass(h))).collect();
            running.into_iter().map(|t| t.join().unwrap()).collect()
        });
        std::fs::remove_file(self.state("barrier")).unwrap();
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
                std::fs::read_to_string(p)
                    .unwrap()
                    .contains(BASE_CONFLICT_MARKER)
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
        assert_eq!(forge.calls("pr comment"), hosts as usize, "the race happened");
        assert_eq!(forge.notices(), [101], "{hosts} hosts");
        assert_eq!(forge.labels(), FLAGGED, "{hosts} hosts");
        assert!(stats.iter().all(|s| s.flagged == 1), "{stats:?}");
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
    assert_eq!(forge.calls("pr comment"), 2, "the race happened");
    assert_eq!(forge.notices(), [101]);
}

#[test]
#[serial]
fn a_failed_delete_or_read_is_tried_again_in_the_same_pass() {
    let forge = Forge::new(&[REVIEW_REQUESTED]);
    forge.set("fail-delete-1", "1");
    forge.set("fail-delete-2", "1");
    forge.passes_at_once(2);
    assert_eq!(forge.calls("pr comment"), 2, "the race happened");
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
    let forge = Forge::new(&[REVIEW_REQUESTED]);
    forge.labelled(&[APPROVED]);
    assert_eq!(forge.pass(1).flagged, 1);
    assert_eq!(forge.labels(), FLAGGED);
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

/// An unreadable PR or thread writes nothing, and nothing is left behind that
/// would stop the next pass.
#[test]
#[serial]
fn a_failed_read_leaves_the_conflict_for_the_next_pass() {
    // `pull` 1 is the pass's mergeability read, 2 the re-read before the write.
    for (read, nth) in [("pull", "1"), ("pull", "2"), ("comments", "1")] {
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
