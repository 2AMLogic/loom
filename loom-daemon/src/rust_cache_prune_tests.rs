//! Regression gate for the Rust cache prune (`.github/workflows/rust-cache-prune.yml`, #16319).
//!
//! The prune deletes GitHub Actions caches, so its selection — keep the newest
//! `v0-rust-<job>-…` entry of each job prefix, delete every older one — is
//! proven against data rather than by reading the `jq`. Every test runs the
//! exact program the workflow ships (read from its `env:` block, never a copy)
//! over a captured `actions/caches` listing or a synthetic edge case from the
//! issue's test plan, and recomputes the expected verdicts independently here.
//! The report step gets the same treatment (#16743): its own `run:` script runs
//! over a listing and the deletions that succeeded, with `gh` stubbed.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::merge_group_ci::yaml::{self, Node};

const WORKFLOW: &str = ".github/workflows/rust-cache-prune.yml";
const JOB: &str = "prune";
const REPORT_STEP: &str = "Report cache size against the cap";
const LIVE_LISTING: &str =
    include_str!("fixtures/rust_cache_prune/actions-caches-2026-12-01.ndjson");

/// What `actions/cache/usage` answered the deleting run of #16341, 200 ms
/// after its last DELETE: the figures from before the prune (#16743).
const PRE_PRUNE_USAGE: &str =
    r#"{"active_caches_count":31,"active_caches_size_in_bytes":10760540306}"#;

/// The `Prune plan` group of run 47197438670, the run #16341 verified, one row
/// per line as its log prints them (`<verdict> <id> <size_in_bytes> <key>`):
/// 9 `keep` rows totaling 3,307,156,889 bytes, 23 `delete` rows totaling
/// 7,420,685,223.
const INCIDENT_PLAN: &str = "\
delete\t11424482587\t242965529\tv0-rust-aarch64-apple-darwin-macos-15-build-daemon-Darwin-arm64-99a0f646-1af57426
keep\t11494418351\t246532354\tv0-rust-aarch64-apple-darwin-macos-15-build-daemon-Darwin-arm64-99a0f646-4a910007
delete\t11348577952\t242926991\tv0-rust-aarch64-apple-darwin-macos-15-build-daemon-Darwin-arm64-99a0f646-620de66f
delete\t11424172049\t257900711\tv0-rust-aarch64-unknown-linux-gnu-ubuntu-22.04-build-daemon-Linux-x64-43f10ad8-1af57426
keep\t11494109657\t314157455\tv0-rust-aarch64-unknown-linux-gnu-ubuntu-22.04-build-daemon-Linux-x64-43f10ad8-4a910007
delete\t11348243064\t257907026\tv0-rust-aarch64-unknown-linux-gnu-ubuntu-22.04-build-daemon-Linux-x64-43f10ad8-620de66f
delete\t11419835678\t522091035\tv0-rust-backend-lint-and-check-Linux-x64-ec910755-1af57426
keep\t11493540314\t631880991\tv0-rust-backend-lint-and-check-Linux-x64-ec910755-4a910007
delete\t11336515825\t522093764\tv0-rust-backend-lint-and-check-Linux-x64-ec910755-620de66f
delete\t11491019292\t522068421\tv0-rust-backend-lint-and-check-Linux-x64-ec910755-d4b82b81
delete\t11419973692\t428926881\tv0-rust-backend-tests-Linux-x64-ec910755-1af57426
keep\t11493720088\t488378411\tv0-rust-backend-tests-Linux-x64-ec910755-4a910007
delete\t11336693608\t428941478\tv0-rust-backend-tests-Linux-x64-ec910755-620de66f
delete\t11491263740\t428933878\tv0-rust-backend-tests-Linux-x64-ec910755-d4b82b81
delete\t11419744255\t344045383\tv0-rust-build-daemon-Linux-x64-ec910755-1af57426
keep\t11493413553\t405444814\tv0-rust-build-daemon-Linux-x64-ec910755-4a910007
delete\t11490923551\t345493521\tv0-rust-build-daemon-Linux-x64-ec910755-d4b82b81
delete\t11419777264\t194401318\tv0-rust-macos-check-Darwin-arm64-f4c2d40e-1af57426
keep\t11493418424\t196350487\tv0-rust-macos-check-Darwin-arm64-f4c2d40e-4a910007
delete\t11336398796\t194413511\tv0-rust-macos-check-Darwin-arm64-f4c2d40e-620de66f
delete\t11490952877\t194842466\tv0-rust-macos-check-Darwin-arm64-f4c2d40e-d4b82b81
delete\t11419949689\t291440307\tv0-rust-otlp-collector-Linux-x64-ec910755-1af57426
keep\t11493550753\t347245157\tv0-rust-otlp-collector-Linux-x64-ec910755-4a910007
delete\t11336646526\t291431639\tv0-rust-otlp-collector-Linux-x64-ec910755-620de66f
delete\t11491105426\t291427957\tv0-rust-otlp-collector-Linux-x64-ec910755-d4b82b81
delete\t11419866960\t289323880\tv0-rust-release-build-Linux-x64-ec910755-1af57426
keep\t11493485216\t347037547\tv0-rust-release-build-Linux-x64-ec910755-4a910007
delete\t11336634905\t289319752\tv0-rust-release-build-Linux-x64-ec910755-620de66f
delete\t11491112505\t290901676\tv0-rust-release-build-Linux-x64-ec910755-d4b82b81
delete\t11424405002\t274416300\tv0-rust-x86_64-unknown-linux-gnu-ubuntu-22.04-build-daemon-Linux-x64-43f10ad8-1af57426
keep\t11494346766\t330129673\tv0-rust-x86_64-unknown-linux-gnu-ubuntu-22.04-build-daemon-Linux-x64-43f10ad8-4a910007
delete\t11348484820\t274471799\tv0-rust-x86_64-unknown-linux-gnu-ubuntu-22.04-build-daemon-Linux-x64-43f10ad8-620de66f
";

