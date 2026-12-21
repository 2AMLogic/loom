//! Tests for `loom-daemon lease co-occupancy` (rjwalters/kicad-tools#5783).
//!
//! The decision (`decide` / `live_pairs`) is pure and exercised directly; the
//! forge read (`read_rows`) is driven against FAKE `gh` scripts so the
//! fail-open paths — a failing read, a hung read — are observed end to end.

use super::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::Instant;
use tempfile::TempDir;

use crate::comment_trust::TrustPolicy;
use crate::forge_check_claim::parse_lease_rows;
use crate::forge_identity::{FleetLogins, Roster};
use serde_json::Value;

const ISSUE: u64 = 5781;

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-09-28T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn ttl() -> chrono::Duration {
    chrono::Duration::minutes(15)
}

fn lease(host: &str, sweep: &str, age_min: i64) -> LeaseRow {
    LeaseRow {
        updated_at: now() - chrono::Duration::minutes(age_min),
        body: format!("<!-- loom:lease host={host} sweep={sweep} -->\nprose"),
    }
}

fn yield_rec(host: &str, sweep: &str, age_min: i64) -> LeaseRow {
    LeaseRow {
        updated_at: now() - chrono::Duration::minutes(age_min),
        body: format!(
            "<!-- loom:lease-yield host={host} sweep={sweep} earliest_host=h0 \
             earliest_sweep=s0 -->\nprose"
        ),
    }
}

fn run(rows: Option<&[LeaseRow]>, allow: bool, json: bool) -> Verdict {
    decide(ISSUE, rows, now(), ttl(), allow, json)
}

#[test]
fn no_lease_comments_proceeds_silently() {
    let v = run(Some(&[]), false, false);
    assert_eq!(v.exit_code, 0);
    assert!(v.stderr.is_empty() && v.stdout.is_none());
}

#[test]
fn exactly_one_fresh_lease_proceeds() {
    let v = run(Some(&[lease("h1", "sweep-a", 1)]), false, false);
    assert_eq!(v.exit_code, 0, "a single sweep resuming its own worktree is legitimate");
}

#[test]
fn the_same_pair_renewed_twice_is_one_live_lease_not_two() {
    let rows = [lease("h1", "sweep-a", 1), lease("h1", "sweep-a", 3)];
    assert_eq!(run(Some(&rows), false, false).exit_code, 0);
}

#[test]
fn two_distinct_fresh_leases_refuse_and_name_each_pair() {
    // The kicad-tools#5781 signature: two same-host sweeps, both fresh.
    let rows = [lease("h1", "sweep-a", 2), lease("h1", "sweep-b", 1)];
    let v = run(Some(&rows), false, false);
    assert_eq!(v.exit_code, 1);
    let err = v.stderr.join("\n");
    assert!(err.contains("simultaneously FRESH"), "{err}");
    assert!(err.contains("host=h1 sweep=sweep-a"), "{err}");
    assert!(err.contains("host=h1 sweep=sweep-b"), "{err}");
    assert!(err.contains(OVERRIDE_ENV), "the refusal must name its override: {err}");
    assert!(v.stdout.is_none());
}

#[test]
fn two_fresh_leases_on_different_hosts_also_refuse() {
    let rows = [lease("h1", "sweep-a", 2), lease("h2", "sweep-b", 1)];
    assert_eq!(run(Some(&rows), false, false).exit_code, 1);
}

#[test]
fn one_fresh_and_one_stale_lease_proceeds() {
    let rows = [lease("h1", "sweep-a", 1), lease("h1", "sweep-old", 16)];
    assert_eq!(run(Some(&rows), false, false).exit_code, 0);
}

#[test]
fn a_lease_exactly_at_the_ttl_is_still_fresh() {
    // Matches sweep-lease-publish.sh's `c_age_seconds <= ttl_seconds`.
    let rows = [lease("h1", "sweep-a", 1), lease("h1", "sweep-b", 15)];
    assert_eq!(run(Some(&rows), false, false).exit_code, 1);
}

#[test]
fn a_yielded_lease_is_not_live() {
    let rows = [
        lease("h1", "sweep-a", 2),
        lease("h2", "sweep-b", 1),
        yield_rec("h2", "sweep-b", 0),
    ];
    assert_eq!(run(Some(&rows), false, false).exit_code, 0);
}

