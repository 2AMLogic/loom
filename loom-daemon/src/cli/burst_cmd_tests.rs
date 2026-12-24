//! `loom-daemon burst` (#17557) against a compiled-store fixture: the
//! captain gate's three outcomes, the definition's refusals, the two status
//! formats, and the proof that no verb touches the store or a rendered tier.
//!
//! The store is the in-memory forge the fleet-store tests use, fetched into a
//! temp cache through the production reader, so the definition a test sees is
//! the one `burst` would read. The clock is the `now` each call is given.

#![allow(clippy::unwrap_used)]

use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::TimeZone as _;
use serde_json::{json, Value};
use tempfile::TempDir;

use super::*;
use crate::fleet_burst::Event;
use crate::fleet_captain::resolve_gate;
use crate::fleet_store::render::{self, Drift, RepoTarget};
use crate::fleet_store::test_support::{location, sample_compiled, FakeForge};
use crate::fleet_store::FLEET_JSON_PATH;

const CAPTAIN: &str = "loom-worker-1";

/// `hh:mm` UTC on the test day.
fn at(hour: u32, minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 21, hour, minute, 0).unwrap()
}

/// A fleet: its store on a fake forge, this host's snapshot cache of it, the
/// captain's loom dir, and a checkout root the per-repo tier renders into.
struct Fleet {
    tmp: TempDir,
    forge: FakeForge,
}

impl Fleet {
    /// A store whose `fleet.json` is the sample document, one cloned repo
    /// with a per-repo tier, and `burst` when given.
    fn new(burst: Option<Value>) -> Self {
        let tmp = TempDir::new().unwrap();
        let mut doc = sample_compiled();
        doc["root"] = json!(tmp.path().join("src"));
        doc["repos"][0]["config"] = json!({"autonomous": {"model": "baseline"}});
        if let Some(burst) = burst {
            doc["burst"] = burst;
        }
        let files: BTreeMap<String, String> =
            [(FLEET_JSON_PATH.to_string(), serde_json::to_string_pretty(&doc).unwrap())].into();
        std::fs::create_dir_all(tmp.path().join("src/app/.git")).unwrap();
        Self {
            tmp,
            forge: FakeForge::new(files),
        }
    }

    /// A one-hour default and a two-hour maximum.
    fn defined() -> Self {
        Self::new(Some(json!({
            "overlay": {"autonomous": {"model": "strong"}},
            "default_hours": 1,
            "max_hours": 2
        })))
    }

    fn cache(&self) -> PathBuf {
        self.tmp.path().join("cache")
    }

    fn loom_dir(&self) -> PathBuf {
        self.tmp.path().join("loom")
    }

    fn ledger(&self) -> Ledger {
        Ledger::new(fleet_burst::ledger_dir(&self.loom_dir(), &location()).unwrap())
    }

    /// The store as this host reads it now, through the production fetch.
    fn snapshot(&self) -> fetch::Snapshot {
        fetch::load(&self.forge, &self.cache(), &location(), Policy::AllowStale, Utc::now())
            .unwrap()
            .snapshot
    }

    fn definition(&self) -> Defined {
        defined_in(&self.snapshot())
    }

    /// The per-repo tier the store renders for the one cloned repo.
    fn repo_target(&self) -> RepoTarget {
        let cloned = |path: &Path| path.join(".git").exists();
        let mut targets = render::repo_targets(&self.snapshot(), self.tmp.path(), &cloned).unwrap();
        assert_eq!(targets.len(), 1);
        targets.remove(0)
    }

    /// Run `command` at `now` as `host`, with `captain` the configured one.
    fn run_as(
        &self,
        captain: Option<&str>,
        host: &str,
        command: &BurstCommand,
        now: DateTime<Utc>,
    ) -> Reply {
        let defined = || self.definition();
        let site = Site {
            gate: resolve_gate(captain, host),
            host_id: host,
            ledger: Some(self.ledger()),
            defined: &defined,
        };
        execute(command, &site, now)
    }

    /// Run `command` at `now` on the captain.
    fn run(&self, command: &BurstCommand, now: DateTime<Utc>) -> Reply {
        self.run_as(Some(CAPTAIN), CAPTAIN, command, now)
    }

    /// Every file under the fixture, relative, sorted: what exists on disk.
    fn files(&self) -> Vec<String> {
        fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, root, out);
                } else {
                    out.push(path.strip_prefix(root).unwrap().display().to_string());
                }
            }
        }
        let mut out = Vec::new();
        walk(self.tmp.path(), self.tmp.path(), &mut out);
        out.sort();
        out
    }
}

fn on(hours: Option<f64>, by: Option<&str>, reason: &str) -> BurstCommand {
    BurstCommand::On {
        hours: hours.map(|h| definition::hours(h).unwrap()),
        reason: reason.to_string(),
        by: by.map(str::to_string),
    }
}

fn off(by: Option<&str>, reason: &str) -> BurstCommand {
    BurstCommand::Off {
        reason: reason.to_string(),
        by: by.map(str::to_string),
    }
}

const STATUS: BurstCommand = BurstCommand::Status { json: false };
const STATUS_JSON: BurstCommand = BurstCommand::Status { json: true };

