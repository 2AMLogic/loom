//! #11971: Judge is not served a PR while CI is pending at its head.
use super::ci_gate::{
    cached, cached_facts, ci_gate, ci_gate_required, ci_pending, clear_cache, CI_SCREENED_ROWS,
};
use super::*;
use crate::judge_backstop::{CiState, CI_PAGE};
use chrono::{Duration, TimeZone, Utc};

const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

fn runs(status: &str, started: Option<String>) -> Value {
    json!({"total_count": 1, "check_runs": [{"status": status, "started_at": started}]})
}

fn no_statuses() -> Value {
    json!({"state": "pending", "statuses": []})
}

/// #15946 (operator ruling 2026-11-30): a head that already has a completed
/// failing check whose job a Judge can read mid-run is not held from Judge.
/// Its `wait-checks --settle-red` snapshot settles RED on that failure and
/// the verdict reads the job's log through the API, so refusing the step
/// until a sibling check (an hour-long `tools`, say) ends only delayed a
/// verdict whose evidence was final: one empty spawn per cooldown. The
/// failure is read from the check-run pages the gate already reads, under
/// `decide_settled`'s own rule: every failing check addressable — one that
/// is not holds the whole head, as it holds the whole verdict there.
#[test]
fn a_completed_failure_beside_running_ci_does_not_hold_the_pr_from_judge() {
    let now = Utc.with_ymd_and_hms(2026, 10, 14, 12, 0, 0).unwrap();
    let started = (now - Duration::hours(1)).to_rfc3339();
    let row = |name: &str, status: &str, conclusion: Option<&str>, url: &str| {
        json!({"name": name, "status": status, "conclusion": conclusion, "started_at": started,
               "html_url": url, "details_url": url})
    };
    let job = "https://github.com/o/r/actions/runs/46261570701/job/141612323651";
    let running = row("tools", "in_progress", None, job);
    let failed = row("m5a-fast", "completed", Some("failure"), job);
    let page = |rows: Vec<Value>| json!({"total_count": rows.len(), "check_runs": rows});

    let mut reads = 0;
    assert!(
        !ci_pending(HEAD, now, |_, path| {
            reads += 1;
            Some(if path.contains("/status?") {
                no_statuses()
            } else {
                page(vec![failed.clone(), running.clone()])
            })
        }),
        "a readable failure lifts the hold"
    );
    assert_eq!(reads, 1, "no read beyond the first check-run page");

    assert!(pending(page(vec![running.clone()]), no_statuses()), "running alone still holds");
    let external = row("lint", "completed", Some("failure"), "https://ci.example/build/9");
    assert!(
        pending(page(vec![external.clone(), running.clone()]), no_statuses()),
        "a failure no Actions read can address holds, fail closed"
    );
    assert!(
        pending(page(vec![external, failed.clone(), running.clone()]), no_statuses()),
        "one unaddressable failure among addressable ones holds, as `decide_settled` holds"
    );
    let authz = row(
        crate::forge_merge_queue::authz::REQUIRED_CHECK_CONTEXT,
        "completed",
        Some("failure"),
        "https://ci.example/authz/1",
    );
    assert!(
        !pending(page(vec![authz, failed.clone(), running.clone()]), no_statuses()),
        "the authorization context never counts"
    );

    // Two pages, the failure on the second: still lifted, at no read beyond
    // the pages the pending rule already read.
    let green = row("lint", "completed", Some("success"), job);
    let first = json!({"total_count": 102, "check_runs": vec![green; CI_PAGE]});
    let second = page(vec![failed.clone(), running.clone()]);
    let mut reads = 0;
    assert!(
        !ci_pending(HEAD, now, |_, path| {
            reads += 1;
            Some(if path.contains("/status?") {
                no_statuses()
            } else if path.contains("&page=2") {
                second.clone()
            } else {
                first.clone()
            })
        }),
        "a failure on a later page lifts the hold too"
    );
    assert_eq!(reads, 2, "one read per check-run page: {reads}");
}

/// `ci_pending` over one check-run page and one combined status.
fn pending(page: Value, combined: Value) -> bool {
    let now = Utc.with_ymd_and_hms(2026, 10, 14, 12, 0, 0).unwrap();
    ci_pending(HEAD, now, |_, path| {
        Some(if path.contains("/status?") {
            combined.clone()
        } else {
            page.clone()
        })
    })
}

