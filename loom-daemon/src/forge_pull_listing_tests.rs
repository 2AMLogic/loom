//! Unit tests for [`crate::forge_pull_listing`] (#10349).

use super::*;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

const FULL_ROW: &str = r#"[{
  "number": 502, "state": "open", "draft": true, "title": "t",
  "created_at": "2026-10-01T00:00:00Z", "updated_at": "2026-10-02T00:00:00Z",
  "user": {"login": "alice", "type": "User"},
  "author_association": "MEMBER", "body": "Closes #77",
  "labels": [{"name": "loom:reviewing"}, {"name": "loom:pr"}],
  "head": {"ref": "feature/issue-77", "sha": "abc", "repo": {"full_name": "o/r"}},
  "base": {"ref": "main"},
  "mergeable": true
}]"#;

#[test]
fn parses_every_field_the_passes_read() {
    let rows = parse_rest_pulls(FULL_ROW).unwrap();
    assert_eq!(
        rows,
        vec![RestPull {
            number: 502,
            state: "open".to_string(),
            draft: true,
            title: Some("t".to_string()),
            created_at: Some("2026-10-01T00:00:00Z".to_string()),
            updated_at: Some("2026-10-02T00:00:00Z".to_string()),
            author: Some("alice".to_string()),
            labels: vec!["loom:reviewing".to_string(), "loom:pr".to_string()],
            head_ref: Some("feature/issue-77".to_string()),
            head_sha: Some("abc".to_string()),
            base_ref: Some("main".to_string()),
            body: Some("Closes #77".to_string()),
            author_association: Some("MEMBER".to_string()),
            author_is_bot: false,
            head_repo: Some("o/r".to_string()),
        }]
    );
    assert!(rows[0].has_label("loom:pr"));
    assert!(!rows[0].has_label("loom:treating"));
}