/// Both status formats at `now`: the text, and the JSON parsed. Asserts they
/// agree on the active state, the start, the absolute deadline, who started
/// it and why.
fn both_statuses(fleet: &Fleet, now: DateTime<Utc>) -> (String, Value) {
    let text = fleet.run(&STATUS, now);
    let json = fleet.run(&STATUS_JSON, now);
    assert_eq!((text.code, json.code), (0, 0), "{} / {}", text.stderr, json.stderr);
    let parsed: Value = serde_json::from_str(&json.stdout).unwrap();
    let active = parsed["active"].as_bool().unwrap();
    let first = text.stdout.lines().next().unwrap();
    assert_eq!(
        first,
        if active {
            "burst: active"
        } else {
            "burst: inactive"
        }
    );
    let interval = if active {
        assert!(parsed["last_ended"].is_null());
        &parsed["interval"]
    } else {
        assert!(parsed["interval"].is_null());
        &parsed["last_ended"]
    };
    if !interval.is_null() {
        let field = |key: &str| interval[key].as_str().unwrap().to_string();
        let (started, until) = (field("started_at"), field("until"));
        let line = |label: &str| {
            text.stdout
                .lines()
                .find_map(|l| l.trim_start().strip_prefix(label))
                .unwrap_or_else(|| panic!("no `{label}` line in:\n{}", text.stdout))
                .trim()
                .to_string()
        };
        if active {
            assert_eq!(line("started"), started);
            assert!(line("until").starts_with(&format!("{until} (")), "{}", text.stdout);
        } else {
            assert_eq!(line("last"), format!("{started} to {until}"));
        }
        assert_eq!(line("by"), format!("{} ({})", field("by"), field("source")));
        assert_eq!(line("reason"), field("reason"));
    }
    (text.stdout, parsed)
}

#[test]
fn on_starts_one_interval_and_both_status_formats_report_the_same_deadline() {
    let fleet = Fleet::defined();
    let started = fleet.run(&on(None, Some("alice"), "use the weekly quota"), at(9, 0));
    assert_eq!(started.code, 0, "{}", started.stderr);
    assert_eq!(
        started.stdout,
        "burst started: active until 2026-12-21T10:00:00Z (1h), by alice: use the weekly quota"
    );
    assert_eq!(started.recorded.len(), 1);

    let (text, json) = both_statuses(&fleet, at(9, 18));
    assert_eq!(json["active"], true);
    assert_eq!(json["interval"]["started_at"], "2026-12-21T09:00:00Z");
    assert_eq!(json["interval"]["until"], "2026-12-21T10:00:00Z");
    assert_eq!(json["interval"]["by"], "alice");
    assert_eq!(json["interval"]["reason"], "use the weekly quota");
    assert!(text.contains("until     2026-12-21T10:00:00Z (42m left)"), "{text}");

    // `--by` defaults to this host; `--hours` is used as given.
    let other = Fleet::defined();
    let reply = other.run(&on(Some(1.5), None, "ninety minutes"), at(9, 0));
    assert!(reply
        .stdout
        .contains("until 2026-12-21T10:30:00Z (1h30m), by loom-worker-1"));
}

#[test]
fn a_second_on_extends_and_the_formats_still_agree() {
    let fleet = Fleet::defined();
    fleet.run(&on(None, Some("alice"), "quota"), at(9, 0));
    let extended = fleet.run(&on(None, Some("bob"), "builds still queued"), at(9, 30));
    assert_eq!(extended.code, 0, "{}", extended.stderr);
    assert_eq!(
        extended.stdout,
        "burst extended: active until 2026-12-21T10:30:00Z (was 2026-12-21T10:00:00Z), started \
         2026-12-21T09:00:00Z"
    );
    let (text, json) = both_statuses(&fleet, at(9, 31));
    assert_eq!(json["interval"]["until"], "2026-12-21T10:30:00Z");
    assert_eq!(json["interval"]["by"], "alice", "who started it");
    assert_eq!(json["interval"]["extensions"][0]["by"], "bob");
    assert_eq!(json["interval"]["extensions"][0]["previous_until"], "2026-12-21T10:00:00Z");
    assert!(
        text.contains(
            "extended  2026-12-21T09:30:00Z by bob (manual), from 2026-12-21T10:00:00Z: builds \
             still queued"
        ),
        "{text}"
    );
}

#[test]
fn a_request_past_the_maximum_is_refused_and_the_deadline_stands() {
    let fleet = Fleet::defined();
    fleet.run(&on(None, Some("alice"), "quota"), at(9, 0));
    // To the two-hour maximum: accepted.
    assert_eq!(
        fleet
            .run(&on(Some(1.5), Some("alice"), "to the limit"), at(9, 30))
            .code,
        0
    );

    let refused = fleet.run(&on(Some(2.0), Some("alice"), "a bit more"), at(9, 45));
    assert_eq!(refused.code, EX_REFUSED);
    assert!(refused.stdout.is_empty());
    assert_eq!(
        refused.stderr,
        "burst on refused: ending 2h from now would make this burst 2h45m long, and the store \
         allows 2h. It may run until 2026-12-21T11:00:00Z at the latest. The burst still ends at \
         2026-12-21T11:00:00Z."
    );
    assert_eq!(refused.recorded.len(), 1);
    assert_eq!(refused.recorded[0].event, Event::Refused);

    let (_, json) = both_statuses(&fleet, at(9, 46));
    assert_eq!(json["interval"]["started_at"], "2026-12-21T09:00:00Z");
    assert_eq!(json["interval"]["until"], "2026-12-21T11:00:00Z");
    assert_eq!(json["interval"]["extensions"].as_array().unwrap().len(), 1);

    // A start over the maximum, and an `on` that would not move the deadline.
    let fresh = Fleet::defined();
    let too_long = fresh.run(&on(Some(3.0), None, "all day"), at(9, 0));
    assert_eq!(too_long.code, EX_REFUSED);
    assert_eq!(
        too_long.stderr,
        "burst on refused: 3h is longer than the 2h the store allows. No burst is active."
    );
    let earlier = fleet.run(&on(Some(0.5), None, "shorter"), at(9, 50));
    assert_eq!(earlier.code, EX_REFUSED);
    assert!(
        earlier.stderr.contains("would not move the deadline later"),
        "{}",
        earlier.stderr
    );
    assert!(earlier
        .stderr
        .ends_with("The burst still ends at 2026-12-21T11:00:00Z."));
}