#[test]
fn a_yield_by_a_different_pair_does_not_excuse_a_live_lease() {
    let rows = [
        lease("h1", "sweep-a", 2),
        lease("h2", "sweep-b", 1),
        yield_rec("h2", "sweep-other", 0),
    ];
    assert_eq!(run(Some(&rows), false, false).exit_code, 1);
}

#[test]
fn a_failed_read_fails_open() {
    let v = run(None, false, false);
    assert_eq!(v.exit_code, 0);
    assert!(v.stderr.is_empty());
}

#[test]
fn the_override_downgrades_the_refusal_to_a_warning() {
    let rows = [lease("h1", "sweep-a", 2), lease("h1", "sweep-b", 1)];
    let v = run(Some(&rows), true, false);
    assert_eq!(v.exit_code, 0);
    assert!(v.stderr.join("\n").contains("proceeding despite"));
}

#[test]
fn json_mode_puts_the_failure_document_on_stdout() {
    let rows = [lease("h1", "sweep-a", 2), lease("h1", "sweep-b", 1)];
    let v = run(Some(&rows), false, true);
    assert_eq!(v.exit_code, 1);
    let doc: serde_json::Value = serde_json::from_str(v.stdout.as_deref().unwrap()).unwrap();
    assert_eq!(doc["success"], false);
    assert!(doc["error"].as_str().unwrap().contains(OVERRIDE_ENV));
}

#[test]
fn parse_rows_drops_malformed_lines_and_keeps_the_rest() {
    let ndjson = "{\"updated_at\":\"2026-09-28T11:59:00Z\",\"body\":\"<!-- loom:lease host=h sweep=s -->\"}\n\
                  not json\n\
                  {\"updated_at\":\"garbage\",\"body\":\"x\"}\n\
                  {\"body\":\"no timestamp\"}\n";
    let rows = parse_lease_rows(ndjson);
    assert_eq!(rows.len(), 1);
    assert!(rows[0].body.starts_with("<!-- loom:lease host=h"));
}

#[test]
fn yield_marker_parsing_takes_only_the_sweep_token() {
    assert_eq!(
        parse_yield_marker_line(
            "<!-- loom:lease-yield host=h sweep=s earliest_host=h2 earliest_sweep=s2 -->\nx"
        ),
        Some(("h".into(), "s".into()))
    );
    assert_eq!(parse_yield_marker_line("<!-- loom:lease host=h sweep=s -->"), None);
}

fn fake_gh(dir: &Path, script: &str) -> PathBuf {
    let path = dir.join("gh");
    fs::write(&path, format!("#!/usr/bin/env bash\n{script}")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// A fake `gh` that serves the comment listing page by page, the way the
/// REST API does: `pages/<n>.json` is page `n`, and a page with no file is
/// empty. A `page-<n>-failed`, `page-<n>-malformed` or `page-<n>-hang`
/// marker file makes that page fail (exit 1), answer something that is not a
/// listing, or never answer. Every page number requested is appended to
/// `pages-read`.
fn paged_gh(dir: &Path, pages: &[Vec<Value>]) -> PathBuf {
    fs::create_dir_all(dir.join("pages")).unwrap();
    for (n, page) in pages.iter().enumerate() {
        fs::write(
            dir.join("pages").join(format!("{}.json", n + 1)),
            serde_json::to_string(page).unwrap(),
        )
        .unwrap();
    }
    fake_gh(
        dir,
        r#"
for a in "$@"; do case "$a" in *'comments?per_page='*) page="${a##*page=}" ;; esac; done
printf '%s\n' "$page" >> pages-read
[ ! -f "page-$page-failed" ] || { echo 'HTTP 502' >&2; exit 1; }
[ ! -f "page-$page-malformed" ] || { printf 'not a listing'; exit 0; }
[ ! -f "page-$page-hang" ] || exec sleep 30
if [ -f "pages/$page.json" ]; then cat "pages/$page.json"; else echo '[]'; fi
"#,
    )
}

fn read(dir: &Path, gh: &Path, timeout: Duration) -> Option<Vec<LeaseRow>> {
    read_rows(gh, dir, ISSUE, timeout, &policy())
}

fn pages_read(dir: &Path) -> Vec<usize> {
    fs::read_to_string(dir.join("pages-read"))
        .unwrap()
        .lines()
        .map(|l| l.parse().unwrap())
        .collect()
}

#[test]
fn read_rows_parses_a_successful_gh_read() {
    let dir = TempDir::new().unwrap();
    let gh = paged_gh(dir.path(), &[vec![lease_comment("h", "s", FLEET_APP)]]);
    let rows = read(dir.path(), &gh, Duration::from_secs(10)).unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0]
        .body
        .starts_with("<!-- loom:lease host=h sweep=s -->"));
    assert_eq!(pages_read(dir.path()), [1], "a short first page is the whole listing");
}