#[test]
fn pending_means_a_young_unconcluded_run_or_status() {
    let at = |h: i64| {
        Some(
            (Utc.with_ymd_and_hms(2026, 10, 14, 12, 0, 0).unwrap() - Duration::hours(h))
                .to_rfc3339(),
        )
    };
    assert!(pending(runs("in_progress", at(1)), no_statuses()), "running");
    assert!(pending(runs("queued", at(0)), no_statuses()), "queued");
    assert!(!pending(runs("completed", at(1)), no_statuses()), "concluded");
    assert!(
        !pending(runs("in_progress", at(7)), no_statuses()),
        "stuck past the 6 h cap is served"
    );
    assert!(!pending(runs("queued", None), no_statuses()), "no stamp counts as stale");
    let status = json!({"state": "pending",
        "statuses": [{"state": "pending", "created_at": at(1)}]});
    assert!(pending(runs("completed", at(1)), status), "a pending legacy status");
    assert!(!ci_pending(HEAD, Utc::now(), |_, _| None), "unreadable is not pending");
}

#[test]
#[serial_test::serial(loom_config_env)]
fn an_answer_is_reused_per_head() {
    let root = Path::new("/nonexistent/ci-gate-cache");
    let mut reads = 0;
    let mut ask = |sha: &str, pending: bool| {
        cached(root, sha, || {
            reads += 1;
            CiGateFacts {
                state: Some(if pending {
                    CiState::Young
                } else {
                    CiState::Settled
                }),
                pending_rows: usize::from(pending),
                ..CiGateFacts::default()
            }
        })
    };
    assert!(ask("a1", true).pending());
    assert!(ask("a1", false).pending(), "the cached answer for the same head");
    assert!(!ask("b2", false).pending(), "a new head is a new read");
    assert_eq!(reads, 2);
}

#[test]
#[serial_test::serial(loom_config_env)]
fn a_cache_hit_carries_the_original_state_and_counts() {
    let root = Path::new("/nonexistent/ci-gate-facts-cache");
    let read = CiGateFacts {
        state: Some(CiState::Young),
        settled_red: true,
        check_runs: 102,
        statuses: 0,
        pending_rows: 1,
        cache_hit: false,
        ..CiGateFacts::default()
    };
    let mut reads = 0;
    let mut ask = || {
        cached(root, HEAD, || {
            reads += 1;
            read
        })
    };
    assert_eq!(ask(), read, "a miss is the read itself");
    assert_eq!(
        ask(),
        CiGateFacts {
            cache_hit: true,
            ..read
        },
        "a hit carries the original state and counts"
    );
    assert_eq!(reads, 1);
}