#[test]
fn off_ends_the_interval_and_expiry_ends_it_with_no_command() {
    let fleet = Fleet::defined();
    fleet.run(&on(None, Some("alice"), "quota"), at(9, 0));
    let stopped = fleet.run(&off(Some("bob"), "pools are busy"), at(9, 20));
    assert_eq!(stopped.code, 0, "{}", stopped.stderr);
    assert_eq!(
        stopped.stdout,
        "burst stopped: it began 2026-12-21T09:00:00Z and was due to end 2026-12-21T10:00:00Z"
    );
    let (text, json) = both_statuses(&fleet, at(9, 21));
    assert_eq!(json["active"], false);
    assert_eq!(json["last_ended"]["ended"]["cause"], "stopped");
    assert!(text.contains("stopped   2026-12-21T09:20:00Z by bob (manual): pools are busy"));

    // With nothing running, `off` ends nothing and says so.
    let again = fleet.run(&off(None, "twice"), at(9, 22));
    assert_eq!((again.code, again.stdout.as_str()), (0, "burst is not active: nothing to end"));
    assert!(again.recorded.is_empty());

    // A second interval is left alone and is over at exactly its deadline.
    fleet.run(&on(None, Some("alice"), "afternoon"), at(13, 0));
    assert_eq!(both_statuses(&fleet, at(13, 59)).1["active"], true);
    let (text, json) = both_statuses(&fleet, at(14, 0));
    assert_eq!(json["active"], false);
    assert_eq!(json["last_ended"]["ended"]["cause"], "expired");
    assert_eq!(json["last_ended"]["ended"]["at"], "2026-12-21T14:00:00Z");
    assert!(text.contains("expired   2026-12-21T14:00:00Z"), "{text}");
    // Reading it again, in either format, adds no second expiry.
    both_statuses(&fleet, at(15, 0));
    let expiries = fleet
        .ledger()
        .history()
        .unwrap()
        .iter()
        .filter(|r| r.event == Event::Expired)
        .count();
    assert_eq!(expiries, 1);
}

#[test]
fn another_host_cannot_start_stop_or_read_an_interval_of_its_own() {
    let fleet = Fleet::defined();
    let before = fleet.files();
    for command in [
        on(None, Some("mallory"), "mine"),
        off(None, "stop"),
        STATUS,
        STATUS_JSON,
    ] {
        let reply = fleet.run_as(Some(CAPTAIN), "loom-worker-2", &command, at(9, 0));
        assert_eq!(reply.code, EX_NOT_CAPTAIN);
        assert!(reply.stdout.is_empty());
        assert!(
            reply
                .stderr
                .contains("this host (loom-worker-2) is not the fleet captain")
                && reply.stderr.contains("loom-worker-1"),
            "{}",
            reply.stderr
        );
        // Nothing is written here: the only trace is a span-only refusal.
        for record in &reply.recorded {
            assert_eq!((record.seq, record.refusal), (0, Some(Refusal::NotCaptain)));
            assert_eq!(record.interval, None);
        }
    }
    assert_eq!(fleet.files(), before, "no ledger, no state, on the other host");
    assert!(!fleet.ledger().history_path().exists());

    // The captain's own interval is the only one, and the other host still
    // cannot end it.
    fleet.run(&on(None, Some("alice"), "quota"), at(9, 0));
    let reply = fleet.run_as(Some(CAPTAIN), "loom-worker-2", &off(None, "stop"), at(9, 10));
    assert_eq!(reply.code, EX_NOT_CAPTAIN);
    assert_eq!(both_statuses(&fleet, at(9, 11)).1["active"], true);
}

#[test]
fn with_no_captain_configured_a_start_says_so_and_nothing_starts() {
    let fleet = Fleet::defined();
    let before = fleet.files();
    for captain in [None, Some("  ")] {
        let reply = fleet.run_as(captain, CAPTAIN, &on(None, None, "quota"), at(9, 0));
        assert_eq!(reply.code, EX_NO_CAPTAIN);
        assert_eq!(
            reply.stderr,
            "burst on refused: no fleet captain is configured (`fleet.captain`): no host owns a \
             burst, so none is active."
        );
        assert_eq!(reply.recorded[0].refusal, Some(Refusal::NoCaptain));
    }
    assert_eq!(fleet.run_as(None, CAPTAIN, &STATUS, at(9, 0)).code, EX_NO_CAPTAIN);
    assert_eq!(fleet.files(), before);
    // Once a captain is named, it finds the fleet with no interval.
    assert_eq!(both_statuses(&fleet, at(9, 5)).1["active"], false);
    assert!(fleet.ledger().history().unwrap().is_empty());
}

