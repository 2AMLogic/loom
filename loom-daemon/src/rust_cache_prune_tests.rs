//! Regression gate for the Rust cache prune (`.github/workflows/rust-cache-prune.yml`, #16319).
//!
//! The prune deletes GitHub Actions caches, so its selection — keep the newest
//! `v0-rust-<job>-…` entry of each job prefix, delete every older one — is
//! proven against data rather than by reading the `jq`. Every test runs the
//! exact program the workflow ships (read from its `env:` block, never a copy)
//! over a captured `actions/caches` listing or a synthetic edge case from the
//! issue's test plan, and recomputes the expected verdicts independently here.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::merge_group_ci::yaml::{self, Node};

const WORKFLOW: &str = ".github/workflows/rust-cache-prune.yml";
const JOB: &str = "prune";
const LIVE_LISTING: &str =
    include_str!("fixtures/rust_cache_prune/actions-caches-2026-12-01.ndjson");

/// One plan row: `(verdict, cache id, cache key)`.
type Row = (String, u64, String);

#[derive(Debug)]
struct Cache {
    id: u64,
    key: String,
    created_at: String,
    git_ref: String,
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
    format!(
        r#"{{"id":{id},"key":"{key}","created_at":"{created_at}","size_in_bytes":1,"ref":"refs/heads/main","last_accessed_at":"{created_at}","version":"v"}}"#
    )
}

fn cache_on(id: u64, key: &str, created_at: &str, git_ref: &str) -> String {
    cache(id, key, created_at).replace("refs/heads/main", git_ref)
}

fn listing(caches: &[String]) -> String {
    caches.join("\n")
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