#[test]
fn a_sparse_row_parses_leniently_and_garbage_does_not() {
    let rows = parse_rest_pulls(r#"[{"number": 3, "draft": null, "head": null}]"#).unwrap();
    assert_eq!(rows[0].number, 3);
    assert!(!rows[0].draft);
    assert_eq!((rows[0].head_sha.as_deref(), rows[0].base_ref.as_deref()), (None, None));
    assert!(rows[0].labels.is_empty());
    assert_eq!((rows[0].body.as_deref(), rows[0].head_repo.as_deref()), (None, None));
    let bot = parse_rest_pulls(r#"[{"number": 4, "user": {"login": "x[bot]", "type": "Bot"}}]"#);
    assert!(bot.unwrap()[0].author_is_bot);
    assert!(parse_rest_pulls("not json").is_err());
    assert!(parse_rest_pulls(r#"{"message": "Not Found"}"#).is_err());
}

#[test]
fn mergeable_maps_true_false_null_and_absent() {
    let m = |body: &str| parse_pull_state(body).unwrap().mergeable;
    assert_eq!(m(r#"{"mergeable": true}"#), Some(true));
    assert_eq!(m(r#"{"mergeable": false}"#), Some(false));
    assert_eq!(m(r#"{"mergeable": null}"#), None);
    assert_eq!(m(r#"{"number": 1}"#), None);
    assert!(parse_pull_state("nope").is_err());
}

#[test]
fn pull_state_pairs_mergeable_with_the_same_responses_head() {
    let rest = r#"{"number": 4, "mergeable": false, "head": {"ref": "b", "sha": "h1"}}"#;
    let want = PullState {
        mergeable: Some(false),
        head_sha: Some("h1".to_string()),
    };
    assert_eq!(parse_pull_state(rest).unwrap(), want);
    let reduced = r#"{"mergeable": false, "head_sha": "h1"}"#;
    assert_eq!(parse_pull_state(reduced).unwrap(), want, "the cached shape round-trips");
    assert!(is_current_pull_entry(r#"{"mergeable":null,"head_sha":null}"#));
    assert!(!is_current_pull_entry(r#"{"mergeable":true}"#), "pre-#10382 shape");
}

#[test]
fn the_url_lists_open_prs_newest_first_one_page_at_a_time() {
    assert_eq!(
        build_pulls_url(Some("o/r"), 2),
        "repos/o/r/pulls?state=open&sort=created&direction=desc&per_page=100&page=2"
    );
    assert!(build_pulls_url(None, 1).starts_with("repos/{owner}/{repo}/pulls?state=open"));
}

/// A fake `gh` that logs its argv, answers page 1 with `page1` rows and every
/// other page with `[]`, with `200 + ETag` unless the caller presents the
/// page's ETag (then `304` + exit 1, like real gh). `pulls/<n>` answers
/// `mergeable: false` at head `h` with its own ETag on the same rule.
fn write_fake_gh(dir: &Path, page1_rows: usize) -> (PathBuf, PathBuf) {
    let log = dir.join("gh.log");
    let rows: Vec<String> = (1..=page1_rows)
        .map(|n| format!(r#"{{"number":{n},"head":{{"sha":"s{n}"}}}}"#))
        .collect();
    let page1 = format!("[{}]", rows.join(","));
    let script = format!(
        r#"#!/bin/sh
printf '%s\n' "$*" >> '{log}'
case "$*" in
  *'If-None-Match'*)
    printf 'HTTP/2.0 304 Not Modified\r\n\r\n'
    echo 'gh: Not Modified (HTTP 304)' 1>&2
    exit 1 ;;
  *'pulls?state=open'*'&page=1'*)
    printf 'HTTP/2.0 200 OK\r\nEtag: W/"p1"\r\n\r\n'
    echo '{page1}' ;;
  *'pulls?state=open'*)
    printf 'HTTP/2.0 200 OK\r\nEtag: W/"p2"\r\n\r\n'
    echo '[]' ;;
  *'/pulls/'*)
    printf 'HTTP/2.0 200 OK\r\nEtag: W/"m"\r\n\r\n'
    echo '{{"mergeable": false, "head": {{"sha": "h"}}}}' ;;
  *)
    echo 'gh: Something went wrong (HTTP 502)' 1>&2
    exit 1 ;;
esac
"#,
        log = log.display()
    );
    let bin = dir.join("fake-gh.sh");
    std::fs::write(&bin, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    (bin, log)
}

fn log_lines(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[cfg(unix)]
#[test]
fn a_second_listing_is_served_by_a_304() {
    let dir = tempfile::tempdir().unwrap();
    let (gh, log) = write_fake_gh(dir.path(), 2);
    let first = list_open_pulls_cached_as("test", &gh, Some(dir.path()), None, 3).unwrap();
    let second = list_open_pulls_cached_as("test", &gh, Some(dir.path()), None, 3).unwrap();
    assert_eq!(first.len(), 2);
    assert_eq!(first, second, "the 304 serves the cached rows");
    let lines = log_lines(&log);
    assert_eq!(lines.len(), 2, "a short page ends paging: {lines:?}");
    assert!(!lines[0].contains("If-None-Match"), "{lines:?}");
    assert!(lines[1].contains(r#"If-None-Match: W/"p1""#), "{lines:?}");
}

#[cfg(unix)]
#[test]
fn a_full_page_pages_on_and_page_1_is_revalidated() {
    let dir = tempfile::tempdir().unwrap();
    let (gh, log) = write_fake_gh(dir.path(), PER_PAGE);
    let rows = list_open_pulls_cached_as("test", &gh, Some(dir.path()), None, 3).unwrap();
    assert_eq!(rows.len(), PER_PAGE);
    let lines = log_lines(&log);
    assert_eq!(lines.len(), 3, "page 2 was short, then page 1 revalidates: {lines:?}");
    assert!(lines[2].contains(r#"If-None-Match: W/"p1""#), "{lines:?}");
}

/// #10382: filling every page is an error, not a warning plus a truncated
/// `Ok` — `pr.list-open` is `complete-required`.
#[cfg(unix)]
#[test]
fn filling_every_page_is_an_error_not_a_truncated_listing() {
    let dir = tempfile::tempdir().unwrap();
    let (gh, log) = write_fake_gh(dir.path(), PER_PAGE);
    let err = list_open_pulls_cached_as("test", &gh, Some(dir.path()), None, 1).unwrap_err();
    assert!(err.to_string().contains("incomplete"), "{err}");
    assert_eq!(log_lines(&log).len(), 1, "max_pages = 1 never reads page 2");
}

#[cfg(unix)]
#[test]
fn mergeable_is_a_conditional_single_pr_read() {
    let dir = tempfile::tempdir().unwrap();
    let (gh, log) = write_fake_gh(dir.path(), 0);
    for _ in 0..2 {
        let m = pull_state_cached_as("test", &gh, Some(dir.path()), None, 42).unwrap();
        assert_eq!((m.mergeable, m.head_sha.as_deref()), (Some(false), Some("h")));
    }
    let lines = log_lines(&log);
    assert!(lines[0].contains("/pulls/42"), "{lines:?}");
    assert!(lines[1].contains(r#"If-None-Match: W/"m""#), "{lines:?}");
}

#[cfg(unix)]
#[test]
fn errors_carry_stderr_for_the_rate_limit_classifier() {
    let dir = tempfile::tempdir().unwrap();
    let (gh, _) = write_fake_gh(dir.path(), 0);
    let err = conditional_get(
        store::ConditionalRead::new("test", PR_LIST_OPEN),
        &gh,
        Some(dir.path()),
        &store::resolve_target(Some(dir.path()), Some("o/r")),
        "repos/o/r/other",
        Kind::Listing,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("HTTP 502"), "{err}");
}

/// Clears this thread's opted-in daemon store on drop, even on a panic.
struct StoreGuard;
impl Drop for StoreGuard {
    fn drop(&mut self) {
        store::set_test_daemon_store_dir(None);
    }
}

#[cfg(unix)]
#[test]
fn a_per_pr_entry_stores_only_mergeable_and_head_and_stale_ones_are_pruned() {
    let dir = tempfile::tempdir().unwrap();
    let store_dir = dir.path().join("store");
    // 0700 regardless of umask: the store purges a dir others could write
    // (a umask-002 host would otherwise wipe the seeded files).
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&store_dir)
            .unwrap();
    }
    store::set_test_daemon_store_dir(Some(store_dir.clone()));
    let _guard = StoreGuard;
    let (gh, _) = write_fake_gh(dir.path(), 0);
    let old = SystemTime::now() - PULL_ENTRY_MAX_AGE - Duration::from_secs(60);

    // A closed PR's leftovers, last written beyond the max age: one on disk,
    // one only in the hot layer. Plus a fresh per-PR file and an old listing
    // page, neither of which may be touched.
    let stale_disk = store_dir.join(format!("{PULL_PREFIX}00000000deadbeef.json"));
    let fresh_disk = store_dir.join(format!("{PULL_PREFIX}00000000cafef00d.json"));
    let old_listing = store_dir.join("listing-00000000feedface.json");
    for p in [&stale_disk, &fresh_disk, &old_listing] {
        std::fs::write(p, r#"{"etag":"W/\"x\"","body":"{}"}"#).unwrap();
    }
    for p in [&stale_disk, &old_listing] {
        std::fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    let hot_key = format!("stale-hot-{}", dir.path().display());
    let listing_key = format!("old-listing-hot-{}", dir.path().display());
    {
        let mut guard = cache().lock().unwrap();
        let entry = |pull_written| CacheEntry {
            etag: "W/\"x\"".to_string(),
            body: Arc::new("{}".to_string()),
            pull_written,
        };
        guard.insert(hot_key.clone(), entry(Some(old)));
        guard.insert(listing_key.clone(), entry(None));
    }

    let m = pull_state_cached_as("test", &gh, Some(dir.path()), None, 42).unwrap();
    assert_eq!(m.mergeable, Some(false));

    assert!(!stale_disk.exists(), "a per-PR file past the max age is pruned");
    assert!(fresh_disk.exists(), "a fresh per-PR file survives");
    assert!(old_listing.exists(), "listing pages are never age-pruned");
    let guard = cache().lock().unwrap();
    assert!(!guard.contains_key(&hot_key), "a stale hot per-PR entry is pruned");
    assert!(guard.contains_key(&listing_key), "a hot listing entry is not");
    drop(guard);

    // The new entry holds only mergeable + head, never the full PR body.
    let written: Vec<_> = std::fs::read_dir(&store_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p != &fresh_disk && p != &old_listing)
        .collect();
    assert_eq!(written.len(), 1, "{written:?}");
    let entry = store::read_disk_entry(&written[0]).unwrap();
    assert_eq!(entry.body, r#"{"mergeable":false,"head_sha":"h"}"#);
    cache().lock().unwrap().remove(&hot_key);
    cache().lock().unwrap().remove(&listing_key);
}

/// A fake `gh` for `pulls/<n>/files` pages (#10382): pages `1..=full_pages`
/// carry [`PER_PAGE`] files each, the next page one file. Each page's ETag
/// names its PR and page (`W/"f<n>.<p>"`), so one test's entry is never
/// another's. Row `i` of a page
/// is `p{page}/f{i}.rs`; every third row is a rename (`previous_filename`
/// set, the metadata the ratification hold reads, #15877), every fifth a
/// removal. Each page has its own ETag and answers `304` when that ETag is
/// presented. `pulls?head=` answers with `head_rows`. A `fail` file beside
/// the script makes every files page a `502`.
fn write_files_gh(dir: &Path, full_pages: usize, head_rows: &str) -> (PathBuf, PathBuf) {
    let log = dir.join("gh.log");
    let script = format!(
        r#"#!/bin/sh
printf '%s\n' "$*" >> '{log}'
case "$*" in
  *'pulls?head='*)
    printf 'HTTP/2.0 200 OK\r\n\r\n'
    echo '{head_rows}'
    exit 0 ;;
esac
if test -f '{fail}'; then
  echo 'gh: Something went wrong (HTTP 502)' 1>&2
  exit 1
fi
p="${{3##*page=}}"
n="${{3#*/pulls/}}"; n="${{n%%/*}}"
case "$*" in
  *"If-None-Match: W/\"f$n.$p\""*)
    printf 'HTTP/2.0 304 Not Modified\r\n\r\n'
    exit 1 ;;
esac
printf 'HTTP/2.0 200 OK\r\nEtag: W/"f%s.%s"\r\n\r\n' "$n" "$p"
if [ "$p" -le {full_pages} ]; then n={per_page}; else n=1; fi
i=0; sep='['
while [ "$i" -lt "$n" ]; do
  r=$((i % 3)); d=$((i % 5))
  if test "$r" -eq 2; then prev=',"previous_filename":"p'"$p"'/old/f'"$i"'.rs"'; else prev=''; fi
  if test "$d" -eq 4; then st=removed; elif test "$r" -eq 2; then st=renamed; else st=modified; fi
  printf '%s{{"filename":"p%s/f%s.rs","status":"%s","patch":"@@ big"%s}}' "$sep" "$p" "$i" "$st" "$prev"; sep=','; i=$((i+1))
done
echo ']'
"#,
        log = log.display(),
        fail = dir.join("fail").display(),
        per_page = PER_PAGE,
    );
    let bin = dir.join("fake-files-gh.sh");
    std::fs::write(&bin, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    (bin, log)
}

#[test]
fn file_rows_parse_from_rest_objects_and_the_reduced_record_shape() {
    use crate::forge_pull_listing::{parse_file_records, FileRecord};
    // The REST object carries more than the record keeps; the patch never
    // survives the parse.
    let rest = r#"[{"filename":"a.rs","status":"modified","patch":"@@","sha":"abc"},
        {"filename":"b.md","status":"renamed","previous_filename":"old/b.md"}]"#;
    assert_eq!(parse_files(rest).unwrap(), vec!["a.rs", "b.md"]);
    assert_eq!(
        parse_file_records(rest).unwrap(),
        vec![
            FileRecord {
                filename: "a.rs".into(),
                status: "modified".into(),
                previous_filename: None
            },
            FileRecord {
                filename: "b.md".into(),
                status: "renamed".into(),
                previous_filename: Some("old/b.md".into())
            }
        ]
    );
    // A `304` replays the reduced shape: the same three fields, no patch.
    let reduced = serde_json::to_string(&parse_file_records(rest).unwrap()).unwrap();
    assert_eq!(parse_file_records(&reduced).unwrap(), parse_file_records(rest).unwrap());
    assert!(!reduced.contains("patch"));
    // The names view asks only for `filename` (the merge-sequence fixtures
    // carry no `status`), and reads the record shape back.
    assert_eq!(parse_files(r#"[{"filename":"a.rs"}]"#).unwrap(), ["a.rs"]);
    assert_eq!(parse_files(&reduced).unwrap(), ["a.rs", "b.md"]);
    assert!(parse_files(r#"["a.rs"]"#).is_err(), "a bare name is not a row");
    assert!(parse_files(r#"{"message":"Not Found"}"#).is_err());
}

/// #15864 / #15877: a record the hold cannot place is not skipped — the file
/// it stands for might be the one that declares ratification-by-merge.
#[test]
fn a_file_page_it_cannot_place_is_an_error_not_a_shorter_list() {
    use crate::forge_pull_listing::parse_file_records;
    for bad in [
        r#"{"message":"Not Found"}"#,
        r#"["a.rs","b.md"]"#,
        r#"[{"filename":"a.rs"}]"#,
        r#"[{"filename":"a.rs","status":"added"},{"status":"added"}]"#,
        r#"[{"filename":"a.rs","status":7}]"#,
    ] {
        let err = parse_file_records(bad).unwrap_err();
        assert!(!err.to_string().is_empty(), "{bad}");
    }
}

#[cfg(unix)]
#[test]
fn changed_files_page_until_a_short_page_and_union_the_pages() {
    let dir = tempfile::tempdir().unwrap();
    let (gh, log) = write_files_gh(dir.path(), 1, "[]");
    let files = pull_files_cached_as("test", &gh, Some(dir.path()), None, 7).unwrap();
    assert_eq!(files.len(), PER_PAGE + 1);
    assert!(files.contains("p1/f0.rs") && files.contains("p2/f0.rs"), "{files:?}");
    let lines = log_lines(&log);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[0].contains("pulls/7/files?per_page=100&page=1"), "{lines:?}");
    assert!(lines[1].contains("pulls/7/files?per_page=100&page=2"), "{lines:?}");
}

/// #15877: the records keep each file's `status` and `previous_filename`
/// across pages, on a fresh read and on a `304` replay alike.
#[cfg(unix)]
#[test]
fn file_records_keep_rename_and_removal_metadata_fresh_and_on_a_304() {
    use crate::forge_pull_listing::{pull_file_records_cached_as, FileRecord};
    let dir = tempfile::tempdir().unwrap();
    let (gh, log) = write_files_gh(dir.path(), 1, "[]");
    let fresh = pull_file_records_cached_as("test", &gh, Some(dir.path()), None, 7).unwrap();
    assert_eq!(fresh.len(), PER_PAGE + 1);
    let rec = |filename: &str, status: &str, previous_filename: Option<&str>| FileRecord {
        filename: filename.into(),
        status: status.into(),
        previous_filename: previous_filename.map(str::to_string),
    };
    assert_eq!(fresh[0], rec("p1/f0.rs", "modified", None));
    assert_eq!(fresh[2], rec("p1/f2.rs", "renamed", Some("p1/old/f2.rs")));
    assert_eq!(fresh[4], rec("p1/f4.rs", "removed", None));
    assert_eq!(
        fresh[PER_PAGE],
        rec("p2/f0.rs", "modified", None),
        "page two is read and merged"
    );

    // The second walk presents both ETags; every 304 serves the records
    // the 200 did, metadata included.
    let replayed = pull_file_records_cached_as("test", &gh, Some(dir.path()), None, 7).unwrap();
    assert_eq!(replayed, fresh);
    let lines = log_lines(&log);
    assert_eq!(lines.len(), 4, "{lines:?}");
    assert!(lines[2].contains(r#"If-None-Match: W/"f7.1""#), "{lines:?}");
    assert!(lines[3].contains(r#"If-None-Match: W/"f7.2""#), "{lines:?}");
}

/// A failed page is an error, never an empty or short list — on a cold read
/// and on a warm one whose ETag the forge no longer honours.
#[cfg(unix)]
#[test]
fn a_failed_files_page_is_an_error_cold_or_warm() {
    use crate::forge_pull_listing::pull_file_records_cached_as;
    let dir = tempfile::tempdir().unwrap();
    let (gh, log) = write_files_gh(dir.path(), 0, "[]");
    let fail = dir.path().join("fail");
    std::fs::write(&fail, "").unwrap();
    let err = pull_file_records_cached_as("test", &gh, Some(dir.path()), None, 7).unwrap_err();
    assert!(format!("{err:#}").contains("502"), "{err:#}");
    assert_eq!(log_lines(&log).len(), 1, "nothing served from a failed page");

    // Warm the cache, then fail the forge: the stored ETag is presented and
    // the failure is still a failure.
    std::fs::remove_file(&fail).unwrap();
    let warm = pull_file_records_cached_as("test", &gh, Some(dir.path()), None, 7).unwrap();
    assert_eq!(warm.len(), 1);
    std::fs::write(&fail, "").unwrap();
    assert!(pull_file_records_cached_as("test", &gh, Some(dir.path()), None, 7).is_err());
}

#[cfg(unix)]
#[test]
fn a_full_last_files_page_is_complete_only_at_the_verified_count() {
    let dir = tempfile::tempdir().unwrap();
    let (gh, log) = write_files_gh(dir.path(), MAX_FILE_PAGES, "[]");
    let files = counted_file_records(&gh, dir.path(), "o/r", 7, ReadClass::Gate, MAX_CHANGED_FILES)
        .unwrap();
    assert_eq!(files.len(), MAX_CHANGED_FILES);
    assert!(require_complete_file_list(2, &[files[0].clone(), files[0].clone()]).is_err());
    assert_eq!(log_lines(&log).len(), MAX_FILE_PAGES);
    let why =
        counted_file_records(&gh, dir.path(), "o/r", 7, ReadClass::Gate, MAX_CHANGED_FILES + 1)
            .unwrap_err();
    assert!(why.to_string().contains("3001"));
    assert_eq!(log_lines(&log).len(), MAX_FILE_PAGES, "no file pages read for the oversized PR");
}

#[test]
fn a_walk_that_fills_githubs_file_cap_is_an_error_not_a_truncated_set() {
    let dir = tempfile::tempdir().unwrap();
    let (gh, log) = write_files_gh(dir.path(), MAX_FILE_PAGES, "[]");
    let err = pull_files_cached_as("test", &gh, Some(dir.path()), None, 8).unwrap_err();
    assert!(err.to_string().contains("truncated"), "{err}");
    assert_eq!(log_lines(&log).len(), MAX_FILE_PAGES, "never reads past the cap");
}

#[cfg(unix)]
#[test]
fn a_files_entry_stores_only_records_serves_a_304_and_is_age_pruned() {
    let dir = tempfile::tempdir().unwrap();
    let store_dir = dir.path().join("store");
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&store_dir)
            .unwrap();
    }
    store::set_test_daemon_store_dir(Some(store_dir.clone()));
    let _guard = StoreGuard;
    let old = SystemTime::now() - PULL_ENTRY_MAX_AGE - Duration::from_secs(60);
    let stale = store_dir.join(format!("{FILES_PREFIX}00000000deadbeef.json"));
    let old_listing = store_dir.join("listing-00000000feedface.json");
    for p in [&stale, &old_listing] {
        std::fs::write(p, r#"{"etag":"W/\"x\"","body":"[]"}"#).unwrap();
        let f = std::fs::File::options().write(true).open(p).unwrap();
        f.set_modified(old).unwrap();
    }

    let (gh, log) = write_files_gh(dir.path(), 0, "[]");
    let first = pull_files_cached_as("test", &gh, Some(dir.path()), None, 9).unwrap();
    assert!(!stale.exists(), "a files- entry past the max age is pruned");
    assert!(old_listing.exists(), "listing pages are never age-pruned");

    let written: Vec<_> = std::fs::read_dir(&store_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p != &old_listing)
        .collect();
    assert_eq!(written.len(), 1, "{written:?}");
    let name = written[0]
        .file_name()
        .unwrap()
        .to_string_lossy()
        .to_string();
    assert!(name.starts_with(FILES_PREFIX), "{name}");
    let entry = store::read_disk_entry(&written[0]).unwrap();
    assert_eq!(
        entry.body, r#"[{"filename":"p1/f0.rs","status":"modified","previous_filename":null}]"#,
        "the three record fields, never the patch"
    );

    // A second read presents the ETag; the 304 serves the reduced body.
    let second = pull_files_cached_as("test", &gh, Some(dir.path()), None, 9).unwrap();
    assert_eq!(first, second);
    let lines = log_lines(&log);
    assert!(lines[1].contains(r#"If-None-Match: W/"f9.1""#), "{lines:?}");
    cache()
        .lock()
        .unwrap()
        .retain(|_, e| e.etag != r#"W/"f9.1""#);
}

/// #15877: an entry written by the names-only build must not be presented —
/// its ETag would `304` into a body with no `status`. It is a miss, and the
/// `200` overwrites it in the record shape.
#[cfg(unix)]
#[test]
fn a_legacy_names_only_files_entry_is_a_cache_miss() {
    use crate::forge_pull_listing::pull_file_records_cached_as;
    let dir = tempfile::tempdir().unwrap();
    let store_dir = dir.path().join("store");
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&store_dir)
            .unwrap();
    }
    store::set_test_daemon_store_dir(Some(store_dir.clone()));
    let _guard = StoreGuard;
    let (gh, log) = write_files_gh(dir.path(), 0, "[]");

    // What the names-only build left behind, under the very ETag the stub
    // honours, at the entry's own key.
    let target = store::resolve_target(Some(dir.path()), None);
    let url = format!("repos/{{owner}}/{{repo}}/pulls/7/files?per_page={PER_PAGE}&page=1");
    let key = store::daemon_cache_key(Some(dir.path()), &target, &url);
    let entry = store::entry_path_with_prefix(&store_dir, FILES_PREFIX, &key);
    std::fs::write(&entry, r#"{"etag":"W/\"f7.1\"","body":"[\"p1/f0.rs\"]"}"#).unwrap();

    let records = pull_file_records_cached_as("test", &gh, Some(dir.path()), None, 7).unwrap();
    assert_eq!(records[0].status, "modified", "re-read, not served from the name array");
    let lines = log_lines(&log);
    assert_eq!(lines.len(), 1, "one unconditional request: {lines:?}");
    assert!(
        !lines[0].contains("If-None-Match"),
        "the stale entry was not presented: {lines:?}"
    );
    assert_eq!(
        store::read_disk_entry(&entry).unwrap().body,
        r#"[{"filename":"p1/f0.rs","status":"modified","previous_filename":null}]"#,
        "overwritten in the record shape"
    );
}

/// A fake `gh` for `issues/<n>/comments` pages: page 1 carries
/// [`PER_PAGE`] rows (or `page_one_rows`, when fewer), page 2 `page_two`.
/// Each page's ETag names its PR and page (`W/"c<n>.<p>"`) and answers `304`
/// when it is presented. A
/// `fail` file beside the script fails every page; a `fail2` file only
/// page 2.
fn write_comments_gh(dir: &Path, page_one_rows: usize, page_two: &str) -> (PathBuf, PathBuf) {
    let log = dir.join("gh.log");
    let script = format!(
        r#"#!/bin/sh
printf '%s\n' "$*" >> '{log}'
p="${{3##*page=}}"
n="${{3#*/issues/}}"; n="${{n%%/*}}"
if test -f '{fail}' || {{ test "$p" = 2 && test -f '{fail2}'; }}; then
  echo 'gh: Something went wrong (HTTP 502)' 1>&2
  exit 1
fi
case "$*" in
  *"If-None-Match: W/\"c$n.$p\""*)
    printf 'HTTP/2.0 304 Not Modified\r\n\r\n'
    exit 1 ;;
esac
printf 'HTTP/2.0 200 OK\r\nEtag: W/"c%s.%s"\r\n\r\n' "$n" "$p"
if test "$p" != 1; then echo '{page_two}'; exit 0; fi
i=0; sep='['
while [ "$i" -lt {rows} ]; do
  printf '%s{{"id":%s,"body":"comment %s"}}' "$sep" "$i" "$i"; sep=','; i=$((i+1))
done
echo ']'
"#,
        log = log.display(),
        fail = dir.join("fail").display(),
        fail2 = dir.join("fail2").display(),
        rows = page_one_rows,
    );
    let bin = dir.join("fake-comments-gh.sh");
    std::fs::write(&bin, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    (bin, log)
}

/// #15877: a PR's comment history is read page by page, the rows exactly as
/// the forge returned them, and an unchanged page replays as a `304`.
#[cfg(unix)]
#[test]
fn comment_pages_are_read_in_order_and_replayed_from_the_etag() {
    use crate::forge_pull_listing::{parse_comment_page, pull_comments_cached_as};
    let dir = tempfile::tempdir().unwrap();
    let two = r#"[{"id":900,"body":"last"}]"#;
    let (gh, log) = write_comments_gh(dir.path(), PER_PAGE, two);
    let rows = pull_comments_cached_as("test", &gh, Some(dir.path()), Some("o/r"), 7).unwrap();
    assert_eq!(rows.len(), PER_PAGE + 1, "page two is read and merged");
    assert_eq!(rows[0]["id"], 0);
    assert_eq!(rows[PER_PAGE - 1]["id"], PER_PAGE - 1);
    assert_eq!(rows[PER_PAGE]["body"], "last");
    let lines = log_lines(&log);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines[0].contains("--include repos/o/r/issues/7/comments?per_page=100&page=1"),
        "{lines:?}"
    );
    assert!(
        lines[1].contains("--include repos/o/r/issues/7/comments?per_page=100&page=2"),
        "{lines:?}"
    );

    // Unchanged: both pages answer 304 and serve what the 200 did.
    assert_eq!(
        pull_comments_cached_as("test", &gh, Some(dir.path()), Some("o/r"), 7).unwrap(),
        rows
    );
    let lines = log_lines(&log);
    assert!(lines[2].contains(r#"If-None-Match: W/"c7.1""#), "{lines:?}");
    assert!(lines[3].contains(r#"If-None-Match: W/"c7.2""#), "{lines:?}");

    // A short first page ends the walk: page two is never asked for.
    let short = tempfile::tempdir().unwrap();
    let (gh, log) = write_comments_gh(short.path(), 3, two);
    assert_eq!(
        pull_comments_cached_as("test", &gh, Some(short.path()), Some("o/r"), 8)
            .unwrap()
            .len(),
        3
    );
    assert_eq!(log_lines(&log).len(), 1);

    // A page that is not a listing of objects is unread.
    assert!(parse_comment_page(r#"{"message":"Not Found"}"#).is_err());
    assert!(parse_comment_page(r#"["plain"]"#).is_err());
    assert!(parse_comment_page("[{").is_err());
    assert_eq!(parse_comment_page("[]").unwrap().len(), 0);
}

/// A failed comment page — the first, or a later one — is an error, never a
/// shorter history; and so is one that fails after a warm read.
#[cfg(unix)]
#[test]
fn a_failed_comment_page_is_an_error_cold_or_warm() {
    use crate::forge_pull_listing::pull_comments_cached_as;
    let dir = tempfile::tempdir().unwrap();
    let (gh, log) = write_comments_gh(dir.path(), PER_PAGE, r#"[{"id":900}]"#);
    let fail = dir.path().join("fail");
    let fail2 = dir.path().join("fail2");
    std::fs::write(&fail, "").unwrap();
    assert!(pull_comments_cached_as("test", &gh, Some(dir.path()), Some("o/r"), 7).is_err());
    std::fs::remove_file(&fail).unwrap();

    // Page one reads, page two fails: the whole history is unread.
    std::fs::write(&fail2, "").unwrap();
    assert!(pull_comments_cached_as("test", &gh, Some(dir.path()), Some("o/r"), 7).is_err());
    assert_eq!(log_lines(&log).len(), 3, "page one, then the failed page two");
    std::fs::remove_file(&fail2).unwrap();

    let whole = pull_comments_cached_as("test", &gh, Some(dir.path()), Some("o/r"), 7).unwrap();
    assert_eq!(whole.len(), PER_PAGE + 1);
    std::fs::write(&fail, "").unwrap();
    assert!(pull_comments_cached_as("test", &gh, Some(dir.path()), Some("o/r"), 7).is_err());
}

/// #15877: the per-PR entries the lane reads through are age-pruned and
/// named under their own prefix, like the mergeability and files entries.
#[cfg(unix)]
#[test]
fn a_comments_entry_stores_the_page_and_is_age_pruned() {
    use crate::forge_pull_listing::pull_comments_cached_as;
    let dir = tempfile::tempdir().unwrap();
    let store_dir = dir.path().join("store");
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&store_dir)
            .unwrap();
    }
    store::set_test_daemon_store_dir(Some(store_dir.clone()));
    let _guard = StoreGuard;
    let old = SystemTime::now() - PULL_ENTRY_MAX_AGE - Duration::from_secs(60);
    let stale = store_dir.join("comments-00000000deadbeef.json");
    std::fs::write(&stale, r#"{"etag":"W/\"x\"","body":"[]"}"#).unwrap();
    let f = std::fs::File::options().write(true).open(&stale).unwrap();
    f.set_modified(old).unwrap();

    let (gh, _) = write_comments_gh(dir.path(), 2, "[]");
    let rows = pull_comments_cached_as("test", &gh, Some(dir.path()), Some("o/r"), 7).unwrap();
    assert_eq!(rows.len(), 2);
    assert!(!stale.exists(), "a comments- entry past the max age is pruned");
    let written: Vec<_> = std::fs::read_dir(&store_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();
    assert_eq!(written.len(), 1, "{written:?}");
    assert!(written[0]
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("comments-"));
    assert_eq!(
        store::read_disk_entry(&written[0]).unwrap().body.trim_end(),
        r#"[{"id":0,"body":"comment 0"},{"id":1,"body":"comment 1"}]"#,
        "the page as served: trust is the caller's to judge on every read"
    );
}

#[cfg(unix)]
#[test]
fn the_by_head_lookup_keeps_only_open_rows_on_that_exact_branch() {
    let dir = tempfile::tempdir().unwrap();
    // GitHub ignores a `head` it cannot resolve and lists every open PR.
    let rows = r#"[{"number":1,"state":"open","head":{"ref":"main"}},
{"number":2,"state":"open","head":{"ref":"feature/issue-5"}},
{"number":3,"state":"closed","head":{"ref":"feature/issue-5"}},
{"number":4,"state":"open","head":{"ref":"feature/issue-50"}}]"#
        .replace('\n', "");
    let (gh, log) = write_files_gh(dir.path(), 0, &rows);
    let prs = open_pulls_for_head_as("test", &gh, Some(dir.path()), Some("o/r"), "feature/issue-5");
    assert_eq!(prs.unwrap(), vec![2]);
    let lines = log_lines(&log);
    assert!(
        lines[0].contains("repos/o/r/pulls?head=o:feature/issue-5&state=open&per_page=100"),
        "{lines:?}"
    );
    assert!(!lines[0].contains("If-None-Match"), "{lines:?}");

    let (gh, _) = write_files_gh(dir.path(), 0, "[]");
    let none = open_pulls_for_head_as("test", &gh, Some(dir.path()), Some("o/r"), "feature/x");
    assert_eq!(none.unwrap(), Vec::<u32>::new(), "a definitive empty answer");
}

#[cfg(unix)]
#[test]
fn a_failed_by_head_lookup_is_an_error_never_an_empty_answer() {
    let dir = tempfile::tempdir().unwrap();
    let (gh, _) = write_fake_gh(dir.path(), 0); // falls to its HTTP 502 arm
    let err = open_pulls_for_head_as("test", &gh, Some(dir.path()), Some("o/r"), "feature/x");
    assert!(err.unwrap_err().to_string().contains("HTTP 502"));
}

// Listing edges (#10382): dedupe, mid-walk skew, the 404 retry, legacy entries.
#[path = "forge_pull_listing_edges_tests.rs"]
mod edges;

/// #12394: the step tick's open-PR listing is a Gate read, and a Gate read is
/// shed like any other when every reader is out of budget: no request goes to
/// the writer, and the step gather answers from its last good listing.
#[cfg(unix)]
#[test]
fn the_open_pr_listing_is_shed_not_sent_to_the_writer_when_readers_are_out_of_budget() {
    use crate::forge_identity::{ExhaustCause, RouteDecision};
    let dir = tempfile::tempdir().unwrap();
    let (gh, log) = write_fake_gh(dir.path(), 2);
    let _route = store::install_test_route(|_| RouteDecision::Exhausted {
        until: SystemTime::now() + Duration::from_secs(1800),
        cause: ExhaustCause::Budget,
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let _scope = crate::gh_invocation::read_deadline::enter(deadline);
    let repo = format!("acme/pulls-budget-{}", std::process::id());
    let pulls = list_open_pulls_cached_as("test", &gh, Some(dir.path()), Some(&repo), 3);
    assert!(pulls.is_err(), "a shed listing is no listing");
    assert!(log_lines(&log).is_empty(), "the writer was not asked");
}

/// Whether a conditional read's error is the router's shed
/// ([`store::ReadShed`]): nothing was sent, and the read has no answer.
fn is_shed<T>(r: Result<T>) -> bool {
    r.is_err_and(|e| e.downcast_ref::<store::ReadShed>().is_some())
}

/// Every reader out of budget: what the router answers a read it sheds
/// before any request (W4-C's headroom reserve, or a live rate limit).
fn out_of_budget() -> crate::forge_identity::RouteDecision {
    use crate::forge_identity::{ExhaustCause, RouteDecision};
    RouteDecision::Exhausted {
        until: SystemTime::now() + Duration::from_secs(1800),
        cause: ExhaustCause::Budget,
    }
}

/// #12315: `pull_state_cached_as` and `pull_files_cached_as` are the write
/// gates of the claim-reconciliation passes (every decision re-reads the PR
/// it acts on through them), so every default entry point here must stay
/// [`ReadClass::Gate`]: it takes any usable reader, whatever its projected
/// budget, and the headroom reserve never sheds it. Proven on the route
/// (#15928) rather than by reading the source: with the router recording,
/// each default entry point asks for a `Gate` route, and only an explicit
/// `_deferrable` entry point carries another class — exactly the one its
/// caller passed.
#[test]
fn the_per_pr_write_gate_reads_are_gate_class() {
    use crate::forge_identity::{ReadClass, RouteRequest};
    use std::cell::RefCell;
    use std::rc::Rc;
    let site = store::ConditionalRead::new("test", ops::PR_VIEW_STATE);
    assert_eq!(site.class, ReadClass::Gate, "the conditional-read default must stay Gate");
    assert_eq!(site.deferrable(ReadClass::Hygiene).class, ReadClass::Hygiene);

    let dir = tempfile::tempdir().unwrap();
    let (gh, log) = write_fake_gh(dir.path(), 0);
    let seen: Rc<RefCell<Vec<(String, ReadClass)>>> = Rc::new(RefCell::new(Vec::new()));
    let recorder = seen.clone();
    let _route = store::install_test_route(move |req: &RouteRequest<'_>| {
        recorder
            .borrow_mut()
            .push((req.affinity_key.unwrap_or_default().to_string(), req.class));
        out_of_budget()
    });
    let cwd = Some(dir.path());
    let repo = format!("acme/pull-gates-{}", std::process::id());

    // The default entry points: each is shed when every reader is out of
    // budget (#12394, like any read), and each asked for a `Gate` route.
    assert!(is_shed(pull_state_cached_as("test", &gh, cwd, Some(&repo), 42)));
    assert!(is_shed(pull_files_cached_as("test", &gh, cwd, Some(&repo), 42)));
    assert!(is_shed(list_open_pulls_cached_as("test", &gh, cwd, Some(&repo), 1)));
    assert!(is_shed(pull_file_records_cached_as("test", &gh, cwd, Some(&repo), 42)));
    assert!(is_shed(pull_comments_cached_as("test", &gh, cwd, Some(&repo), 42)));
    let recorded = seen.borrow();
    assert_eq!(recorded.len(), 5, "one route per read: {recorded:?}");
    assert!(
        recorded.iter().all(|(_, class)| *class == ReadClass::Gate),
        "a default entry point asked for another class: {recorded:?}"
    );
    drop(recorded);

    // Only an explicit deferrable entry point carries another class, and it
    // carries exactly the one its caller passed.
    for class in [
        ReadClass::Hygiene,
        ReadClass::Observability,
        ReadClass::Gate,
    ] {
        seen.borrow_mut().clear();
        assert!(is_shed(list_open_pulls_cached_deferrable(
            "test",
            &gh,
            cwd,
            Some(&repo),
            1,
            class
        )));
        assert!(is_shed(pull_file_records_cached_deferrable(
            "test",
            &gh,
            cwd,
            Some(&repo),
            42,
            class
        )));
        assert!(is_shed(pull_comments_cached_deferrable(
            "test",
            &gh,
            cwd,
            Some(&repo),
            42,
            class
        )));
        let recorded = seen.borrow();
        assert_eq!(recorded.len(), 3, "{class:?}: {recorded:?}");
        assert!(recorded.iter().all(|(_, asked)| *asked == class), "{class:?}: {recorded:?}");
    }
    assert!(log_lines(&log).is_empty(), "a shed sends no request");
}

/// #15928: a shed deferrable read is an error even when the cache is warm —
/// a background caller's pass fails closed (nothing selected, nothing
/// settled) instead of answering from the last `200` — and the same read is
/// served again, as a `304`, once a reader has headroom.
#[cfg(unix)]
#[test]
fn a_shed_hygiene_read_is_an_error_even_with_a_warm_cache() {
    use crate::forge_identity::ReadClass;
    let dir = tempfile::tempdir().unwrap();
    let (gh, log) = write_fake_gh(dir.path(), 2);
    let repo = format!("acme/pulls-hygiene-{}", std::process::id());
    let listing = || {
        list_open_pulls_cached_deferrable(
            "test",
            &gh,
            Some(dir.path()),
            Some(&repo),
            3,
            ReadClass::Hygiene,
        )
    };
    let warm = listing().unwrap();
    assert_eq!(warm.len(), 2);
    let sent = log_lines(&log).len();

    let route = store::install_test_route(|_| out_of_budget());
    assert!(is_shed(listing()), "a warm cache does not answer a shed read");
    assert_eq!(log_lines(&log).len(), sent, "nothing was sent");
    drop(route);

    assert_eq!(
        listing().unwrap(),
        warm,
        "served again, from the ETag, once a reader has headroom"
    );
    let lines = log_lines(&log);
    assert!(lines[sent].contains(r#"If-None-Match: W/"p1""#), "{lines:?}");
}