#[test]
fn without_a_definition_every_verb_refuses_and_nothing_changes() {
    let fleet = Fleet::new(None);
    let target = fleet.repo_target();
    render::write(&target.target().unwrap(), "stamp").unwrap();
    let rendered = std::fs::read(&target.path).unwrap();

    for (verb, command) in [
        ("on", on(Some(1.0), None, "quota")),
        ("off", off(None, "stop")),
        ("status", STATUS),
        ("status", STATUS_JSON),
    ] {
        let reply = fleet.run(&command, at(9, 0));
        assert_eq!(reply.code, EX_REFUSED, "{verb}");
        assert!(reply.stdout.is_empty());
        assert!(
            reply.stderr.starts_with(&format!(
                "burst {verb} refused: the fleet store defines no burst (no `burst` block in \
                 fleet.json)"
            )),
            "{}",
            reply.stderr
        );
    }
    // No interval, before or after; only the refused start is in the history.
    let history = fleet.ledger().history().unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(
        (history[0].event, history[0].refusal, history[0].interval.as_ref()),
        (Event::Refused, Some(Refusal::NoDefinition), None)
    );
    assert!(!fleet.ledger().status(at(9, 1)).unwrap().status.active);
    // The rendered per-repo config is byte-identical and still in sync.
    assert_eq!(std::fs::read(&target.path).unwrap(), rendered);
    assert_eq!(render::repo_drift(&fleet.repo_target()), Drift::InSync);
}

#[test]
fn a_malformed_definition_and_a_missing_store_are_refused_too() {
    let fleet = Fleet::new(Some(json!({"overlay": {}, "default_hours": 5, "max_hours": 2})));
    let reply = fleet.run(&on(None, None, "quota"), at(9, 0));
    assert_eq!(reply.code, EX_REFUSED);
    assert!(
        reply
            .stderr
            .contains("burst definition is not usable: `burst.default_hours` is longer than"),
        "{}",
        reply.stderr
    );
    assert_eq!(reply.recorded[0].refusal, Some(Refusal::InvalidDefinition));
    assert_eq!(fleet.run(&STATUS, at(9, 1)).code, EX_REFUSED);

    // No fleet store at all: no definition, and no ledger to write to.
    let before = fleet.files();
    let defined = || -> Defined { panic!("no store to read") };
    let site = Site {
        gate: resolve_gate(Some(CAPTAIN), CAPTAIN),
        host_id: CAPTAIN,
        ledger: None,
        defined: &defined,
    };
    for command in [on(None, None, "quota"), off(None, "stop"), STATUS] {
        let reply = execute(&command, &site, at(9, 0));
        assert_eq!(reply.code, EX_REFUSED);
        assert!(reply.stderr.contains("no fleet store is configured"), "{}", reply.stderr);
        assert!(reply.recorded.is_empty());
    }
    assert_eq!(fleet.files(), before);
}

#[test]
fn starting_and_stopping_write_no_store_commit_and_leave_the_rendered_repo_config_alone() {
    let fleet = Fleet::defined();
    // Render the per-repo tier as the fleet sync would, then pin everything
    // a burst must not touch: the store's commit, this host's snapshot of it,
    // the render target and the bytes on disk.
    let target = fleet.repo_target();
    render::write(&target.target().unwrap(), "stamp").unwrap();
    let commit = fleet.forge.commit();
    let manifest_commit = fleet.snapshot().manifest.commit;
    let rendered = std::fs::read(&target.path).unwrap();
    let before = fleet.files();

    assert_eq!(fleet.run(&on(None, Some("alice"), "quota"), at(9, 0)).code, 0);
    assert_eq!(
        fleet
            .run(&on(Some(1.0), Some("alice"), "more"), at(9, 30))
            .code,
        0
    );
    assert_eq!(both_statuses(&fleet, at(9, 31)).1["active"], true);
    assert_eq!(fleet.run(&off(Some("alice"), "done"), at(9, 40)).code, 0);
    assert_eq!(fleet.run(&on(None, Some("alice"), "again"), at(11, 0)).code, 0);
    assert_eq!(both_statuses(&fleet, at(12, 0)).1["active"], false);

    // The store: the same commit, and only ever read.
    assert_eq!(fleet.forge.commit(), commit);
    assert_eq!(fleet.snapshot().manifest.commit, manifest_commit);
    assert!(fleet
        .forge
        .calls
        .borrow()
        .iter()
        .all(|path| path.starts_with("repos/acme/fleet/")));
    // The rendered tier: the same target, the same bytes, still in sync, and
    // it holds the baseline value, not the overlay's.
    assert_eq!(fleet.repo_target(), target);
    assert_eq!(std::fs::read(&target.path).unwrap(), rendered);
    assert_eq!(render::repo_drift(&target), Drift::InSync);
    assert!(String::from_utf8(rendered).unwrap().contains("baseline"));
    // The only new files anywhere are the captain's ledger.
    let new: Vec<String> = fleet
        .files()
        .into_iter()
        .filter(|f| !before.contains(f))
        .collect();
    assert_eq!(
        new,
        [
            "loom/fleet-burst/acme/fleet/history.jsonl",
            "loom/fleet-burst/acme/fleet/history.lock"
        ]
    );
}

