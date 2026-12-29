//! #17691: two crews, one captain table and one forge. Crew A is this
//! process: the real step end, the real settle and the real captain client.
//! Crew B is its draw (the classifier on the PR as the forge has it) and its
//! claim on the same captain table.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};
use serial_test::serial;

use super::*;
use crate::claim_reconciliation::review_conflict::{
    flag_is_latest, reconcile_review_conflicts, route_rejected, BASE_CONFLICT_MARKER,
    REVIEW_CONFLICT_ENABLED_ENV,
};
use crate::claim_reconciliation::VERDICT_MARKER_PREFIX;
use crate::env_test_support::EnvGuard;
use crate::fleet_dispatch::proto::{
    self, HeartbeatRequest, InputFingerprint, RefusalReason, ReleaseRequest,
};
use crate::fleet_dispatch::table::{
    ClaimDecision, Inputs, Mono, Policy, Table, CONFLICT_HOLD_OUTCOME,
};
use crate::fleet_dispatch::test_server::TestServer;
use crate::forge_listing::RestIssue;
use crate::stale_token_retry::set_test_refresh;
use crate::step_dispatch::driver::{shape_pool, ListingState};
use crate::step_dispatch::step_end;
use crate::step_dispatch::tick::tests::workspace;
use crate::sweep_registry::step_spawn::capture::StepEnd;
use crate::sweep_registry::step_spawn::draw_claims::DrawClaims;
use crate::sweep_registry::{SweepRegistry, SweepRegistryConfig};
use crate::work_finder::step_item::{decide_pr, PullInput, Step, Verdict};
use crate::write_scope_test_support::WritableRoot;

const PR: u32 = 848;
const HEAD: &str = "46b31d7946b31d7946b31d7946b31d7946b31d79";
const NEXT_HEAD: &str = "5555555555555555555555555555555555555555";
const CREW_B: &str = "crew-b";
const MERGE: &str = "champion_merge";
const MINUTE: u64 = 60;
const DAY: u64 = 24 * 3600;

/// One PR on a forge, in files a fake `gh` reads and writes.
struct Forge {
    dir: tempfile::TempDir,
}

impl Forge {
    fn new(labels: &[&str], mergeable: &str) -> Self {
        let forge = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        forge.put("comments", "[]");
        forge.put("calls", "");
        forge.put("head", HEAD);
        forge.set_labels(labels);
        forge.put("mergeable", mergeable);
        let script = format!(
            r#"#!/usr/bin/env bash
D='{dir}'
printf '%s\n' "$*" >> "$D/calls"
labels() {{ jq -R . "$D/labels" | jq -cs 'map({{name: .}})'; }}
http() {{ printf 'HTTP/2.0 200 OK\r\n\r\n'; }}
case "$*" in
  'repo view'*) cat "$D/repo" ;;
  api*'pulls?state=open'*)
    http
    jq -cn --argjson l "$(labels)" --arg h "$(cat "$D/head")" \
      '[{{number: {PR}, labels: $l, head: {{ref: "feature/x", sha: $h}}, base: {{ref: "main"}}}}]' ;;
  'api repos/'*'/pulls/{PR}')
    jq -cn --argjson l "$(labels)" --arg h "$(cat "$D/head")" --argjson m "$(cat "$D/mergeable")" \
      '{{state: "open", labels: $l, head: {{sha: $h}}, mergeable: $m}}' ;;
  api*'/pulls/{PR}'|api*'/pulls/{PR} '*)
    http
    printf '{{"mergeable":%s,"head":{{"sha":"%s"}}}}\n' "$(cat "$D/mergeable")" "$(cat "$D/head")" ;;
  'api --method POST repos/'*'/git/refs '*)
    [ -e "$D/no_refs" ] && {{ echo 'Resource not accessible by integration (HTTP 403)' >&2; exit 1; }}
    mkdir "$D/lock" 2>/dev/null || {{ echo 'Reference already exists (HTTP 422)' >&2; exit 1; }} ;;
  'api --method DELETE repos/'*'/git/refs/'*) rmdir "$D/lock" ;;
  api*'/issues/{PR}/comments'*)
    [ -e "$D/freeze_on_read" ] && echo loom:frozen >> "$D/labels"
    [ -e "$D/null_on_read" ] && echo null > "$D/mergeable"
    [ -e "$D/rereview_on_read" ] && echo loom:review-requested > "$D/labels"
    # Both callers read the thread before either may post.
    if [ -e "$D/rendezvous" ] && [ "$(wc -l < "$D/rendezvous")" -lt 2 ]; then
      echo x >> "$D/rendezvous"
      for _ in $(seq 100); do [ "$(wc -l < "$D/rendezvous")" -ge 2 ] && break; sleep 0.05; done
    fi
    cat "$D/comments" ;;
  api*'/issues/{PR}'|api*'/issues/{PR} '*)
    [ -e "$D/unreadable" ] && exit 1
    jq -cn --argjson l "$(labels)" '{{number: {PR}, state: "open", labels: $l, body: ""}}' ;;
  'pr comment {PR} --body '*)
    [ -e "$D/refuse_comment" ] && {{ rm "$D/refuse_comment"; echo 'Resource not accessible by integration (HTTP 403)' >&2; exit 1; }}
    jq -c --arg b "$5" '. + [{{user: {{login: "loom-fleet-dispatch[bot]"}}, body: $b}}]' \
      "$D/comments" > "$D/comments.new" && mv "$D/comments.new" "$D/comments" ;;
  'pr edit {PR} '*)
    [ -e "$D/refuse_edit" ] && {{ rm "$D/refuse_edit"; echo 'Resource not accessible by integration (HTTP 403)' >&2; exit 1; }}
    [ -e "$D/edits_fail" ] && {{ echo 'HTTP 502' >&2; exit 1; }}
    shift 3
    while [ $# -gt 1 ]; do
      grep -vxF -e "$2" "$D/labels" > "$D/labels.new"
      [ "$1" = --add-label ] && printf '%s\n' "$2" >> "$D/labels.new"
      mv "$D/labels.new" "$D/labels"
      shift 2
    done ;;
  *) echo "fake gh: unexpected call: $*" >&2; exit 1 ;;