#[test]
fn the_facts_name_what_the_gate_read() {
    let now = Utc.with_ymd_and_hms(2026, 10, 14, 12, 0, 0).unwrap();
    let started = (now - Duration::hours(1)).to_rfc3339();
    let row = |name: &str, status: &str, conclusion: Option<&str>, started: &str| {
        let job = "https://github.com/o/r/actions/runs/46261570701/job/141612323651";
        json!({"name": name, "status": status, "conclusion": conclusion, "started_at": started,
               "html_url": job, "details_url": job})
    };
    let page = |rows: Vec<Value>| json!({"total_count": rows.len(), "check_runs": rows});
    let running = row("tools", "in_progress", None, &started);
    let failed = row("m5a-fast", "completed", Some("failure"), &started);
    let green = row("lint", "completed", Some("success"), &started);
    let facts = |state, settled_red, check_runs, statuses, pending_rows| CiGateFacts {
        state: Some(state),
        settled_red,
        check_runs,
        statuses,
        pending_rows,
        cache_hit: false,
        ..CiGateFacts::default()
    };
    // The counts only: the row digest has tests of its own (#16781).
    let counts = |f: CiGateFacts| CiGateFacts {
        rows_digest: 0,
        ..f
    };

    let mut fetched = 0;
    let refused = ci_gate(HEAD, now, |_, path| {
        fetched += 1;
        Some(if path.contains("/status?") {
            no_statuses()
        } else {
            page(vec![running.clone(), green.clone()])
        })
    });
    assert_eq!(
        counts(refused),
        facts(CiState::Young, false, 2, 0, 1),
        "young, with no failure to lift it"
    );
    assert!(refused.pending());
    assert_eq!(fetched, 1, "young on the first page: nothing else is read");

    let mut first = vec![running.clone()];
    first.extend(vec![green.clone(); CI_PAGE - 1]);
    let first = json!({"total_count": CI_PAGE + 2, "check_runs": first});
    let second = page(vec![failed, green.clone()]);
    let mut fetched = Vec::new();
    let admitted = ci_gate(HEAD, now, |kind, path| {
        fetched.push((kind, path.to_string()));
        Some(if path.contains("&page=2") {
            second.clone()
        } else if path.contains("/status?") {
            no_statuses()
        } else {
            first.clone()
        })
    });
    assert_eq!(
        counts(admitted),
        facts(CiState::Young, true, CI_PAGE + 2, 0, 1),
        "young, lifted by a failure on the page the pending rule never reached"
    );
    assert!(!admitted.pending());
    assert_eq!(fetched.len(), 2, "each page fetched once: {fetched:?}");

    let status = json!({"state": "pending", "statuses": [
        {"state": "pending", "created_at": started}, {"state": "success", "created_at": started}]});
    let by_status = ci_gate(HEAD, now, |_, path| {
        Some(if path.contains("/status?") {
            status.clone()
        } else {
            page(vec![green.clone()])
        })
    });
    assert_eq!(
        counts(by_status),
        facts(CiState::Young, false, 1, 2, 1),
        "a young legacy status holds the head too"
    );
    assert!(by_status.pending());

    let stale = (now - Duration::hours(7)).to_rfc3339();
    let stuck = ci_gate(HEAD, now, |_, path| {
        Some(if path.contains("/status?") {
            no_statuses()
        } else {
            page(vec![row("ci", "queued", None, &stale)])
        })
    });
    assert_eq!(counts(stuck), facts(CiState::Stuck, false, 1, 0, 1));
    assert!(!stuck.pending());

    let required = vec!["sim".to_string()];
    let get = |_, path: &str| {
        Some(if path.contains("/status?") {
            no_statuses()
        } else {
            page(vec![green.clone()])
        })
    };
    let missing = ci_gate_required(HEAD, now, &required, get);
    assert_eq!(
        counts(missing),
        facts(CiState::Young, false, 1, 0, 0),
        "a required context that never registered: young with no pending row"
    );
    assert!(missing.pending());
    assert_eq!(
        counts(ci_gate_required(HEAD, now, &[], get)),
        facts(CiState::Settled, false, 1, 0, 0),
        "the same head without a required set is concluded"
    );

    let unread = ci_gate(HEAD, now, |_, _| None);
    assert_eq!(unread, CiGateFacts::default(), "no page answered");
    assert_eq!(unread.state_token(), "unread");
    assert_eq!(refused.state_token(), "young");
    assert_eq!(stuck.state_token(), "stuck");
    let concluded = ci_gate(HEAD, now, |_, path| {
        Some(if path.contains("/status?") {
            no_statuses()
        } else {
            page(vec![green.clone()])
        })
    });
    assert_eq!(counts(concluded), facts(CiState::Settled, false, 1, 0, 0));
    assert_eq!(concluded.state_token(), "settled");
}

/// A fake `gh` serving `n` labeled PRs (heads `HEAD`-derived), whose check
/// runs come from `checks.json`, logging every call to `calls.log`.
#[cfg(unix)]
fn fake_repo(n: u64) -> (tempfile::TempDir, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join(".loom/scripts")).unwrap();
    let gh = root.join("gh");
    std::fs::write(
        &gh,
        "#!/bin/sh\ncd \"$(dirname \"$0\")\"\necho \"$*\" >> calls.log\nprintf 'HTTP/2 200 OK\\r\\n\\r\\n'\ncase \"$*\" in\n  *check-runs*) sha=$(echo \"$*\" | sed -n 's#.*commits/\\([0-9a-f]*\\)/check-runs.*#\\1#p'); if [ -f \"checks-$sha.json\" ]; then cat \"checks-$sha.json\"; else cat checks.json; fi;;\n  */status*) cat status.json;;\n  *comments*) echo '[]';;\n  *pulls/[0-9]*) if [ -f pr.json ]; then cat pr.json; else exit 1; fi;;\n  *) cat pulls.json;;\nesac\n",
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let body = "<!-- loom:provenance v1 build=unknown unknown unknown prompts=unknown unknown sweep=none story=none trace=unknown host=unknown base=unknown run=none origin=autonomous -->";
    let rows: Vec<Value> = (1..=n)
        .map(|i| {
            let head = format!("feature/issue-{i}");
            json!({"number":i,"state":"open","draft":false,"title":"test",
                "created_at":format!("2026-09-{i:02}"),"body":body,
                "user":{"login":"session-app[bot]","type":"Bot"},"author_association":"NONE",
                "labels":[{"name":"loom:review-requested"}],
                "head":{"ref":head,"sha":format!("{HEAD}{i}"),"label":format!("acme:{head}"),
                    "repo":{"id":100,"full_name":"acme/widgets"}},
                "base":{"ref":"main","repo":{"id":100,"full_name":"acme/widgets"}}})
        })
        .collect();
    std::fs::write(root.join("pulls.json"), serde_json::to_vec(&rows).unwrap()).unwrap();
    std::fs::write(root.join("status.json"), serde_json::to_vec(&no_statuses()).unwrap()).unwrap();
    (dir, gh)
}