#[test]
fn a_running_burst_is_seen_and_ended_without_asking_the_store() {
    let fleet = Fleet::defined();
    fleet.run(&on(None, Some("alice"), "quota"), at(9, 0));

    // The store is gone (unreachable, no cache) for the rest of the test.
    let asked = Cell::new(0);
    let defined = || {
        asked.set(asked.get() + 1);
        Defined::Unreadable("cannot read the fleet store: network is unreachable".to_string())
    };
    let site = Site {
        gate: resolve_gate(Some(CAPTAIN), CAPTAIN),
        host_id: CAPTAIN,
        ledger: Some(fleet.ledger()),
        defined: &defined,
    };
    let seen = execute(&STATUS_JSON, &site, at(9, 10));
    assert_eq!(seen.code, 0, "{}", seen.stderr);
    assert_eq!(serde_json::from_str::<Value>(&seen.stdout).unwrap()["active"], true);
    let stopped = execute(&off(Some("bob"), "store is down"), &site, at(9, 15));
    assert_eq!(stopped.code, 0, "{}", stopped.stderr);
    assert_eq!(asked.get(), 0, "neither needed the definition");
    assert!(!fleet.ledger().status(at(9, 16)).unwrap().status.active);

    // With nothing running the definition decides the answer, so an
    // unreadable store is an error, never a guess; `on` is never guessed.
    for command in [STATUS, off(None, "again"), on(None, None, "restart")] {
        let reply = execute(&command, &site, at(9, 20));
        assert_eq!(reply.code, EX_USAGE);
        assert!(reply.stderr.contains("cannot read the fleet store"), "{}", reply.stderr);
    }
    assert_eq!(asked.get(), 3);
    assert_eq!(fleet.ledger().history().unwrap().len(), 2, "started, stopped, nothing else");

    // An expiry found on the way to such an error is written down once, and
    // is still handed back for export.
    fleet.run(&on(None, Some("alice"), "afternoon"), at(13, 0));
    let late = execute(&STATUS, &site, at(14, 30));
    assert_eq!(late.code, EX_USAGE);
    assert_eq!(late.recorded.iter().map(|r| r.event).collect::<Vec<_>>(), vec![Event::Expired]);
    assert!(execute(&off(None, "late"), &site, at(14, 31))
        .recorded
        .is_empty());
}

#[test]
fn who_and_why_must_be_usable_before_anything_is_recorded() {
    let fleet = Fleet::defined();
    for (command, names) in [
        (on(None, Some("alice"), "  "), "--reason must not be empty"),
        (on(None, Some("al\nice"), "quota"), "--by must be one line"),
        (off(Some(""), "stop"), "--by must not be empty"),
    ] {
        let reply = fleet.run(&command, at(9, 0));
        assert_eq!(reply.code, EX_USAGE);
        assert!(reply.stderr.contains(names), "{}", reply.stderr);
    }
    assert!(!fleet.ledger().history_path().exists());
}

mod parsing {
    use super::*;
    use crate::cli::whole_cli_parse::try_parse_cli;
    use crate::cli::Commands;

    fn parse(args: &[&str]) -> Result<BurstArgs, String> {
        let argv: Vec<&str> = ["loom-daemon", "burst"]
            .iter()
            .chain(args)
            .copied()
            .collect();
        match try_parse_cli(&argv).map(|cli| cli.command) {
            Ok(Some(Commands::Burst(args))) => Ok(args),
            Ok(_) => Err("parsed as another command".to_string()),
            Err(e) => Err(e.to_string()),
        }
    }

    #[test]
    fn the_three_verbs_parse_as_documented() {
        let args = parse(&["on", "--hours", "1.5", "--reason", "quota", "--by", "alice"]).unwrap();
        assert_eq!(args.workspace, ".");
        assert!(!args.offline);
        let BurstCommand::On { hours, reason, by } = args.command else {
            panic!("not `on`");
        };
        assert_eq!(hours, Some(Duration::minutes(90)));
        assert_eq!((reason.as_str(), by.as_deref()), ("quota", Some("alice")));

        let args = parse(&["on", "--reason", "quota"]).unwrap();
        assert!(matches!(
            args.command,
            BurstCommand::On {
                hours: None,
                by: None,
                ..
            }
        ));
        let args = parse(&["off", "--reason", "done", "--offline", "--workspace", "/w"]).unwrap();
        assert!(args.offline && args.workspace == "/w");
        assert!(matches!(args.command, BurstCommand::Off { .. }));
        assert!(matches!(
            parse(&["status"]).unwrap().command,
            BurstCommand::Status { json: false }
        ));
        assert!(matches!(
            parse(&["status", "--json"]).unwrap().command,
            BurstCommand::Status { json: true }
        ));
    }

    #[test]
    fn a_reason_is_required_and_hours_must_be_above_zero() {
        assert!(parse(&["on"]).err().unwrap().contains("--reason"));
        assert!(parse(&["off"]).err().unwrap().contains("--reason"));
        for hours in ["0", "-1", "soon", "nan", "inf", "0.0001"] {
            let flag = format!("--hours={hours}");
            let error = parse(&["on", &flag, "--reason", "quota"]).err().unwrap();
            assert!(error.contains("not a number of hours above zero"), "{hours}: {error}");
        }
    }
}