esac
"#,
            dir = forge.dir.path().display(),
        );
        forge.put("gh", &script);
        std::fs::set_permissions(forge.path("gh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        forge
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn put(&self, name: &str, text: &str) {
        std::fs::write(self.path(name), text).unwrap();
    }

    fn get(&self, name: &str) -> String {
        std::fs::read_to_string(self.path(name)).unwrap()
    }

    fn set_labels(&self, labels: &[&str]) {
        self.put("labels", &labels.iter().map(|l| format!("{l}\n")).collect::<String>());
    }

    fn labels(&self) -> BTreeSet<String> {
        self.get("labels").lines().map(str::to_string).collect()
    }

    fn comments(&self) -> Vec<String> {
        let all: Vec<Value> = serde_json::from_str(&self.get("comments")).unwrap();
        all.iter()
            .map(|c| c["body"].as_str().unwrap().to_string())
            .collect()
    }

    /// The step a draw that lists the PR now gives it.
    fn drawn(&self) -> Option<Step> {
        let labels: Vec<String> = self.labels().into_iter().collect();
        let pr = PullInput {
            number: PR,
            labels: labels.clone(),
            base_ref: Some("main".into()),
            same_repo: true,
            ..PullInput::default()
        };
        match decide_pr(&pr, &labels).1 {
            Verdict::Step(step) => Some(step),
            Verdict::Pass(_) => None,
        }
    }

    fn wrote(&self) -> bool {
        self.get("calls").lines().any(|l| l.starts_with("pr "))
    }
}

fn labels(of: &[&str]) -> BTreeSet<String> {
    of.iter().map(|l| (*l).to_string()).collect()
}

/// The captain: the real table on a hand-driven clock, behind the wire.
#[derive(Clone)]
struct Captain {
    table: Arc<Mutex<Table>>,
    now: Arc<AtomicU64>,
}

impl Captain {
    fn new() -> (Self, TestServer) {
        let mut table =
            Table::new("epoch-1", Policy::default(), Mono(Duration::ZERO), BTreeSet::new());
        let hour = Mono(Duration::from_secs(3600));
        assert!(!table.in_grace(hour));
        for host in [crate::host_identity::host_identity().as_str(), CREW_B] {
            let hb = HeartbeatRequest {
                host_id: host.to_string(),
                live: vec![],
                free_slots: 8,
                roles_ok: ["champion", "judge", "doctor"].map(String::from).to_vec(),
                codex_holds: None,
                codex_releases: None,
            };
            table.heartbeat(hour, host, &hb);
        }
        let captain = Self {
            table: Arc::new(Mutex::new(table)),
            now: Arc::new(AtomicU64::new(3600)),
        };
        let wire = captain.clone();
        let server = TestServer::start(move |path, body| (200, wire.answer(path, body)));
        (captain, server)
    }

    fn at(&self) -> Mono {
        Mono(Duration::from_secs(self.now.load(Ordering::SeqCst)))
    }

    fn pass(&self, secs: u64) {
        self.now.fetch_add(secs, Ordering::SeqCst);
    }

    fn answer(&self, path: &str, body: &Value) -> Value {
        let host = body["host_id"].as_str().unwrap_or_default();
        match path {
            proto::CLAIM_PATH => {
                let item = body["item"].as_u64().unwrap();
                let step = body["step"].as_str().unwrap();
                let repo = body["repo"].as_str().unwrap();
                let decision = self
                    .table
                    .lock()
                    .unwrap()
                    .claim(self.at(), host, repo, item, step);
                match decision {
                    ClaimDecision::Granted { assignment_id, .. } => json!({
                        "server_epoch": "epoch-1", "granted": true,
                        "assignment_id": assignment_id, "ttl_s": 1200
                    }),
                    other => panic!("crew A is granted its claim, got {other:?}"),
                }
            }
            proto::RELEASE_PATH => {
                let r: ReleaseRequest = serde_json::from_value(body.clone()).unwrap();
                let inputs = Inputs::from_wire(r.kind.as_deref(), r.fingerprint.as_ref());
                self.table.lock().unwrap().release_with_inputs(
                    self.at(),
                    host,
                    &r.assignment_id,
                    &r.outcome,
                    inputs,
                );
                json!({"server_epoch": "epoch-1"})
            }
            _ => json!({"server_epoch": "epoch-1"}),
        }
    }

    /// Crew B claims `(item, step)`, its draw having seen the base at `base`.
    fn crew_b(
        &self,
        repo: &str,
        item: u32,
        step: &str,
        base: &str,
    ) -> Result<String, RefusalReason> {
        let inputs = Inputs {
            kind: step.to_string(),
            fingerprint: InputFingerprint {
                head: Some(HEAD.into()),
                base: Some(base.into()),
                labels: Some("loom:pr".into()),
                checks: Some("p0:".into()),
                trusted: Some("t".into()),
                ..InputFingerprint::default()
            },
        };
        let (decision, _) = self.table.lock().unwrap().claim_with_inputs(
            self.at(),
            CREW_B,
            repo,
            u64::from(item),
            step,
            Some(&inputs),
        );
        match decision {
            ClaimDecision::Granted { assignment_id, .. } => Ok(assignment_id),
            ClaimDecision::Refused { reason, .. } => Err(reason),
        }
    }

    fn crew_b_releases(&self, id: &str, outcome: &str) {
        assert!(self
            .table
            .lock()
            .unwrap()
            .release_outcome(self.at(), CREW_B, id, outcome));
    }
}

/// Crew A, its forge and its captain.
struct Fleet {
    forge: Forge,
    captain: Captain,
    server: TestServer,
    root: PathBuf,
    repo: String,
    gh: PathBuf,
    registry: Arc<Mutex<SweepRegistry>>,
    /// Steps crew A has run.
    ran: std::cell::Cell<usize>,
    _env: EnvGuard,
    _workspace: tempfile::TempDir,
    _writable: WritableRoot,
}

impl Fleet {
    fn new(labels: &[&str], mergeable: &str) -> Self {
        worker::reset_for_test();
        let forge = Forge::new(labels, mergeable);
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().join("repo");
        let writable = WritableRoot::register_with_gh(&root, &forge.path("gh"));
        forge.put("repo", &writable.repo);
        let (captain, server) = Captain::new();
        crate::sweep_registry::test_support::write_config(
            &root,
            &json!({"fleetDispatch": {"enabled": true, "url": server.url()}}).to_string(),
        );
        let mut config = SweepRegistryConfig::new(root.clone());
        config.gh_bin = Some(writable.gh.clone());
        config.skip_label_flip = false;
        config.journal_path = Some(root.join("sweeps.json"));
        config.outcomes_journal_path = Some(root.join("outcomes.jsonl"));
        config.outcome_telemetry_path = Some(root.join("telemetry.jsonl"));
        Self {
            forge,
            captain,
            server,
            repo: writable.repo.clone(),
            gh: writable.gh.clone(),
            registry: Arc::new(Mutex::new(SweepRegistry::new(config))),
            ran: std::cell::Cell::new(0),
            _env: EnvGuard::set("LOOM_GH_BIN", &writable.gh),
            root,
            _workspace: workspace,
            _writable: writable,
        }
    }

    /// Crew A is granted the merge step on the PR, and it ends `outcome`.
    fn crew_a_ends(&self, outcome: &str) {
        let n = self.ran.get() + 1;
        self.ran.set(n);
        let sweep_id = format!("step-{MERGE}-{PR}-{n}");
        let worker::Ask::Granted(grant) =
            worker::claim(&self.root, PR, StepRole::ChampionMerge, None, false)
        else {
            panic!("crew A is granted the PR");
        };
        worker::note_spawned(&self.root, &sweep_id, grant);
        let mut reg = self.registry.lock().unwrap();
        let log = reg.compute_step_log_path(PR, StepRole::ChampionMerge);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(
            &log,
            format!(
                "{} 2026-12-23T00:19:00Z sweep_id={sweep_id} item={PR} step={MERGE} ====\n\
                 CHAMPION-STEP mode=pr item={PR} outcome={outcome}\n",
                crate::sweep_registry::DISPATCH_HEADER_MARKER
            ),
        )
        .unwrap();
        reg.end_step(
            &sweep_id,
            PR,
            StepRole::ChampionMerge,
            chrono::Utc::now() - chrono::Duration::minutes(5),
            StepEnd::Exited(Some(0)),
            None,
        );
    }

    /// Crew A's next step tick settles what ended, and the captain has heard
    /// about every step crew A ran.
    fn tick(&self) {
        let waiting = has_unsettled(&self.root);
        let before = self.server.requests_to(proto::RELEASE_PATH).len();
        step_end::settle(&self.root, &self.registry);
        // A tick over an unsettled PR sends one more release for its step.
        let want = if waiting { before + 1 } else { self.ran.get() };
        let released = self.server.wait_for(proto::RELEASE_PATH, want);
        assert_eq!(released.len(), want, "{released:?}");
        // The table applies a release as the request is answered.
        std::thread::sleep(Duration::from_millis(100));
    }

    fn last_release(&self) -> String {
        let all = self.server.requests_to(proto::RELEASE_PATH);
        all.last().unwrap()["outcome"].as_str().unwrap().to_string()
    }

    fn crew_b(&self, step: &str, base: &str) -> Result<String, RefusalReason> {
        self.captain.crew_b(&self.repo, PR, step, base)
    }
}

const ROUTED: [&str; 2] = ["loom:changes-requested", "loom:merge-conflict"];

#[test]
#[serial]
#[serial(loom_config_env)]
fn a_conflict_rejection_starts_no_second_merge_session_on_any_crew() {
    let fleet = Fleet::new(&["loom:pr"], "false");
    fleet.crew_a_ends("rejected");
    // Between the step's end and the settle the PR still looks drawable, and
    // the captain still holds it for crew A.
    assert_eq!(fleet.forge.drawn(), Some(Step::ChampionMerge));
    assert_eq!(fleet.crew_b(MERGE, "base-1"), Err(RefusalReason::Held));

    fleet.tick();
    assert_eq!(fleet.forge.labels(), labels(&ROUTED), "routed with no further session");
    assert_eq!(fleet.forge.drawn(), Some(Step::Doctor));
    // A crew whose listing predates the labels: refused, base moved or not.
    for base in ["base-1", "base-2"] {
        assert_eq!(fleet.crew_b(MERGE, base), Err(RefusalReason::Held), "{base}");
    }
    // Every hold has lapsed and the base moved again: the draw still has no
    // merge step to claim.
    fleet.captain.pass(2 * DAY);
    fleet.tick();
    assert_eq!(fleet.forge.drawn(), Some(Step::Doctor));

    let comments = fleet.forge.comments();
    assert_eq!(comments.len(), 1, "{comments:?}");
    assert!(comments[0].contains(BASE_CONFLICT_MARKER));
    assert!(comments[0]
        .contains(&format!("{VERDICT_MARKER_PREFIX}{HEAD} verdict=changes-requested -->")));
    assert!(flag_is_latest(&comments), "the clear path recognises it");
    // Doctor may start at once.
    assert!(fleet.crew_b("doctor", "base-2").is_ok());
}

/// Crew B listed the PR just before it was routed. Six minutes on, past the
/// captain hold, its next listing read fails and it draws from that one: no
/// merge step, though a fresh listing gives Doctor at once.
#[test]
#[serial]
#[serial(loom_config_env)]
fn a_cached_approval_that_outlives_the_hold_draws_no_merge_step() {
    let fleet = Fleet::new(&["loom:pr"], "false");
    let cached = fleet.forge.drawn();
    assert_eq!(cached, Some(Step::ChampionMerge));
    fleet.crew_a_ends("rejected");
    fleet.tick();
    fleet.captain.pass(6 * MINUTE);
    // The captain no longer refuses it, so the draw has to.
    assert!(fleet.crew_b(MERGE, "base-2").is_ok());

    let row: RestIssue = serde_json::from_value(json!({
        "number": PR, "state": "open", "body": "",
        "labels": [{"name": "loom:pr"}], "pull_request": {}
    }))
    .unwrap();
    for (stale_listing, merges) in [(false, 1), (true, 0)] {
        let mut w = workspace(0, "acme/one", std::slice::from_ref(&row)).weighing;
        let listing = ListingState {
            pulls_complete: true,
            stale_listing,
            fixes_only: false,
        };
        shape_pool(&mut w, &DrawClaims::default(), listing);
        let drawn = w.pool.iter().filter(|c| c.step == Step::ChampionMerge);
        assert_eq!(drawn.count(), merges, "stale: {stale_listing}");
    }
    assert_eq!(fleet.forge.drawn(), Some(Step::Doctor));
}

/// Doctor pushes, Judge approves the new head: the merge step is drawable at
/// once, inside what would have been the hold.
#[test]
#[serial]
#[serial(loom_config_env)]
fn a_new_head_is_eligible_again_as_soon_as_it_is_approved() {
    let fleet = Fleet::new(&["loom:pr"], "false");
    fleet.crew_a_ends("rejected");
    fleet.tick();
    assert_eq!(fleet.crew_b(MERGE, "base-1"), Err(RefusalReason::Held));

    fleet.forge.put("head", NEXT_HEAD);
    fleet.forge.put("mergeable", "true");
    for (step, after) in [
        ("doctor", ["loom:review-requested"]),
        ("judge", ["loom:pr"]),
    ] {
        let id = fleet.crew_b(step, "base-1").unwrap();
        fleet.forge.set_labels(&after);
        fleet.captain.crew_b_releases(&id, "verdict");
    }
    assert_eq!(fleet.forge.drawn(), Some(Step::ChampionMerge));
    assert!(fleet.crew_b(MERGE, "base-1").is_ok());
}

#[test]
#[serial]
#[serial(loom_config_env)]
fn a_conflict_that_clears_at_the_same_head_goes_back_to_review() {
    let fleet = Fleet::new(&["loom:pr"], "false");
    fleet.crew_a_ends("rejected");
    fleet.tick();
    fleet.forge.put("mergeable", "true");
    assert_eq!(reconcile_review_conflicts(&fleet.gh, &fleet.root).cleared, 1);
    assert_eq!(fleet.forge.labels(), labels(&["loom:review-requested"]));
    assert_eq!(fleet.forge.drawn(), Some(Step::Judge));
    assert!(fleet.crew_b("judge", "base-1").is_ok());
}

#[test]
#[serial]
#[serial(loom_config_env)]
fn an_unknown_answer_changes_no_label_holds_the_pr_and_is_asked_again() {
    let fleet = Fleet::new(&["loom:pr"], "null");
    fleet.crew_a_ends("rejected");
    fleet.tick();
    assert_eq!(fleet.forge.labels(), labels(&["loom:pr"]));
    assert!(!fleet.forge.wrote(), "{}", fleet.forge.get("calls"));
    // Not redrawn two minutes on, whatever the base does.
    for base in ["base-1", "base-2"] {
        fleet.captain.pass(2 * MINUTE);
        assert_eq!(fleet.crew_b(MERGE, base), Err(RefusalReason::Held), "{base}");
    }
    // The repo's one merge at a time is free for another PR.
    let other = fleet.captain.crew_b(&fleet.repo, 900, MERGE, "base-1");
    fleet.captain.crew_b_releases(&other.unwrap(), "verdict");

    // GitHub answers: the next tick routes the PR, with no session in between.
    fleet.forge.put("mergeable", "false");
    fleet.tick();
    assert_eq!(fleet.forge.labels(), labels(&ROUTED));
    assert_eq!(fleet.forge.comments().len(), 1);
    assert!(!has_unsettled(&fleet.root));
}

#[test]
#[serial]
#[serial(loom_config_env)]
fn an_unknown_that_turns_out_mergeable_leaves_the_pr_for_champion() {
    let fleet = Fleet::new(&["loom:pr"], "null");
    fleet.crew_a_ends("rejected");
    fleet.tick();
    assert!(has_unsettled(&fleet.root));
    assert_eq!(fleet.crew_b(MERGE, "base-1"), Err(RefusalReason::Held));
    fleet.forge.put("mergeable", "true");
    fleet.tick();
    assert!(!has_unsettled(&fleet.root) && !fleet.forge.wrote());
    // The hold is lifted on recovery, not left to its timer.
    assert_eq!(fleet.forge.drawn(), Some(Step::ChampionMerge));
    assert!(fleet.crew_b(MERGE, "base-1").is_ok());
}

/// A progressing release that arrives after the row is gone still clears the
/// item's holds on other steps.
#[test]
#[serial]
#[serial(loom_config_env)]
fn a_deferred_progressing_release_clears_the_items_other_holds() {
    let fleet = Fleet::new(&["loom:pr"], "null");
    let doctor = fleet.crew_b("doctor", "base-1").unwrap();
    fleet.captain.crew_b_releases(&doctor, "noop");
    fleet.crew_a_ends("rejected");
    fleet.tick();
    assert_eq!(fleet.crew_b("doctor", "base-1"), Err(RefusalReason::Held));
    fleet.forge.put("mergeable", "true");
    fleet.tick();
    assert_eq!(fleet.last_release(), "verdict");
    assert!(fleet.crew_b("doctor", "base-1").is_ok());
}

/// The first tick past [`RETRY_FOR`] still reads the PR, so writes that have
/// recovered by then route it.
#[test]
#[serial]
#[serial(loom_config_env)]
fn an_expired_retry_takes_one_last_look() {
    let fleet = Fleet::new(&["loom:pr"], "false");
    fleet.forge.put("edits_fail", "");
    fleet.crew_a_ends("rejected");
    fleet.tick();
    for waiting in unsettled().get_mut(&fleet.root).unwrap().values_mut() {
        waiting.until = Instant::now();
    }
    std::fs::remove_file(fleet.forge.path("edits_fail")).unwrap();
    fleet.tick();
    assert_eq!(fleet.forge.labels(), labels(&ROUTED));
    assert_eq!(fleet.last_release(), "ci_wait");
    assert!(!has_unsettled(&fleet.root));
}

/// A relabel that fails after its comment landed is finished by the next tick
/// without a second comment. An unreadable PR is also asked about again.
#[test]
#[serial]
#[serial(loom_config_env)]
fn a_half_written_transition_is_finished_with_one_comment() {
    let fleet = Fleet::new(&["loom:pr"], "false");
    fleet.forge.put("unreadable", "");
    fleet.crew_a_ends("rejected");
    fleet.tick();
    assert_eq!(fleet.last_release(), CONFLICT_HOLD_OUTCOME);
    assert!(!fleet.forge.wrote());

    std::fs::remove_file(fleet.forge.path("unreadable")).unwrap();
    fleet.forge.put("edits_fail", "");
    fleet.tick();
    assert_eq!(fleet.forge.labels(), labels(&["loom:pr"]));
    assert_eq!(fleet.forge.comments().len(), 1);
    assert_eq!(fleet.crew_b(MERGE, "base-2"), Err(RefusalReason::Held));

    std::fs::remove_file(fleet.forge.path("edits_fail")).unwrap();
    fleet.tick();
    assert_eq!(fleet.forge.labels(), labels(&ROUTED));
    assert_eq!(fleet.forge.comments().len(), 1);
}

/// A rejection that moved the PR, and one for a criterion other than the
/// conflict, release as progress: they clear the item's holds.
#[test]
#[serial]
#[serial(loom_config_env)]
fn a_rejection_with_no_conflict_still_counts_as_progress() {
    for (at_rejection, mergeable, next) in [
        (["loom:changes-requested"], "false", Step::Doctor),
        (["loom:pr"], "true", Step::ChampionMerge),
    ] {
        let fleet = Fleet::new(&["loom:pr"], mergeable);
        let id = fleet.crew_b("doctor", "base-1").unwrap();
        fleet.captain.crew_b_releases(&id, "failed");
        assert_eq!(fleet.crew_b("doctor", "base-1"), Err(RefusalReason::Held));

        fleet.forge.set_labels(&at_rejection);
        fleet.crew_a_ends("rejected");
        fleet.tick();
        assert_eq!(fleet.last_release(), "verdict", "{at_rejection:?}");
        assert!(!fleet.forge.wrote(), "{at_rejection:?}");
        assert_eq!(fleet.forge.drawn(), Some(next));
        assert!(fleet.crew_b("doctor", "base-1").is_ok(), "{at_rejection:?}");
    }
}

/// Every other outcome is released by the step's end, before any settle.
#[test]
#[serial]
#[serial(loom_config_env)]
fn other_outcomes_do_not_wait_for_the_settle() {
    let fleet = Fleet::new(&["loom:pr"], "false");
    fleet.crew_a_ends("requeued");
    assert_eq!(fleet.server.wait_for(proto::RELEASE_PATH, 1).len(), 1);
    fleet.tick();
    assert!(!fleet.forge.wrote());
}

#[test]
#[serial]
#[serial(loom_config_env)]
fn held_prs_keep_the_conflict_passs_handling() {
    for (hold, after) in [
        ("loom:operator", vec!["loom:pr", "loom:operator", "loom:merge-conflict"]),
        ("loom:sequenced", vec!["loom:pr", "loom:sequenced", "loom:merge-conflict"]),
        ("loom:blocked", vec!["loom:pr", "loom:blocked"]),
        ("loom:frozen", vec!["loom:pr", "loom:frozen"]),
    ] {
        let fleet = Fleet::new(&["loom:pr", hold], "false");
        fleet.crew_a_ends("rejected");
        fleet.tick();
        assert_eq!(fleet.forge.labels(), labels(&after), "{hold}");
        assert!(fleet.forge.comments().is_empty(), "{hold}");
        assert_eq!(fleet.last_release(), CI_WAIT_OUTCOME, "{hold}");
    }
}

/// With the conflict pass switched off nothing is written and the release is
/// what it was.
#[test]
#[serial]
#[serial(loom_config_env)]
fn the_conflict_passs_kill_switch_covers_this_path() {
    let _off = EnvGuard::set(REVIEW_CONFLICT_ENABLED_ENV, "0");
    let fleet = Fleet::new(&["loom:pr"], "false");
    fleet.crew_a_ends("rejected");
    fleet.tick();
    assert!(!fleet.forge.wrote());
    assert_eq!(fleet.last_release(), "verdict");
}

/// The host's own ledger agrees with the captain: a wait, not a failed run.
#[test]
#[serial]
#[serial(loom_config_env)]
fn the_local_ledger_records_a_wait_for_the_conflict() {
    let fleet = Fleet::new(&["loom:pr"], "false");
    fleet.crew_a_ends("rejected");
    fleet.tick();
    let now = chrono::Utc::now();
    let cooling = fleet.registry.lock().unwrap().step_cooldowns(now);
    assert_eq!(
        cooling.cause(PR, StepRole::ChampionMerge),
        Some(crate::step_dispatch::outcome_ledger::CooldownCause::Noop)
    );
    assert!(!cooling.is_cooling(PR, StepRole::Doctor, now));
}

/// Writes keep failing well past one hold's length: every retry renews it.
#[test]
#[serial]
#[serial(loom_config_env)]
fn the_hold_stands_for_as_long_as_the_transition_keeps_failing() {
    let fleet = Fleet::new(&["loom:pr"], "false");
    fleet.forge.put("edits_fail", "");
    fleet.crew_a_ends("rejected");
    fleet.tick();
    for minute in 1..=8 {
        fleet.captain.pass(MINUTE);
        fleet.tick();
        assert_eq!(fleet.crew_b(MERGE, "base-1"), Err(RefusalReason::Held), "{minute}");
    }
}

#[test]
#[serial]
#[serial(loom_config_env)]
fn a_hold_applied_during_settlement_stops_the_relabel() {
    let fleet = Fleet::new(&["loom:pr"], "false");
    fleet.forge.put("freeze_on_read", "");
    fleet.crew_a_ends("rejected");
    fleet.tick();
    assert_eq!(fleet.forge.labels(), labels(&["loom:pr", "loom:frozen"]));
    assert!(!fleet.forge.wrote(), "{}", fleet.forge.get("calls"));
}

#[test]
#[serial]
#[serial(loom_config_env)]
fn the_pass_and_a_settlement_racing_post_one_flag() {
    let fleet = Fleet::new(&["loom:pr"], "false");
    fleet.forge.put("rendezvous", "");
    std::thread::scope(|s| {
        s.spawn(|| reconcile_review_conflicts(&fleet.gh, &fleet.root));
        s.spawn(|| route_rejected(&fleet.gh, &fleet.root, PR));
    });
    assert_eq!(fleet.forge.comments().len(), 1, "{}", fleet.forge.get("calls"));
    assert_eq!(fleet.forge.labels(), labels(&ROUTED));
}

#[test]
#[serial]
#[serial(loom_config_env)]
fn a_flag_lock_that_cannot_be_created_does_not_stop_the_flag() {
    let fleet = Fleet::new(&["loom:pr"], "false");
    fleet.forge.put("no_refs", "");
    reconcile_review_conflicts(&fleet.gh, &fleet.root);
    assert_eq!(fleet.forge.comments().len(), 1, "{}", fleet.forge.get("calls"));
    assert_eq!(fleet.forge.labels(), labels(&ROUTED));
}

/// Mergeability goes back to `UNKNOWN` while the thread is read: nothing is
/// written, and the PR is asked about again.
#[test]
#[serial]
#[serial(loom_config_env)]
fn an_unknown_that_appears_during_settlement_stops_the_flag() {
    let fleet = Fleet::new(&["loom:pr"], "false");
    fleet.forge.put("null_on_read", "");
    fleet.crew_a_ends("rejected");
    fleet.tick();
    assert!(!fleet.forge.wrote(), "{}", fleet.forge.get("calls"));
    assert_eq!(fleet.forge.labels(), labels(&["loom:pr"]));
    assert!(has_unsettled(&fleet.root));
    assert_eq!(fleet.last_release(), CONFLICT_HOLD_OUTCOME);
}

#[test]
#[serial]
#[serial(loom_config_env)]
fn a_requeue_during_settlement_stops_the_flag() {
    let fleet = Fleet::new(&["loom:pr"], "false");
    fleet.forge.put("rereview_on_read", "");
    fleet.crew_a_ends("rejected");
    fleet.tick();
    assert!(!fleet.forge.wrote(), "{}", fleet.forge.get("calls"));
    assert_eq!(fleet.forge.labels(), labels(&["loom:review-requested"]));
}

/// Routing that succeeds late in the conflict hold starts its own five
/// minutes, so a crew with an older listing is still refused.
#[test]
#[serial]
#[serial(loom_config_env)]
fn a_late_routing_holds_stale_listings_past_the_first_expiry() {
    let fleet = Fleet::new(&["loom:pr"], "null");
    fleet.crew_a_ends("rejected");
    fleet.tick();
    fleet.captain.pass(299);
    fleet.forge.put("mergeable", "false");
    fleet.tick();
    assert_eq!(fleet.forge.labels(), labels(&ROUTED));
    assert_eq!(fleet.last_release(), "ci_wait");
    for pass in [2, 297] {
        fleet.captain.pass(pass);
        assert_eq!(fleet.crew_b(MERGE, "base-1"), Err(RefusalReason::Held), "{pass}");
    }
    fleet.captain.pass(1);
    assert!(fleet.crew_b(MERGE, "base-1").is_ok());
}

#[test]
#[serial]
#[serial(loom_config_env)]
fn a_recovery_ends_this_hosts_own_wait() {
    let fleet = Fleet::new(&["loom:pr"], "null");
    fleet.crew_a_ends("rejected");
    fleet.tick();
    let cooling = || {
        let now = chrono::Utc::now();
        let registry = fleet.registry.lock().unwrap();
        registry
            .step_cooldowns(now)
            .is_cooling(PR, StepRole::ChampionMerge, now)
    };
    assert!(cooling());
    fleet.forge.put("mergeable", "true");
    fleet.tick();
    assert!(!cooling());
}

/// A permission probe that cannot answer refuses the write, and is asked again.
#[test]
#[serial]
#[serial(loom_config_env)]
fn an_unverifiable_permission_is_retried_until_it_answers() {
    let fleet = Fleet::new(&["loom:pr"], "false");
    let script = std::fs::read_to_string(&fleet.gh).unwrap();
    let down = fleet.forge.path("probe_down");
    let failing = format!(
        "#!/bin/sh\nif [ -e '{}' ] && [ \"$2\" = 'repos/{}' ]; then echo 'HTTP 502' >&2; exit 1; fi",
        down.display(),
        fleet.repo
    );
    std::fs::write(&fleet.gh, script.replacen("#!/bin/sh", &failing, 1)).unwrap();
    // Drops the cached answer, so the next gate really probes.
    let forget = || {
        use crate::write_scope::probe;
        let dir = crate::credential_preflight::gh_config_dir_for_root(&fleet.root);
        let key = probe::cache_key(dir.as_deref(), &probe::CacheScope::GitHub, &fleet.repo);
        let _ = std::fs::remove_file(probe::cache_dir().join(format!("{}.json", key.unwrap())));
        probe::clear_memory();
    };

    fleet.crew_a_ends("rejected");
    fleet.forge.put("probe_down", "");
    forget();
    fleet.tick();
    assert!(!fleet.forge.wrote(), "{}", fleet.forge.get("calls"));
    assert_eq!(fleet.last_release(), CONFLICT_HOLD_OUTCOME);
    assert!(has_unsettled(&fleet.root));

    std::fs::remove_file(down).unwrap();
    forget();
    fleet.tick();
    assert_eq!(fleet.forge.labels(), labels(&ROUTED));
}

#[test]
#[serial]
#[serial(loom_config_env)]
fn one_flag_is_posted_when_the_ref_lock_is_denied_to_both_callers() {
    let fleet = Fleet::new(&["loom:pr"], "false");
    fleet.forge.put("no_refs", "");
    fleet.forge.put("rendezvous", "");
    std::thread::scope(|s| {
        s.spawn(|| reconcile_review_conflicts(&fleet.gh, &fleet.root));
        s.spawn(|| route_rejected(&fleet.gh, &fleet.root, PR));
    });
    assert_eq!(fleet.forge.comments().len(), 1, "{}", fleet.forge.get("calls"));
    assert_eq!(fleet.forge.labels(), labels(&ROUTED));
}

#[test]
#[serial]
#[serial(loom_config_env)]
fn only_the_owning_host_may_renew_or_lift_a_conflict_hold() {
    let fleet = Fleet::new(&["loom:pr"], "null");
    fleet.crew_a_ends("rejected");
    fleet.tick();
    let release = fleet.server.requests_to(proto::RELEASE_PATH);
    let id = release.last().unwrap()["assignment_id"]
        .as_str()
        .unwrap()
        .to_string();
    let send = |host: &str, outcome: &str| {
        let mut table = fleet.captain.table.lock().unwrap();
        table.release_outcome(fleet.captain.at(), host, &id, outcome)
    };
    fleet.captain.pass(MINUTE);
    for outcome in ["verdict", "ci_wait", CONFLICT_HOLD_OUTCOME] {
        assert!(!send(CREW_B, outcome), "{outcome}");
    }
    assert_eq!(fleet.crew_b(MERGE, "base-1"), Err(RefusalReason::Held));
    // Nothing of crew B's renewed it: it lapses on its first window.
    let owner = crate::host_identity::host_identity();
    assert!(send(&owner, "verdict"));
    assert!(fleet.crew_b(MERGE, "base-1").is_ok());
}

/// The forge refuses the first comment or label edit, and the PR moves on
/// while the credential is re-minted: the second attempt writes nothing.
#[test]
#[serial]
#[serial(loom_config_env)]
fn a_retried_write_rechecks_the_pr_first() {
    for refused in ["refuse_comment", "refuse_edit"] {
        for (file, moved) in [
            ("mergeable", "true"),
            ("head", NEXT_HEAD),
            ("labels", "loom:pr\nloom:review-requested\n"),
        ] {
            let fleet = Fleet::new(&["loom:pr"], "false");
            fleet.forge.put(refused, "");
            let path = fleet.forge.path(file);
            set_test_refresh(Some(Box::new(move |_| {
                std::fs::write(&path, moved).unwrap();
                true
            })));
            let found = route_rejected(&fleet.gh, &fleet.root, PR);
            set_test_refresh(None);
            let case = format!("{refused}, {file} moved");
            assert_eq!(found, RejectedPr::Unsettled, "{case}");
            assert!(fleet.forge.labels().contains("loom:pr"), "{case}");
            assert!(!fleet.forge.labels().contains("loom:changes-requested"), "{case}");
            let verb = if refused == "refuse_edit" {
                "pr edit"
            } else {
                "pr comment"
            };
            let calls = fleet.forge.get("calls");
            let attempts = calls.lines().filter(|l| l.starts_with(verb)).count();
            assert_eq!(attempts, 1, "{case}: {calls}");
        }
    }
}

/// The pass routes the conflict before crew A's settle gets to it, at the
/// first tick or a later one: a crew whose draw predates the labels is still
/// refused.
#[test]
#[serial]
#[serial(loom_config_env)]
fn a_conflict_a_peer_routed_first_keeps_the_hold() {
    for asked_before in [false, true] {
        let fleet = Fleet::new(&["loom:pr"], "null");
        fleet.crew_a_ends("rejected");
        if asked_before {
            fleet.tick();
            fleet.captain.pass(5 * MINUTE - 1);
        }
        fleet.forge.put("mergeable", "false");
        assert_eq!(reconcile_review_conflicts(&fleet.gh, &fleet.root).flagged, 1);
        fleet.tick();
        assert_eq!(fleet.last_release(), "ci_wait", "asked before: {asked_before}");
        fleet.captain.pass(2);
        assert_eq!(fleet.crew_b(MERGE, "base-1"), Err(RefusalReason::Held));
        assert!(!has_unsettled(&fleet.root));
        assert_eq!(fleet.forge.comments().len(), 1);
    }
}

/// Leaving `loom:pr` for anything but this conflict is still progress.
#[test]
#[serial]
#[serial(loom_config_env)]
fn an_unrelated_transition_is_still_released_as_progress() {
    for (now, mergeable) in [
        (&["loom:changes-requested"][..], "false"),
        (&ROUTED[..], "true"),
        (&["loom:review-requested"][..], "false"),
    ] {
        let fleet = Fleet::new(&["loom:pr"], mergeable);
        fleet.crew_a_ends("rejected");
        fleet.forge.set_labels(now);
        fleet.tick();
        assert_eq!(fleet.last_release(), "verdict", "{now:?} {mergeable}");
    }
}