#[cfg(unix)]
fn set_checks(root: &Path, page: &Value) {
    std::fs::write(root.join("checks.json"), serde_json::to_vec(page).unwrap()).unwrap();
}

/// The acceptance case, through the real `pr-queue --role judge` path and
/// the real spawn gate: pending at the head is neither served nor gated; the
/// same head is served once CI concludes; CI stuck past the cap is served.
#[cfg(unix)]
#[test]
#[serial_test::serial(loom_config_env)]
fn a_pr_with_ci_pending_at_its_head_is_not_served_to_judge() {
    let (dir, gh) = fake_repo(1);
    let root = dir.path();
    let served = || {
        clear_cache();
        let queue = fetch_queue(root, &gh, PrRole::Judge).map(|q| q.len());
        clear_cache();
        (queue.unwrap(), has_judge_work(root, &gh).unwrap())
    };
    let ago = |h: i64| Some((Utc::now() - Duration::hours(h)).to_rfc3339());

    set_checks(root, &runs("in_progress", ago(1)));
    assert_eq!(served(), (0, false), "CI pending at the head");
    set_checks(root, &runs("completed", ago(1)));
    assert_eq!(served(), (1, true), "CI concluded at the same head");
    set_checks(root, &runs("queued", ago(7)));
    assert_eq!(served(), (1, true), "pending past the 6 h cap");
}

/// Only the head of the queue is read: past [`CI_SCREENED_ROWS`] CI-clear
/// rows, the rest are served without a CI read.
#[cfg(unix)]
#[test]
#[serial_test::serial(loom_config_env)]
fn only_the_rows_about_to_be_served_are_read() {
    let (dir, gh) = fake_repo(5);
    let root = dir.path();
    set_checks(root, &runs("completed", Some(Utc::now().to_rfc3339())));
    clear_cache();
    assert_eq!(fetch_queue(root, &gh, PrRole::Judge).unwrap().len(), 5);
    let log = std::fs::read_to_string(root.join("calls.log")).unwrap();
    assert_eq!(log.matches("check-runs").count(), CI_SCREENED_ROWS);
    clear_cache();
    assert!(has_judge_work(root, &gh).unwrap());
    let log = std::fs::read_to_string(root.join("calls.log")).unwrap();
    assert_eq!(
        log.matches("check-runs").count(),
        CI_SCREENED_ROWS + 1,
        "the gate stops at the first servable row"
    );
}

/// Reads are capped, not served rows: with the top [`CI_SCREENED_ROWS`] PRs
/// all pending, none is served, yet the clear PRs behind them are served
/// without a CI read of their own.
#[cfg(unix)]
#[test]
#[serial_test::serial(loom_config_env)]
fn pending_rows_ahead_of_clear_ones_spend_the_read_budget() {
    let (dir, gh) = fake_repo(CI_SCREENED_ROWS as u64 + 2);
    let root = dir.path();
    set_checks(root, &runs("completed", Some(Utc::now().to_rfc3339())));
    let pending = runs("in_progress", Some(Utc::now().to_rfc3339()));
    for i in 1..=CI_SCREENED_ROWS {
        let file = root.join(format!("checks-{HEAD}{i}.json"));
        std::fs::write(file, serde_json::to_vec(&pending).unwrap()).unwrap();
    }
    clear_cache();
    let queue = fetch_queue(root, &gh, PrRole::Judge).unwrap();
    let numbers: Vec<u64> = queue.iter().filter_map(|r| r["number"].as_u64()).collect();
    let behind = CI_SCREENED_ROWS as u64;
    assert_eq!(numbers, vec![behind + 1, behind + 2], "the clear PRs are served");
    let log = std::fs::read_to_string(root.join("calls.log")).unwrap();
    assert_eq!(log.matches("check-runs").count(), CI_SCREENED_ROWS, "reads stay at the budget");
}