/// A scheduled interval (#17559) is an interval like any other: both status
/// formats show it and name its occurrence, and the manual verbs act on it.
#[test]
fn a_scheduled_interval_shows_in_status_and_the_manual_verbs_act_on_it() {
    use crate::fleet_burst::{due, Event, Outcome};
    let fleet = Fleet::new(Some(json!({
        "overlay": {},
        "default_hours": 1,
        "max_hours": 4,
        "schedule": {"weekly": "mon 09:00"}
    })));
    let Defined::Yes(definition) = fleet.definition() else {
        panic!("the store defines a burst");
    };
    // The captain's scheduler started Monday's occurrence at nine.
    let occurrence = due(definition.schedule.as_ref().unwrap(), at(9, 0)).remove(0);
    let started = fleet
        .ledger()
        .schedule(definition.max_length, &occurrence, &|_| panic!("no gate"), at(9, 0))
        .unwrap()
        .unwrap();
    assert_eq!(started.outcome, Outcome::Started);
    let (text, json) = both_statuses(&fleet, at(9, 10));
    assert!(text.contains("by        captain (schedule)"), "{text}");
    assert!(text.contains("schedule  weekly occurrence 2026-12-21T09:00:00Z"), "{text}");
    assert!(text.contains("reason    scheduled: every mon 09:00 UTC"), "{text}");
    assert_eq!(json["interval"]["occurrence"], "2026-12-21T09:00:00Z");
    assert_eq!(json["interval"]["until"], "2026-12-21T10:00:00Z");

    // `off` ends it, with the reason recorded as for a manual burst.
    let stopped = fleet.run(&off(Some("bob"), "pools are busy"), at(9, 20));
    assert_eq!(stopped.code, 0, "{}", stopped.stderr);
    let (text, json) = both_statuses(&fleet, at(9, 21));
    assert_eq!(json["last_ended"]["occurrence"], "2026-12-21T09:00:00Z");
    assert!(
        text.contains("stopped   2026-12-21T09:20:00Z by bob (manual): pools are busy"),
        "{text}"
    );
    assert_eq!(
        fleet
            .ledger()
            .history()
            .unwrap()
            .iter()
            .map(|r| r.event)
            .collect::<Vec<_>>(),
        [Event::Started, Event::Stopped]
    );
}

/// A manual interval's JSON is what it was before the calendar: no
/// `occurrence` key (#17559 keeps the manual-only store compatible).
#[test]
fn a_manual_interval_json_carries_no_occurrence_key() {
    let fleet = Fleet::defined();
    fleet.run(&on(None, Some("alice"), "quota"), at(9, 0));
    let (_, json) = both_statuses(&fleet, at(9, 5));
    assert!(json["interval"].get("occurrence").is_none(), "{json}");
    let text = fleet.run(&STATUS, at(9, 5)).stdout;
    assert!(!text.contains("schedule"), "{text}");
    // The history record of a manual start carries none either.
    let record = fleet.ledger().history().unwrap().remove(0);
    assert_eq!(record.occurrence, None);
    assert!(!std::fs::read_to_string(fleet.ledger().history_path())
        .unwrap()
        .contains("occurrence"));
}

/// The daemon's `Request::Burst` (#17560) and the CLI over one ledger: an
/// attended MCP session and a shell on the captain decide alike, with the
/// same refusals, and a crew daemon cannot establish an interval of its own
/// through either. [`served`] is what the daemon's IPC handler runs; `run`
/// and `run_as` are the CLI.
mod attended {
    use super::*;
    use crate::cli::burst_cmd::served;
    use crate::types::{BurstReply, BurstVerb};

    /// The wire's `on` for the store's default length, asked by alice.
    fn wire_on(reason: &str) -> BurstVerb {
        BurstVerb::On {
            hours: None,
            reason: reason.to_string(),
            by: Some("alice".to_string()),
        }
    }
    const STATUS: BurstVerb = BurstVerb::Status { json: false };
    const STATUS_JSON: BurstVerb = BurstVerb::Status { json: true };

    fn wire_off(by: Option<&str>, reason: &str) -> BurstVerb {
        BurstVerb::Off {
            reason: reason.to_string(),
            by: by.map(str::to_string),
        }
    }

    impl Fleet {
        /// The daemon's answer for `verb` at `now` on `host`.
        fn served_as(
            &self,
            captain: Option<&str>,
            host: &str,
            verb: &BurstVerb,
            now: DateTime<Utc>,
        ) -> BurstReply {
            let defined = || self.definition();
            let site = Site {
                gate: resolve_gate(captain, host),
                host_id: host,
                ledger: Some(self.ledger()),
                defined: &defined,
            };
            served(&site, verb, now)
        }

        fn served(&self, verb: &BurstVerb, now: DateTime<Utc>) -> BurstReply {
            self.served_as(Some(CAPTAIN), CAPTAIN, verb, now)
        }
    }