/// The one cache of that listing the prune never plans: the binfmt image.
const BINFMT: (u64, u64, &str) =
    (11348851558, 32_698_194, "docker.io--tonistiigi--binfmt-latest-linux-x64");

/// One plan row: `(verdict, cache id, cache key)`.
type Row = (String, u64, String);

#[derive(Debug)]
struct Cache {
    id: u64,
    key: String,
    created_at: String,
    git_ref: String,
    size: u64,
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

fn jq_missing() -> bool {
    if Command::new("jq").arg("--version").output().is_err() {
        eprintln!("skipping: jq is not installed");
        return true;
    }
    false
}

fn workflow() -> Node {
    let src = std::fs::read_to_string(repo_root().join(WORKFLOW)).unwrap();
    yaml::parse(&src).unwrap_or_else(|e| panic!("{WORKFLOW} did not parse: {e}"))
}

fn at<'a>(node: &'a Node, path: &[&str]) -> &'a Node {
    path.iter().fold(node, |n, key| {
        n.get(key)
            .unwrap_or_else(|| panic!("{}: missing {}", WORKFLOW, path.join(".")))
    })
}

fn job_env(name: &str) -> String {
    at(&workflow(), &["jobs", JOB, "env", name])
        .as_str()
        .unwrap_or_else(|| panic!("jobs.{JOB}.env.{name} is not a scalar"))
        .to_string()
}

/// A job-level `env:` program, or an empty string when the workflow has none
/// by that name: the report step must then fail its own test on behaviour.
fn job_env_or_empty(name: &str) -> String {
    at(&workflow(), &["jobs", JOB, "env"])
        .get(name)
        .and_then(Node::as_str)
        .unwrap_or("")
        .to_string()
}

/// The step named `name`.
fn step_node(name: &str) -> Node {
    at(&workflow(), &["jobs", JOB, "steps"])
        .items()
        .iter()
        .find(|step| step.get("name").and_then(Node::as_str) == Some(name))
        .cloned()
        .unwrap_or_else(|| panic!("{WORKFLOW}: jobs.{JOB}.steps has no `{name}` step"))
}

/// The `run:` script of the step named `name`.
fn step_run(name: &str) -> String {
    step_node(name)
        .get("run")
        .and_then(Node::as_str)
        .unwrap_or_else(|| panic!("{WORKFLOW}: the `{name}` step has no `run`"))
        .to_string()
}