/// The step draw's Judge spawn gate (#15972): the PR's current head is read
/// once, then the per-head rule — young pending CI names the head with what
/// it read (#16728); concluded CI, CI stuck past the cap, an unreadable PR
/// page and a head whose CI pages do not answer do not.
#[cfg(unix)]
#[test]
#[serial_test::serial(loom_config_env)]
fn a_judge_spawn_reads_its_own_head_for_running_ci() {
    let (dir, gh) = fake_repo(1);
    let root = dir.path();
    let pr_page =
        serde_json::to_vec(&json!({"number": 1, "head": {"sha": format!("{HEAD}1")}})).unwrap();
    std::fs::write(root.join("pr.json"), &pr_page).unwrap();
    let ago = |h: i64| Some((Utc::now() - Duration::hours(h)).to_rfc3339());
    let head = format!("{HEAD}1");
    let ask = || {
        clear_cache();
        ci_pending_head(root, &gh, 1)
    };

    set_checks(root, &runs("in_progress", ago(1)));
    let reading = ask();
    assert_eq!(reading.pending_head(), Some(head.as_str()), "CI running at the head");
    assert_eq!(
        CiGateFacts {
            rows_digest: 0,
            ..reading.facts
        },
        CiGateFacts {
            state: Some(CiState::Young),
            settled_red: false,
            check_runs: 1,
            statuses: 0,
            pending_rows: 1,
            cache_hit: false,
            ..CiGateFacts::default()
        }
    );
    set_checks(root, &runs("completed", ago(1)));
    assert_eq!(ask().pending_head(), None, "CI concluded at the same head");
    set_checks(root, &runs("queued", ago(7)));
    assert_eq!(ask().pending_head(), None, "pending past the 6 h cap spawns, as it is drawn");

    std::fs::remove_file(root.join("pr.json")).unwrap();
    set_checks(root, &runs("in_progress", ago(1)));
    assert_eq!(ask(), CiGateReading::default(), "an unreadable PR page is not pending");

    std::fs::write(root.join("pr.json"), &pr_page).unwrap();
    std::fs::remove_file(root.join("checks.json")).unwrap();
    std::fs::remove_file(root.join("status.json")).unwrap();
    let reading = ask();
    assert_eq!(reading.head.as_deref(), Some(head.as_str()), "the head is retained");
    assert_eq!(reading.facts.state_token(), "unread", "no CI page answered");
    assert_eq!(reading.pending_head(), None);

    let log = std::fs::read_to_string(root.join("calls.log")).unwrap();
    assert_eq!(log.matches("pulls/1").count(), 5, "one head read per ask: {log}");
    assert_eq!(log.matches("check-runs").count(), 4, "CI is read only under a head: {log}");
}

/// #16721: the Judge gate holds a head while a context the base branch
/// requires has not registered on it, young from when CI began there, since
/// the Judge's `wait-checks` snapshot waits on it — and serves it past the
/// 6 h cap, on a settled-red failure (#15946), and on an unreadable read.
#[test]
fn a_required_context_not_yet_registered_holds_the_head_from_judge() {
    let now = Utc.with_ymd_and_hms(2026, 12, 3, 12, 0, 0).unwrap();
    let job = "https://github.com/o/r/actions/runs/46261570701/job/141612323651";
    let row = |name: &str, conclusion: &str, hours: i64| {
        json!({"name": name, "status": "completed", "conclusion": conclusion,
               "started_at": (now - Duration::hours(hours)).to_rfc3339(),
               "html_url": job, "details_url": job})
    };
    let page = |rows: Vec<Value>| json!({"total_count": rows.len(), "check_runs": rows});
    let required = vec!["sim".to_string()];
    let ask = |checks: Option<Value>| {
        ci_gate_required(HEAD, now, &required, |kind, _| match kind {
            crate::judge_backstop::CiRead::CheckRuns => checks.clone(),
            crate::judge_backstop::CiRead::CommitStatus => Some(no_statuses()),
        })
        .pending()
    };
    assert!(ask(Some(page(vec![row("CodeQL", "success", 1)]))), "young: held");
    assert!(!ask(Some(page(vec![row("CodeQL", "success", 7)]))), "past the cap: served");
    assert!(!ask(Some(page(vec![row("sim", "success", 1)]))), "registered: served");
    assert!(
        !ask(Some(page(vec![row("lint", "failure", 1)]))),
        "settled red beside the missing context: served"
    );
    assert!(!ask(None), "unreadable: served");
    // Without a required set the gate is unchanged.
    assert!(!ci_pending(HEAD, now, |_, _| Some(page(vec![row("CodeQL", "success", 1)]))));
}