#[test]
fn read_rows_is_none_when_gh_fails() {
    let dir = TempDir::new().unwrap();
    let gh = paged_gh(dir.path(), &[ordinary(1)]);
    fs::write(dir.path().join("page-1-failed"), "").unwrap();
    assert!(read(dir.path(), &gh, Duration::from_secs(10)).is_none());
}

#[test]
fn read_rows_is_none_when_gh_is_missing() {
    let dir = TempDir::new().unwrap();
    let missing = dir.path().join("no-such-gh");
    assert!(read(dir.path(), &missing, Duration::from_secs(10)).is_none());
}

#[test]
fn read_rows_gives_up_at_its_deadline() {
    let dir = TempDir::new().unwrap();
    let gh = paged_gh(dir.path(), &[ordinary(1)]);
    fs::write(dir.path().join("page-1-hang"), "").unwrap();
    let start = Instant::now();
    assert!(read(dir.path(), &gh, Duration::from_millis(300)).is_none());
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "a hung read must not stall worktree.sh"
    );
}

// ---- #17520: the walk does not depend on `gh --paginate` or a Link header ----

#[test]
fn read_rows_reads_past_a_full_first_page_of_ordinary_comments() {
    // The 2AMLogic/sg13g2-lc-pll#97 shape: 100 ordinary comments, then the
    // lease record. A `--jq` projection of page 1 would be empty, which is
    // exactly what the old reader took for "no record on the issue".
    let dir = TempDir::new().unwrap();
    let gh = paged_gh(
        dir.path(),
        &[
            ordinary(PER_PAGE),
            vec![
                comment("a reply", FLEET_APP),
                lease_comment("h", "s", FLEET_APP),
            ],
        ],
    );
    let rows = read(dir.path(), &gh, Duration::from_secs(10)).unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0]
        .body
        .starts_with("<!-- loom:lease host=h sweep=s -->"));
    assert_eq!(pages_read(dir.path()), [1, 2]);
}

#[test]
fn read_rows_reads_a_listing_that_is_an_exact_multiple_to_its_empty_page() {
    let dir = TempDir::new().unwrap();
    let mut last = ordinary(PER_PAGE - 1);
    last.push(lease_comment("h", "s", FLEET_APP));
    let gh = paged_gh(dir.path(), &[ordinary(PER_PAGE), last]);
    let rows = read(dir.path(), &gh, Duration::from_secs(10)).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        pages_read(dir.path()),
        [1, 2, 3],
        "a full last page needs the empty one after it"
    );
}

#[test]
fn read_rows_keeps_records_and_yields_from_different_pages() {
    let dir = TempDir::new().unwrap();
    let mut first = ordinary(PER_PAGE - 1);
    first.push(lease_comment("h1", "sweep-a", FLEET_APP));
    let gh = paged_gh(
        dir.path(),
        &[
            first,
            vec![
                lease_comment("h2", "sweep-b", FLEET_APP),
                yield_comment("h2", "sweep-b", FLEET_APP),
            ],
        ],
    );
    let rows = read(dir.path(), &gh, Duration::from_secs(10)).unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(live_pairs(&rows, Utc::now(), chrono::Duration::days(3650)).len(), 1);
}