/// The plan rows `jq` emits for `ndjson`, in output order.
fn plan(ndjson: &str) -> Vec<Row> {
    let dir = tempfile::tempdir().unwrap();
    let listing = dir.path().join("caches.ndjson");
    std::fs::write(&listing, ndjson).unwrap();
    let out = Command::new("jq")
        .args([
            "-rs",
            "--arg",
            "re",
            &job_env("RUST_KEY_RE"),
            &job_env("PLAN_JQ"),
        ])
        .arg(&listing)
        .output()
        .expect("running jq");
    assert!(out.status.success(), "jq failed:\n{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8(out.stdout).unwrap();
    text.lines()
        .map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            assert_eq!(fields.len(), 4, "plan row is not 4 TSV fields: {line:?}");
            (fields[0].to_string(), fields[1].parse().unwrap(), fields[3].to_string())
        })
        .collect()
}

fn caches(ndjson: &str) -> Vec<Cache> {
    ndjson
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            Cache {
                id: v["id"].as_u64().unwrap(),
                key: v["key"].as_str().unwrap().to_string(),
                created_at: v["created_at"].as_str().unwrap().to_string(),
                git_ref: v["ref"].as_str().unwrap().to_string(),
                size: v["size_in_bytes"].as_u64().unwrap(),
            }
        })
        .collect()
}

/// The job prefix of a rust-cache key, derived without the workflow's regex:
/// a key is `v0-rust-<job>-<Os>-<arch>-<env hash>-<lock hash>`, so the job is
/// everything between `v0-rust-` and those four trailing segments, and both
/// hashes are hexadecimal.
fn job_prefix(key: &str) -> Option<String> {
    let rest = key.strip_prefix("v0-rust-")?;
    let segments: Vec<&str> = rest.split('-').collect();
    if segments.len() <= 4
        || !segments[segments.len() - 2..]
            .iter()
            .all(|s| s.chars().all(|c| c.is_ascii_hexdigit()) && !s.is_empty())
    {
        return None;
    }
    Some(format!("v0-rust-{}-", segments[..segments.len() - 4].join("-")))
}

/// The expected plan, sorted by key: per job prefix the entry with the
/// greatest `(created_at, id)` is kept and every other entry is deleted.
fn expected(ndjson: &str) -> Vec<Row> {
    let mut by_prefix: BTreeMap<String, Vec<Cache>> = BTreeMap::new();
    for cache in caches(ndjson) {
        if cache.git_ref != "refs/heads/main" {
            continue;
        }
        if let Some(prefix) = job_prefix(&cache.key) {
            by_prefix.entry(prefix).or_default().push(cache);
        }
    }
    let mut rows = Vec::new();
    for group in by_prefix.into_values() {
        let newest_id = group
            .iter()
            .max_by(|a, b| (&a.created_at, a.id).cmp(&(&b.created_at, b.id)))
            .unwrap()
            .id;
        for cache in group {
            let verdict = if cache.id == newest_id {
                "keep"
            } else {
                "delete"
            };
            rows.push((verdict.to_string(), cache.id, cache.key));
        }
    }
    rows.sort_by(|a, b| a.2.cmp(&b.2));
    rows
}

fn assert_plan_matches(ndjson: &str) -> Vec<Row> {
    let mut actual = plan(ndjson);
    actual.sort_by(|a, b| a.2.cmp(&b.2));
    assert_eq!(actual, expected(ndjson), "plan disagrees with the expectation");
    actual
}

fn verdict_of(rows: &[Row], id: u64) -> &str {
    &rows
        .iter()
        .find(|row| row.1 == id)
        .unwrap_or_else(|| panic!("cache {id} is not in the plan"))
        .0
}

fn cache(id: u64, key: &str, created_at: &str) -> String {
    cache_bytes(id, key, created_at, 1)
}

/// A main-branch entry of `size` bytes: the `actions/caches` fields the
/// workflow reads.
fn cache_bytes(id: u64, key: &str, created_at: &str, size: u64) -> String {
    format!(
        r#"{{"id":{id},"key":"{key}","created_at":"{created_at}","size_in_bytes":{size},"ref":"refs/heads/main","last_accessed_at":"{created_at}","version":"v"}}"#
    )
}

fn cache_on(id: u64, key: &str, created_at: &str, git_ref: &str) -> String {
    cache(id, key, created_at).replace("refs/heads/main", git_ref)
}