/// #16781: the facts carry a digest of every row's conclusion, so a settled
/// head whose runs go from green to red at the same counts reads as a
/// change, while the same rows in another page order do not.
#[test]
fn the_rows_digest_sees_a_flipped_conclusion_and_not_the_page_order() {
    let now = Utc.with_ymd_and_hms(2026, 12, 3, 12, 0, 0).unwrap();
    let row = |name: &str, conclusion: &str| {
        json!({"name": name, "status": "completed", "conclusion": conclusion,
               "started_at": "2026-12-03T10:00:00Z"})
    };
    let statuses = json!({"state": "success", "total_count": 1,
                          "statuses": [{"context": "ext", "state": "success"}]});
    let gate = |runs: Vec<Value>| {
        let page = json!({"total_count": runs.len(), "check_runs": runs});
        let statuses = statuses.clone();
        ci_gate(HEAD, now, move |_, path| {
            Some(if path.contains("/status?") {
                statuses.clone()
            } else {
                page.clone()
            })
        })
    };
    let green = gate(vec![row("lint", "success"), row("test", "success")]);
    let reordered = gate(vec![row("test", "success"), row("lint", "success")]);
    let red = gate(vec![row("lint", "success"), row("test", "failure")]);
    assert_eq!(green.state, Some(CiState::Settled));
    assert!(green.complete, "{green:?}");
    assert_ne!(green.rows_digest, 0);
    assert_eq!(green.rows_digest, reordered.rows_digest, "page order is not a change");
    assert_eq!((green.check_runs, green.statuses), (red.check_runs, red.statuses));
    assert_ne!(green.rows_digest, red.rows_digest, "a flipped conclusion is a change");
}

/// #16781: a read cut short is never complete: a failed page, a check-run
/// listing stopped at `MAX_CHECK_RUN_PAGES`, a combined status listing fewer
/// statuses than its `total_count`.
#[test]
fn a_read_cut_short_is_not_complete() {
    let now = Utc.with_ymd_and_hms(2026, 12, 3, 12, 0, 0).unwrap();
    let green = json!({"name": "lint", "status": "completed", "conclusion": "success",
                       "started_at": "2026-12-03T10:00:00Z"});
    let one = json!({"total_count": 1, "check_runs": [green.clone()]});
    let whole = json!({"state": "success", "total_count": 0, "statuses": []});
    let short = json!({"state": "success", "total_count": 3, "statuses": []});
    let gate = |runs: Option<Value>, status: Option<Value>| {
        ci_gate(HEAD, now, move |_, path| {
            if path.contains("/status?") {
                status.clone()
            } else {
                runs.clone()
            }
        })
    };
    assert!(gate(Some(one.clone()), Some(whole.clone())).complete);
    assert!(!gate(Some(one.clone()), None).complete, "statuses unread");
    assert!(!gate(None, Some(whole.clone())).complete, "check runs unread");
    assert!(!gate(Some(one.clone()), Some(short)).complete, "statuses cut short");
    let full_page = vec![green; CI_PAGE];
    let pages = crate::judge_backstop::MAX_CHECK_RUN_PAGES;
    let truncated = json!({"total_count": CI_PAGE * pages + 1, "check_runs": full_page});
    let facts = gate(Some(truncated), Some(whole));
    assert_eq!(facts.check_runs, CI_PAGE * pages, "read as far as the page cap");
    assert!(!facts.complete, "the listing stopped at the page cap");
}

/// #16781: the cache peek never reads, and a hit keeps the original read
/// instant, so a reader can tell a read of its own pass from an earlier one.
#[test]
#[serial_test::serial(loom_config_env)]
fn the_cache_peek_returns_the_original_read_instant() {
    let root = Path::new("/nonexistent/ci-gate-peek");
    clear_cache();
    assert_eq!(cached_facts(root, HEAD), None);
    let before = std::time::Instant::now();
    let read = CiGateFacts {
        state: Some(CiState::Settled),
        check_runs: 1,
        rows_digest: 7,
        complete: true,
        ..CiGateFacts::default()
    };
    cached(root, HEAD, || read);
    let (facts, at) = cached_facts(root, HEAD).unwrap();
    assert_eq!(facts, read);
    assert!(at >= before);
    cached(root, HEAD, || unreachable!("a hit reads nothing"));
    assert_eq!(cached_facts(root, HEAD).unwrap().1, at, "a hit keeps the read instant");
}