#[test]
fn read_rows_is_none_when_a_required_page_fails() {
    // Page 1 is full and already holds the lease: that partial read must
    // never come back as the whole listing.
    for failure in ["failed", "malformed", "hang"] {
        let dir = TempDir::new().unwrap();
        let mut first = ordinary(PER_PAGE - 1);
        first.push(lease_comment("h", "s", FLEET_APP));
        let gh = paged_gh(dir.path(), &[first, ordinary(2)]);
        fs::write(dir.path().join(format!("page-2-{failure}")), "").unwrap();
        let start = Instant::now();
        assert!(
            read(dir.path(), &gh, Duration::from_millis(1500)).is_none(),
            "a {failure} required page is a failed read"
        );
        assert!(start.elapsed() < Duration::from_secs(10), "the walk stays bounded: {failure}");
        assert_eq!(pages_read(dir.path()), [1, 2], "{failure}");
    }
}

#[test]
fn read_rows_is_none_when_a_page_is_not_a_listing_of_comments() {
    for body in [
        "[1, 2]",
        r#"{"message": "Moved Permanently"}"#,
        "null",
        "not a listing",
    ] {
        let dir = TempDir::new().unwrap();
        let gh = paged_gh(dir.path(), &[]);
        fs::write(dir.path().join("pages/1.json"), body).unwrap();
        assert!(read(dir.path(), &gh, Duration::from_secs(10)).is_none(), "{body}");
    }
}

#[test]
fn read_rows_is_none_when_every_page_is_full() {
    let dir = TempDir::new().unwrap();
    let mut last = ordinary(PER_PAGE - 1);
    last.push(lease_comment("h", "s", FLEET_APP));
    let mut pages: Vec<Vec<Value>> = vec![ordinary(PER_PAGE); MAX_COMMENT_PAGES - 1];
    pages.push(last);
    let gh = paged_gh(dir.path(), &pages);
    let rows = read(dir.path(), &gh, Duration::from_secs(30));
    assert!(
        rows.is_none(),
        "a listing that fills the page budget is incomplete, not a listing: {rows:?}"
    );
    assert_eq!(pages_read(dir.path()).len(), MAX_COMMENT_PAGES);
}

#[test]
fn the_forge_read_asks_for_each_page_by_number() {
    let dir = TempDir::new().unwrap();
    let args = dir.path().join("args");
    let gh = fake_gh(dir.path(), &format!("printf '%s\\n' \"$@\" > '{}'\n", args.display()));
    read(dir.path(), &gh, Duration::from_secs(10));
    let recorded = fs::read_to_string(&args).unwrap();
    let endpoint =
        format!("repos/{{owner}}/{{repo}}/issues/{ISSUE}/comments?per_page={PER_PAGE}&page=1");
    assert_eq!(
        recorded.lines().collect::<Vec<_>>(),
        vec!["api", endpoint.as_str()],
        "completeness is this reader's to judge, never a Link header's"
    );
}

// ---- #9631: only trusted authors' lease / lease-yield records count ----

/// The rules for an unconfigured host: the default fleet App family, no self
/// login, no allowlist (what `TrustPolicy::for_root` resolves to with an
/// empty roster).
fn policy() -> TrustPolicy {
    TrustPolicy::new(FleetLogins::of(&Roster::default()), None, Vec::new())
}

/// This fleet's default App (trusted on every host).
const FLEET_APP: &str =
    r#""user":{"login":"loom-fleet-dispatch[bot]","type":"Bot"},"author_association":"NONE""#;
/// A repo owner (trusted by association).
const OWNER: &str = r#""user":{"login":"rjwalters","type":"User"},"author_association":"OWNER""#;
/// An outsider with no write access.
const OUTSIDER: &str = r#""user":{"login":"mallory","type":"User"},"author_association":"NONE""#;
/// A look-alike App that is not this fleet's.
const FOREIGN_APP: &str =
    r#""user":{"login":"loom-fleet-dispatch-evil[bot]","type":"Bot"},"author_association":"NONE""#;
/// No author fields at all (e.g. a deleted account's `user: null`).
const NO_AUTHOR: &str = r#""user":null"#;

/// One comment as a REST listing page carries it: its `body`, the fixed
/// `updated_at`, and the author fields the trust filter reads.
fn comment(body: &str, author: &str) -> Value {
    let body = serde_json::to_string(body).unwrap();
    serde_json::from_str(&format!(
        r#"{{"id": 1, "updated_at": "2026-09-28T11:59:00Z", "body": {body}, {author}}}"#
    ))
    .unwrap()
}