fn listing(caches: &[String]) -> String {
    caches.join("\n")
}

/// `(verdict, cache id, size in bytes, key)` for each row of [`INCIDENT_PLAN`].
fn incident_plan() -> Vec<(&'static str, u64, u64, &'static str)> {
    INCIDENT_PLAN
        .lines()
        .map(|line| {
            let mut fields = line.split('\t');
            let verdict = fields.next().unwrap();
            let id = fields.next().unwrap().parse().unwrap();
            let size = fields.next().unwrap().parse().unwrap();
            (verdict, id, size, fields.next().unwrap())
        })
        .collect()
}

/// The repository's caches as the deleting run of #16341 listed them: its 32
/// rust-cache entries and the binfmt cache, 10,760,540,306 bytes in all.
/// GitHub no longer serves the 23 deleted entries, so `created_at` is each
/// entry's rank by id: cache ids grow with creation time, which leaves the
/// run's kept generation (`4a910007`) the newest of every job prefix here too.
fn incident_listing() -> String {
    let mut entries: Vec<(u64, u64, &str)> = incident_plan()
        .into_iter()
        .map(|(_, id, size, key)| (id, size, key))
        .collect();
    entries.push(BINFMT);
    entries.sort_by_key(|&(id, ..)| id);
    entries
        .iter()
        .enumerate()
        .map(|(rank, &(id, size, key))| {
            let at = format!("2026-12-01T{:02}:{:02}:00.000000Z", rank / 2, (rank % 2) * 30);
            cache_bytes(id, key, &at, size)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// What one run of the report step is given.
struct ReportScenario<'a> {
    /// The listing the prune step saved.
    listing: &'a str,
    /// The ids whose DELETE succeeded; empty leaves no `deleted.ids` behind,
    /// as a run that deleted nothing does.
    deleted: &'a [u64],
    /// `steps.prune.outputs.deleted`: empty when the prune step failed first.
    deleted_output: &'a str,
    freed_bytes: &'a str,
    prune_failed: bool,
    /// What `gh` answers for `actions/cache/usage`; `None` fails the call.
    usage: Option<&'a str>,
}

/// One run of the report step, as the job runs it.
struct ReportRun {
    code: Option<i32>,
    /// Stdout and stderr together: the step's `::warning::` annotations land
    /// here.
    output: String,
    /// What the step appended to `$GITHUB_STEP_SUMMARY`.
    summary: String,
    /// Every command line the `gh` stub was called with.
    gh_calls: Vec<String>,
}

/// Runs the report step's own script over `scenario`, with `gh` stubbed.
fn report_step(scenario: ReportScenario<'_>) -> ReportRun {
    let dir = tempfile::tempdir().unwrap();
    let prune_dir = dir.path().join("rust-cache-prune");
    std::fs::create_dir_all(&prune_dir).unwrap();
    std::fs::write(prune_dir.join("caches.ndjson"), scenario.listing).unwrap();
    if !scenario.deleted.is_empty() {
        let ids = scenario
            .deleted
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(prune_dir.join("deleted.ids"), format!("{ids}\n")).unwrap();
    }
    let script = dir.path().join("report.sh");
    std::fs::write(&script, step_run(REPORT_STEP)).unwrap();
    let gh_log = dir.path().join("gh.log");
    let summary = dir.path().join("summary.md");
    crate::exec_test_support::write_executable(
        &dir.path().join("bin").join("gh"),
        r#"#!/bin/sh
echo "$*" >> "$GH_STUB_LOG"
if [ -n "${GH_STUB_FAIL:-}" ]; then
  echo "gh: simulated outage" >&2
  exit 1
fi
printf '%s' "$GH_STUB_USAGE"
"#,
    );
    let path = format!(
        "{}:{}",
        dir.path().join("bin").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = Command::new("bash")
        .arg(&script)
        .env("PATH", path)
        .env("RUNNER_TEMP", dir.path())
        .env("GITHUB_STEP_SUMMARY", &summary)
        .env("REPO", "owner/repo")
        .env("GH_TOKEN", "stub")
        .env("REPORT_JQ", job_env_or_empty("REPORT_JQ"))
        .env("DELETED", scenario.deleted_output)
        .env("FREED_BYTES", scenario.freed_bytes)
        .env(
            "PRUNE_FAILED",
            if scenario.prune_failed {
                "true"
            } else {
                "false"
            },
        )
        .env("GH_STUB_LOG", &gh_log)
        .env("GH_STUB_USAGE", scenario.usage.unwrap_or(""))
        .env("GH_STUB_FAIL", if scenario.usage.is_none() { "1" } else { "" })
        .output()
        .expect("running bash");
    ReportRun {
        code: out.status.code(),
        output: format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
        summary: std::fs::read_to_string(&summary).unwrap_or_default(),
        gh_calls: std::fs::read_to_string(&gh_log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect(),
    }
}

#[test]
fn live_listing_keeps_the_newest_entry_per_job_prefix() {
    if jq_missing() {
        return;
    }
    let rows = assert_plan_matches(LIVE_LISTING);
    let listed = caches(LIVE_LISTING);
    let rust: Vec<&Cache> = listed
        .iter()
        .filter(|c| c.key.starts_with("v0-rust-"))
        .collect();
    assert_eq!(rust.len(), 33, "the captured listing holds 33 rust-cache entries");
    assert_eq!(rows.len(), rust.len(), "every rust-cache entry is planned exactly once");
    assert_eq!(rows.iter().filter(|row| row.0 == "keep").count(), 9);
    assert_eq!(rows.iter().filter(|row| row.0 == "delete").count(), 24);
    assert!(
        !rows.iter().any(|row| row.2.starts_with("docker.io")),
        "a non-v0-rust cache must never be planned"
    );
    assert_eq!(
        verdict_of(&rows, 11336350927),
        "keep",
        "the newest build-daemon generation (lock hash 620de66f) must be kept"
    );
    assert_eq!(
        verdict_of(&rows, 11292963591),
        "delete",
        "the oldest build-daemon generation (lock hash 3a1dbcfd) must be deleted"
    );
}

#[test]
fn single_generation_deletes_nothing() {
    if jq_missing() {
        return;
    }
    let ndjson = listing(&[
        cache(
            1,
            "v0-rust-build-daemon-Linux-x64-aaaa1111-bbbb2222",
            "2026-12-01T00:00:00.000000Z",
        ),
        cache(
            2,
            "v0-rust-release-build-Linux-x64-aaaa1111-bbbb2222",
            "2026-12-01T00:00:01.000000Z",
        ),
        cache(
            3,
            "docker.io--tonistiigi--binfmt-latest-linux-x64",
            "2026-12-01T00:00:02.000000Z",
        ),
    ]);
    let rows = assert_plan_matches(&ndjson);
    assert!(rows.iter().all(|row| row.0 == "keep"));
    assert_eq!(rows.len(), 2);
}

#[test]
fn job_prefixes_sharing_a_stem_are_separate_groups() {
    if jq_missing() {
        return;
    }
    let ndjson = listing(&[
        cache(1, "v0-rust-build-Linux-x64-aaaa1111-bbbb2222", "2026-12-01T00:00:00.000000Z"),
        cache(
            2,
            "v0-rust-build-daemon-Linux-x64-aaaa1111-bbbb2222",
            "2026-12-01T00:00:02.000000Z",
        ),
        cache(
            3,
            "v0-rust-build-daemon-Linux-x64-aaaa1111-cccc3333",
            "2026-12-01T00:00:01.000000Z",
        ),
        cache(
            4,
            "v0-rust-release-build-Linux-x64-aaaa1111-bbbb2222",
            "2026-12-01T00:00:03.000000Z",
        ),
        cache(
            5,
            "v0-rust-aarch64-apple-darwin-macos-15-build-daemon-Darwin-arm64-99a0f646-dddd4444",
            "2026-12-01T00:00:04.000000Z",
        ),
    ]);
    let rows = assert_plan_matches(&ndjson);
    for id in [1, 2, 4, 5] {
        assert_eq!(verdict_of(&rows, id), "keep", "cache {id}");
    }
    assert_eq!(verdict_of(&rows, 3), "delete");
}

#[test]
fn newest_is_the_latest_created_entry_with_id_as_tie_break() {
    if jq_missing() {
        return;
    }
    let ndjson = listing(&[
        cache(
            7,
            "v0-rust-macos-check-Darwin-arm64-f4c2d40e-3a1dbcfd",
            "2026-11-30T04:00:00.000000Z",
        ),
        cache(
            9,
            "v0-rust-macos-check-Darwin-arm64-f4c2d40e-620de66f",
            "2026-11-30T19:00:00.000000Z",
        ),
        cache(
            12,
            "v0-rust-macos-check-Darwin-arm64-f4c2d40e-a52ac971",
            "2026-11-30T19:00:00.000000Z",
        ),
        cache(
            8,
            "v0-rust-macos-check-Darwin-arm64-f4c2d40e-6375b990",
            "2026-11-30T14:00:00.000000Z",
        ),
    ]);
    let rows = assert_plan_matches(&ndjson);
    assert_eq!(verdict_of(&rows, 12), "keep");
    for id in [7, 8, 9] {
        assert_eq!(verdict_of(&rows, id), "delete", "cache {id}");
    }
}

#[test]
fn caches_the_prune_does_not_own_are_never_planned() {
    if jq_missing() {
        return;
    }
    let at = "2026-12-01T00:00:00.000000Z";
    let ndjson = listing(&[
        cache(1, "docker.io--tonistiigi--binfmt-latest-linux-x64", at),
        cache(2, "v0-rust-not-a-rust-cache-key", at),
        cache(3, "v0-rust-job-Linux-x64-nothex0-1234abcd", at),
        cache(4, "v0-rust-Linux-x64-aaaa1111-bbbb2222", at),
        cache(5, "v0-rust--Linux-x64-aaaa1111-bbbb2222", at),
    ]);
    assert!(plan(&ndjson).is_empty());
}

#[test]
fn entries_from_other_refs_neither_count_as_newest_nor_get_deleted() {
    if jq_missing() {
        return;
    }
    let key = "v0-rust-build-daemon-Linux-x64-aaaa1111-bbbb2222";
    let ndjson = listing(&[
        cache(1, key, "2026-12-01T00:00:00.000000Z"),
        // Newer than main's, from a fork PR and a tag: must not displace main.
        cache_on(2, key, "2026-12-02T00:00:00.000000Z", "refs/pull/77/merge"),
        cache_on(3, key, "2026-12-02T01:00:00.000000Z", "refs/tags/v1.0.0"),
        // Older main generation of the same job: still pruned.
        cache(4, key, "2026-11-30T00:00:00.000000Z"),
    ]);
    let rows = plan(&ndjson);
    assert_eq!(verdict_of(&rows, 1), "keep");
    assert_eq!(verdict_of(&rows, 4), "delete");
    for id in [2, 3] {
        assert!(rows.iter().all(|r| r.1 != id), "non-main cache {id} must not be planned");
    }
    assert_plan_matches(&ndjson);
}

#[test]
fn job_with_only_non_main_entries_plans_nothing() {
    if jq_missing() {
        return;
    }
    let ndjson = listing(&[
        cache_on(
            1,
            "v0-rust-lint-Linux-x64-aaaa1111-bbbb2222",
            "2026-12-01T00:00:00.000000Z",
            "refs/pull/9/merge",
        ),
        cache_on(
            2,
            "v0-rust-lint-Linux-x64-aaaa1111-cccc3333",
            "2026-12-02T00:00:00.000000Z",
            "refs/tags/v2",
        ),
    ]);
    assert!(plan(&ndjson).is_empty());
}

#[test]
fn empty_listing_plans_nothing() {
    if jq_missing() {
        return;
    }
    assert!(plan("").is_empty());
}

#[test]
fn prune_step_runs_the_plan_program_without_failing_the_run() {
    let wf = workflow();
    let step = at(&wf, &["jobs", JOB, "steps"])
        .items()
        .iter()
        .find(|step| step.get("id").and_then(Node::as_str) == Some("prune"))
        .unwrap_or_else(|| panic!("{WORKFLOW}: jobs.{JOB}.steps has no `prune` step"));
    let run = step
        .get("run")
        .and_then(Node::as_str)
        .unwrap_or_else(|| panic!("{WORKFLOW}: the `prune` step has no `run`"));
    assert!(
        run.contains(r#"--arg re "$RUST_KEY_RE" "$PLAN_JQ""#),
        "the `prune` step must run the PLAN_JQ program: {run}"
    );
    assert!(
        run.contains(r#"echo "$id" >> "$dir/deleted.ids""#),
        "the `prune` step must record every successful deletion for the report step: {run}"
    );
    assert_eq!(
        step.get("continue-on-error").and_then(Node::as_str),
        Some("true"),
        "a prune failure must not fail the run"
    );
    assert_eq!(
        wf.get("permissions")
            .and_then(|p| p.get("actions"))
            .and_then(Node::as_str),
        Some("write"),
        "deleting caches needs actions: write"
    );
}

#[test]
fn report_step_runs_whatever_the_prune_did_and_never_fails_the_run() {
    let step = step_node(REPORT_STEP);
    assert_eq!(
        step.get("if").and_then(Node::as_str),
        Some("always()"),
        "the report must run after a failed prune"
    );
    assert_eq!(
        step.get("continue-on-error").and_then(Node::as_str),
        Some("true"),
        "an unreadable usage figure must not fail the run"
    );
}

#[test]
fn deleting_run_reports_the_listing_minus_its_successful_deletions() {
    if jq_missing() {
        return;
    }
    let ndjson = incident_listing();
    let rows = assert_plan_matches(&ndjson);
    for (verdict, id, _, _) in incident_plan() {
        assert_eq!(verdict_of(&rows, id), verdict, "cache {id}: the plan must reproduce the run's");
    }
    let deleted: Vec<u64> = rows
        .iter()
        .filter(|row| row.0 == "delete")
        .map(|row| row.1)
        .collect();
    let listed = caches(&ndjson);
    let total: u64 = listed.iter().map(|cache| cache.size).sum();
    let deleted_bytes: u64 = listed
        .iter()
        .filter(|cache| deleted.contains(&cache.id))
        .map(|cache| cache.size)
        .sum();
    assert_eq!(listed.len(), 33, "the listing holds 33 entries");
    assert_eq!(total, 10_760_540_306, "the listing totals 10.76 GB");
    assert_eq!(deleted.len(), 23, "the run deleted 23 entries");
    assert_eq!(deleted_bytes, 7_420_685_223, "the deletions freed 7.42 GB");

    let run = report_step(ReportScenario {
        listing: &ndjson,
        deleted: &deleted,
        deleted_output: "23",
        freed_bytes: "7420685223",
        prune_failed: false,
        usage: Some(PRE_PRUNE_USAGE),
    });
    assert_eq!(run.code, Some(0), "{}", run.output);
    assert!(
        run.gh_calls.is_empty(),
        "a deleting run must not read actions/cache/usage: {:?}",
        run.gh_calls
    );
    assert!(
        !run.output.contains("::warning::"),
        "a prune that brought the cache to 33% must raise no warning: {}",
        run.output
    );
    assert!(
        run.summary
            .contains("| Active cache size | 3.34 GB of the 10 GB cap (33%) |"),
        "{}",
        run.summary
    );
    assert!(
        run.summary.contains("| Active caches | 10 |"),
        "the 9 kept rust caches and the binfmt cache are left: {}",
        run.summary
    );
    assert!(
        run.summary
            .contains("| Deleted this run | 23 entries, 7.42 GB |"),
        "{}",
        run.summary
    );
    assert!(
        run.summary.contains("snapshot"),
        "the figures must be described as the run's snapshot: {}",
        run.summary
    );
}

#[test]
fn failed_deletions_still_count_toward_the_cap_warning() {
    if jq_missing() {
        return;
    }
    let prefix = "v0-rust-build-daemon-Linux-x64-ec910755";
    let ndjson = listing(&[
        cache_bytes(1, &format!("{prefix}-bbbb1111"), "2026-11-30T00:00:00.000000Z", 100_000_000),
        cache_bytes(2, &format!("{prefix}-cccc2222"), "2026-11-30T01:00:00.000000Z", 300_000_000),
        cache_bytes(3, &format!("{prefix}-dddd3333"), "2026-12-01T00:00:00.000000Z", 8_950_000_000),
    ]);
    assert_plan_matches(&ndjson);
    // The prune deleted cache 2 and failed on cache 1. 9.05 GB in 2 caches is
    // 90% of the cap; without the failed deletion it would be 8.95 GB, 89%.
    let run = report_step(ReportScenario {
        listing: &ndjson,
        deleted: &[2],
        deleted_output: "1",
        freed_bytes: "300000000",
        prune_failed: false,
        usage: Some(r#"{"active_caches_count":3,"active_caches_size_in_bytes":9350000000}"#),
    });
    assert_eq!(run.code, Some(0), "{}", run.output);
    assert!(
        run.gh_calls.is_empty(),
        "a deleting run must not read actions/cache/usage: {:?}",
        run.gh_calls
    );
    assert!(
        run.summary
            .contains("| Active cache size | 9.05 GB of the 10 GB cap (90%) |"),
        "{}",
        run.summary
    );
    assert!(
        run.summary.contains("| Active caches | 2 |"),
        "the failed deletion must still be counted: {}",
        run.summary
    );
    assert!(
        run.output
            .contains("::warning::Actions cache is at 90% of the 10 GB cap (9.05 GB in 2 caches)."),
        "the same total drives the warning: {}",
        run.output
    );
}

#[test]
fn run_without_deletions_keeps_reporting_the_usage_endpoint() {
    if jq_missing() {
        return;
    }
    let ndjson = incident_listing();
    let run = report_step(ReportScenario {
        listing: &ndjson,
        deleted: &[],
        deleted_output: "0",
        freed_bytes: "0",
        prune_failed: false,
        usage: Some(PRE_PRUNE_USAGE),
    });
    assert_eq!(run.code, Some(0), "{}", run.output);
    assert_eq!(
        run.gh_calls,
        ["api repos/owner/repo/actions/cache/usage"],
        "a run that deleted nothing reports actions/cache/usage"
    );
    assert!(
        run.summary
            .contains("| Active cache size | 10.76 GB of the 10 GB cap (107%) |"),
        "{}",
        run.summary
    );
    assert!(run.summary.contains("| Active caches | 31 |"), "{}", run.summary);
    assert!(
        run.output.contains(
            "::warning::Actions cache is at 107% of the 10 GB cap (10.76 GB in 31 caches)."
        ),
        "{}",
        run.output
    );

    let run = report_step(ReportScenario {
        listing: &ndjson,
        deleted: &[],
        deleted_output: "",
        freed_bytes: "",
        prune_failed: true,
        usage: Some(PRE_PRUNE_USAGE),
    });
    assert_eq!(run.code, Some(0), "{}", run.output);
    assert_eq!(run.gh_calls.len(), 1, "{}", run.output);
    assert!(
        run.output.contains(
            "::warning::rust-cache-prune: the prune step failed before deleting anything; see its log"
        ),
        "{}",
        run.output
    );
    assert!(
        run.summary
            .contains("| Deleted this run | 0 entries, 0.00 GB |"),
        "{}",
        run.summary
    );
}

#[test]
fn an_unreadable_usage_figure_is_a_warning_whichever_side_it_comes_from() {
    if jq_missing() {
        return;
    }
    let run = report_step(ReportScenario {
        listing: "",
        deleted: &[],
        deleted_output: "",
        freed_bytes: "",
        prune_failed: false,
        usage: None,
    });
    assert_eq!(run.code, Some(1), "{}", run.output);
    assert!(
        run.output.contains(
            "::warning::rust-cache-prune: could not read actions/cache/usage (see the error above)"
        ),
        "{}",
        run.output
    );
    assert!(run.summary.is_empty(), "{}", run.summary);

    let run = report_step(ReportScenario {
        listing: "not a cache listing",
        deleted: &[11336398796],
        deleted_output: "1",
        freed_bytes: "194413511",
        prune_failed: false,
        usage: Some(PRE_PRUNE_USAGE),
    });
    assert_eq!(run.code, Some(1), "{}", run.output);
    assert!(
        run.gh_calls.is_empty(),
        "a deleting run must not read actions/cache/usage: {:?}",
        run.gh_calls
    );
    assert!(
        run.output
            .contains("::warning::rust-cache-prune: could not compute the cache usage left"),
        "{}",
        run.output
    );
    assert!(run.summary.is_empty(), "{}", run.summary);
}