    /// A burst started through the daemon is the one the CLI shows, with the
    /// same absolute deadline, and the CLI's `off` is what the daemon's
    /// status then reports.
    #[test]
    fn a_start_through_the_daemon_is_the_clis_interval_and_the_clis_off_is_its_status() {
        let fleet = Fleet::defined();
        let started = fleet.served(&wire_on("use the weekly quota"), at(9, 0));
        assert_eq!(started.code, 0, "{}", started.stderr);
        assert_eq!(
            started.stdout,
            "burst started: active until 2026-12-21T10:00:00Z (1h), by alice: use the weekly quota"
        );
        let (_, json) = both_statuses(&fleet, at(9, 18));
        assert_eq!(json["active"], true);
        assert_eq!(json["interval"]["until"], "2026-12-21T10:00:00Z");
        assert_eq!(json["interval"]["by"], "alice");

        let stopped = fleet.run(&off(Some("bob"), "pools are busy"), at(9, 20));
        assert_eq!(stopped.code, 0, "{}", stopped.stderr);
        let seen = fleet.served(&STATUS, at(9, 21));
        assert_eq!(seen.code, 0, "{}", seen.stderr);
        assert_eq!(
            seen.stdout,
            "burst: inactive\n  last      2026-12-21T09:00:00Z to 2026-12-21T10:00:00Z\n  by        \
             alice (manual)\n  reason    use the weekly quota\n  stopped   2026-12-21T09:20:00Z by \
             bob (manual): pools are busy"
        );
        let history: Vec<_> = fleet
            .ledger()
            .history()
            .unwrap()
            .into_iter()
            .map(|r| r.event)
            .collect();
        assert_eq!(history, [Event::Started, Event::Stopped], "one ledger, two writers");
    }

    /// The other way round: the CLI starts, the daemon reads and ends.
    #[test]
    fn a_start_by_the_cli_is_read_and_ended_through_the_daemon() {
        let fleet = Fleet::defined();
        assert_eq!(fleet.run(&on(None, Some("alice"), "quota"), at(9, 0)).code, 0);

        let seen = fleet.served(&STATUS_JSON, at(9, 5));
        assert_eq!(seen.code, 0, "{}", seen.stderr);
        let json: Value = serde_json::from_str(&seen.stdout).unwrap();
        assert_eq!(json["active"], true);
        assert_eq!(json["interval"]["until"], "2026-12-21T10:00:00Z");

        let stopped = fleet.served(&wire_off(Some("bob"), "done"), at(9, 10));
        assert_eq!(stopped.code, 0, "{}", stopped.stderr);
        assert_eq!(
            stopped.stdout,
            "burst stopped: it began 2026-12-21T09:00:00Z and was due to end 2026-12-21T10:00:00Z"
        );
        assert_eq!(both_statuses(&fleet, at(9, 11)).1["active"], false);
    }

    /// An over-limit extension through the daemon is refused exactly as the
    /// CLI refuses it, and the accepted deadline stands.
    #[test]
    fn an_over_limit_extension_is_the_clis_refusal_and_preserves_the_deadline() {
        let fleet = Fleet::defined();
        fleet.run(&on(None, Some("alice"), "quota"), at(9, 0));
        fleet.run(&on(Some(1.5), Some("alice"), "to the limit"), at(9, 30));
        let asked = BurstVerb::On {
            hours: Some(2.0),
            reason: "a bit more".to_string(),
            by: Some("alice".to_string()),
        };
        let refused = fleet.served(&asked, at(9, 45));
        assert_eq!(refused.code, EX_REFUSED);
        assert!(refused.stdout.is_empty());
        // The same instant, so the wording is comparable word for word.
        let cli = fleet.run(&on(Some(2.0), Some("alice"), "a bit more"), at(9, 45));
        assert_eq!((cli.code, cli.stderr.as_str()), (refused.code, refused.stderr.as_str()));
        assert_eq!(
            refused.stderr,
            "burst on refused: ending 2h from now would make this burst 2h45m long, and the store \
             allows 2h. It may run until 2026-12-21T11:00:00Z at the latest. The burst still ends at \
             2026-12-21T11:00:00Z."
        );
        let (_, json) = both_statuses(&fleet, at(9, 47));
        assert_eq!(json["interval"]["until"], "2026-12-21T11:00:00Z");
        assert_eq!(json["interval"]["extensions"].as_array().unwrap().len(), 1);
    }

    /// With no definition and no active interval, the two interfaces give
    /// one refusal for every verb, and only the refused start is recorded.
    #[test]
    fn with_no_definition_both_interfaces_agree_on_refusal() {
        let fleet = Fleet::new(None);
        let verbs = [
            ("on", &wire_on("use the weekly quota"), on(None, None, "use the weekly quota")),
            ("off", &wire_off(None, "twice"), off(None, "twice")),
            ("status", &STATUS, super::STATUS),
            ("status", &STATUS_JSON, super::STATUS_JSON),
        ];
        for (verb, wire, cli) in verbs {
            let served = fleet.served(wire, at(9, 0));
            let cli = fleet.run(&cli, at(9, 0));
            assert_eq!(served.code, EX_REFUSED, "{verb}");
            assert_eq!(cli.code, EX_REFUSED, "{verb}");
            assert!(served.stdout.is_empty(), "{verb}");
            assert_eq!(served.stderr, cli.stderr, "{verb}");
            assert!(
                served.stderr.starts_with(&format!(
                    "burst {verb} refused: the fleet store defines no burst"
                )),
                "{}",
                served.stderr
            );
        }
        let history: Vec<_> = fleet
            .ledger()
            .history()
            .unwrap()
            .into_iter()
            .map(|r| r.event)
            .collect();
        // One refused start per interface, and nothing else.
        assert_eq!(history, [Event::Refused; 2]);
    }