/// `n` ordinary comments by the fleet's App: none is a record, so a page of
/// them projects to nothing while still counting toward a full page.
fn ordinary(n: usize) -> Vec<Value> {
    (0..n)
        .map(|i| comment(&format!("comment {i}"), FLEET_APP))
        .collect()
}

fn lease_comment(host: &str, sweep: &str, author: &str) -> Value {
    comment(&format!("<!-- loom:lease host={host} sweep={sweep} -->\nprose"), author)
}

fn yield_comment(host: &str, sweep: &str, author: &str) -> Value {
    comment(
        &format!(
            "<!-- loom:lease-yield host={host} sweep={sweep} earliest_host=h0 \
             earliest_sweep=s0 -->\nprose"
        ),
        author,
    )
}

/// `read_rows` over a fake `gh` that serves `pages`, then the verdict.
fn verdict_for(pages: &[Vec<Value>]) -> Verdict {
    let dir = TempDir::new().unwrap();
    let gh = paged_gh(dir.path(), pages);
    let rows = read(dir.path(), &gh, Duration::from_secs(10));
    assert!(rows.is_some(), "a successful read is evidence, not a failure");
    decide(ISSUE, rows.as_deref(), Utc::now(), chrono::Duration::days(3650), false, false)
}

#[test]
fn trusted_fleet_app_and_owner_leases_are_honoured() {
    let v = verdict_for(&[vec![
        lease_comment("h1", "sweep-a", FLEET_APP),
        lease_comment("h2", "sweep-b", OWNER),
    ]]);
    assert_eq!(v.exit_code, 1, "two trusted fresh leases are a real co-occupancy");
}

#[test]
fn spoofed_leases_from_an_outsider_cannot_force_a_refusal() {
    let v = verdict_for(&[vec![
        lease_comment("h1", "sweep-a", FLEET_APP),
        lease_comment("evil", "spoof-1", OUTSIDER),
        lease_comment("evil", "spoof-2", OUTSIDER),
    ]]);
    assert_eq!(v.exit_code, 0, "an outsider's lease is prose: {:?}", v.stderr);
}

#[test]
fn a_look_alike_foreign_app_lease_is_ignored() {
    let v = verdict_for(&[vec![
        lease_comment("h1", "sweep-a", FLEET_APP),
        lease_comment("h9", "sweep-z", FOREIGN_APP),
    ]]);
    assert_eq!(v.exit_code, 0, "{:?}", v.stderr);
}

#[test]
fn a_lease_with_no_author_is_untrusted() {
    let v = verdict_for(&[vec![
        lease_comment("h1", "sweep-a", FLEET_APP),
        lease_comment("h2", "sweep-b", NO_AUTHOR),
        // Pre-#9631 shape: no author fields at all.
        serde_json::json!({
            "updated_at": "2026-09-28T11:59:00Z",
            "body": "<!-- loom:lease host=h3 sweep=sweep-c -->",
        }),
    ]]);
    assert_eq!(v.exit_code, 0, "{:?}", v.stderr);
}

#[test]
fn a_spoofed_yield_cannot_excuse_a_real_live_lease() {
    let v = verdict_for(&[vec![
        lease_comment("h1", "sweep-a", FLEET_APP),
        lease_comment("h2", "sweep-b", FLEET_APP),
        yield_comment("h2", "sweep-b", OUTSIDER),
    ]]);
    assert_eq!(v.exit_code, 1, "an outsider cannot stand a real claimant down");
}

#[test]
fn a_trusted_yield_still_excuses_its_own_lease() {
    let v = verdict_for(&[vec![
        lease_comment("h1", "sweep-a", FLEET_APP),
        lease_comment("h2", "sweep-b", FLEET_APP),
        yield_comment("h2", "sweep-b", FLEET_APP),
    ]]);
    assert_eq!(v.exit_code, 0, "{:?}", v.stderr);
}

#[test]
fn every_row_untrusted_is_an_empty_read_not_a_failed_one() {
    let dir = TempDir::new().unwrap();
    let gh = paged_gh(dir.path(), &[vec![lease_comment("evil", "s", OUTSIDER)]]);
    assert_eq!(read(dir.path(), &gh, Duration::from_secs(10)), Some(Vec::new()));
}