    /// A crew daemon cannot establish its own interval: through the daemon,
    /// as through the CLI, every verb is the gate's refusal and nothing is
    /// written on that host.
    #[test]
    fn a_crew_daemon_cannot_establish_its_own_interval() {
        let fleet = Fleet::defined();
        let before = fleet.files();
        for verb in [
            &wire_on("use the weekly quota"),
            &wire_off(None, "stop"),
            &STATUS,
            &STATUS_JSON,
        ] {
            let reply = fleet.served_as(Some(CAPTAIN), "loom-worker-2", verb, at(9, 0));
            assert_eq!(reply.code, EX_NOT_CAPTAIN);
            assert!(reply.stdout.is_empty());
            assert_eq!(
                reply.stderr,
                format!(
                    "burst {} refused: this host (loom-worker-2) is not the fleet captain. The \
                     captain, loom-worker-1, owns the burst: run this there.",
                    verb_name(verb)
                )
            );
        }
        assert_eq!(fleet.files(), before, "no ledger on the crew host");
        assert!(!fleet.ledger().history_path().exists());
    }

    fn verb_name(verb: &BurstVerb) -> &'static str {
        match verb {
            BurstVerb::On { .. } => "on",
            BurstVerb::Off { .. } => "off",
            BurstVerb::Status { .. } => "status",
        }
    }

    /// `--hours` the CLI's parser rejects is refused the same way here, as
    /// an unusable flag (exit 2), before anything is read or written.
    #[test]
    fn an_unusable_hours_is_the_clis_unusable_flag() {
        let fleet = Fleet::defined();
        for hours in [0.0, -1.0, f64::NAN, f64::INFINITY, 0.0001] {
            let asked = BurstVerb::On {
                hours: Some(hours),
                reason: "quota".to_string(),
                by: None,
            };
            let reply = fleet.served(&asked, at(9, 0));
            assert_eq!(reply.code, EX_USAGE, "{hours}");
            assert_eq!(
                reply.stderr,
                format!("burst on: error: `{hours}` is not a number of hours above zero")
            );
        }
        assert!(!fleet.ledger().history_path().exists(), "nothing was written");
        // A usable one is the CLI's length, to the second.
        let asked = BurstVerb::On {
            hours: Some(1.5),
            reason: "quota".to_string(),
            by: Some("alice".to_string()),
        };
        assert_eq!(fleet.served(&asked, at(9, 0)).code, 0);
        assert_eq!(both_statuses(&fleet, at(9, 1)).1["interval"]["until"], "2026-12-21T10:30:00Z");
    }

    /// The frames the MCP client sends and reads (mcp-loom `tools/burst.ts`).
    #[test]
    fn the_wire_carries_each_verb_and_the_clis_answer() {
        use crate::types::{Request, Response};
        let frame = |text: &str| serde_json::from_str::<Value>(text).unwrap();
        let cases = [
            (
                r#"{"type":"Burst","payload":{"verb":"on","hours":1.5,"reason":"quota","by":"alice"}}"#,
                BurstVerb::On {
                    hours: Some(1.5),
                    reason: "quota".to_string(),
                    by: Some("alice".to_string()),
                },
            ),
            (
                r#"{"type":"Burst","payload":{"verb":"on","reason":"quota"}}"#,
                BurstVerb::On {
                    hours: None,
                    reason: "quota".to_string(),
                    by: None,
                },
            ),
            (
                r#"{"type":"Burst","payload":{"verb":"off","reason":"done"}}"#,
                BurstVerb::Off {
                    reason: "done".to_string(),
                    by: None,
                },
            ),
            (
                r#"{"type":"Burst","payload":{"verb":"status"}}"#,
                BurstVerb::Status { json: false },
            ),
            (
                r#"{"type":"Burst","payload":{"verb":"status","json":true}}"#,
                BurstVerb::Status { json: true },
            ),
        ];
        for (text, verb) in cases {
            let parsed = serde_json::from_str::<Request>(text).unwrap();
            let Request::Burst(parsed) = parsed else {
                panic!("{text} is not a Burst request");
            };
            assert_eq!(
                serde_json::to_value(Request::Burst(parsed)).unwrap(),
                frame(text),
                "{text}"
            );
            assert_eq!(serde_json::to_value(Request::Burst(verb)).unwrap(), frame(text), "{text}");
        }
        // A frame without its required reason is a protocol error, not an
        // empty reason reaching the captain's history.
        assert!(
            serde_json::from_str::<Request>(r#"{"type":"Burst","payload":{"verb":"on"}}"#).is_err()
        );
        let reply = Response::Burst(BurstReply {
            code: EX_REFUSED,
            stdout: String::new(),
            stderr: "burst on refused: …".to_string(),
        });
        let json = serde_json::to_string(&reply).unwrap();
        assert_eq!(
            json,
            r#"{"type":"Burst","payload":{"code":5,"stdout":"","stderr":"burst on refused: …"}}"#
        );
        let back: Response = serde_json::from_str(&json).unwrap();
        assert_eq!(serde_json::to_value(&back).unwrap(), serde_json::to_value(&reply).unwrap());
    }
}
