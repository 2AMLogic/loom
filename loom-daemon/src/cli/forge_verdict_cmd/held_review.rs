use super::{acquire_lock, lock_path, GhHandback};
use crate::claim_reconciliation::gh_call;
use crate::cli::pr_lease::{self, Role};
use crate::doctor_handback as hb;
use crate::doctor_handback::held_review::{
    self as held, Forge, Intent, Mode, Observation, Outcome,
};
use crate::forge_merge_queue::github::GhQueueApi;
use crate::sweep_registry::step_lease_owner::parse_role_lease_rows;
use chrono::Utc;
use serde_json::Value;
use std::path::Path;
use std::time::Duration;

impl<'a> GhHandback<'a> {
    pub(super) fn new(repo: String, pr: u64, root: &'a Path) -> Self {
        Self {
            pr,
            observed_labels: None,
            labels: format!("repos/{repo}/issues/{pr}/labels"),
            pull: format!("repos/{repo}/pulls/{pr}"),
            repo,
            root,
            held_gh: crate::gh_invocation::gh_bin().into(),
            watch_pid: None,
            failure: None,
            confirmed_head: None,
            cycle_grant_id: None,
        }
    }

    /// Pin the result on the dispatch receipt before changing the review
    /// labels. An interrupted handback can retry at the same verified head.
    pub(super) fn record_cycle_handback(&self, grant: u64, head: &str) -> Result<(), String> {
        use crate::champion_hold::doctor_grant::{handback_body, parse_consumed};
        let records = crate::comment_trust::records::fetch_trusted_comments(
            &self.repo,
            &self.pr.to_string(),
            self.root,
            false,
        )
        .ok_or("could not read the cycle grant receipt")?;
        if can_act(&records, Mode::Doctor, self.watch_pid) != Some(true) {
            return Err("Doctor no longer owns the lease for this grant".into());
        }
        let (record, body) = records
            .iter()
            .find_map(|record| {
                let body = record["body"].as_str()?;
                (parse_consumed(body)?.2 == grant).then_some((record["id"].as_u64()?, body))
            })
            .ok_or("no receipt on this PR for the dispatched grant")?;
        let sweep = pr_lease::resolve_sweep(None, self.watch_pid, |key| std::env::var(key).ok());
        let dispatch = format!("<!-- loom:doctor-grant-dispatch sweep={sweep} -->");
        if !body.lines().any(|line| line == dispatch) {
            return Err("grant receipt belongs to a different Doctor dispatch".into());
        }
        let updated = handback_body(body, grant, head)
            .ok_or("grant receipt already names a different head")?;
        if body != updated {
            let path = format!("repos/{}/issues/comments/{record}", self.repo);
            if !self.held_write(
                "verdict.stale_comment",
                &[
                    "api",
                    "-X",
                    "PATCH",
                    &path,
                    "-f",
                    &format!("body={updated}"),
                ],
            ) {
                return Err("could not record the Doctor handback head on the grant receipt".into());
            }
        }
        Ok(())
    }

    fn pull_document(&self) -> Option<Value> {
        let out = self.held_read("verdict.handback_read", &["api", &self.pull])?;
        let doc: Value = serde_json::from_slice(&out).ok()?;
        (doc.get("state")?.as_str()? == "open").then_some(doc)
    }

    fn held_read(&self, op: &'static str, args: &[&str]) -> Option<Vec<u8>> {
        gh_call::ok_stdout(
            gh_call::read(op, &self.held_gh, self.root)
                .reader_repo(&self.repo)
                .args(args),
        )
    }

    fn held_write(&self, op: &'static str, args: &[&str]) -> bool {
        gh_call::write(op, &self.held_gh, self.root)
            .args(args)
            .run()
            .succeeded()
    }
}

fn can_act(comments: &[Value], mode: Mode, explicit_pid: Option<u32>) -> Option<bool> {
    can_act_with(
        comments,
        mode,
        explicit_pid,
        std::process::id(),
        |key| std::env::var(key).ok(),
        crate::cli::lease_ensure::session::process_proc_info,
    )
}

fn can_act_with(
    comments: &[Value],
    mode: Mode,
    explicit_pid: Option<u32>,
    current_pid: u32,
    env: impl Fn(&str) -> Option<String>,
    proc_lookup: impl FnMut(u32) -> Option<crate::cli::lease_ensure::session::ProcInfo>,
) -> Option<bool> {
    let mut listing = String::new();
    let mut count = 0;
    for row in comments {
        if row.get("body")?.as_str()?.starts_with("<!-- loom:pr-lease") {
            listing.push_str(&row.to_string());
            listing.push('\n');
            count += 1;
        }
    }
    let rows = parse_role_lease_rows(listing.as_bytes());
    if rows.len() != count
        || rows
            .iter()
            .any(|row| pr_lease::parse_record(&row.body).is_none())
    {
        return None;
    }
    let now = Utc::now();
    let ttl_ms = (crate::claim_reconciliation::resolve_lease_ttl_minutes() * 60_000.0) as i64;
    let ttl = chrono::Duration::milliseconds(ttl_ms);
    let doctor = pr_lease::live_leases(&rows, Role::Doctor, now, ttl);
    let peer = [Role::Judge, Role::Champion]
        .into_iter()
        .any(|role| !pr_lease::live_leases(&rows, role, now, ttl).is_empty());
    if peer || mode == Mode::Recover {
        return Some(!peer && doctor.is_empty());
    }
    let watch_pid = crate::cli::lease_ensure::session::resolve_optional_watch_pid_with(
        explicit_pid,
        current_pid,
        true,
        &env,
        proc_lookup,
    );
    let sweep = pr_lease::resolve_sweep(None, watch_pid, &env);
    let host = pr_lease::published_host();
    Some(
        sweep != "pr-lease-unknown"
            && !doctor.is_empty()
            && doctor
                .iter()
                .all(|owner| owner.holder.sweep == sweep && owner.holder.host == host),
    )
}

impl Forge for GhHandback<'_> {
    fn observe(&mut self, mode: Mode) -> Option<Observation> {
        let doc = self.pull_document()?;
        let snapshot = hb::snapshot_from_pull(&doc)?;
        self.observed_labels = Some(snapshot.labels.clone());
        if !held::candidate(&snapshot.labels) {
            return None;
        }
        let path = format!("repos/{}/issues/{}/comments?per_page=100", self.repo, self.pr);
        let listing = self.held_read("verdict.pr_comments", &["api", &path, "--paginate"])?;
        let trusted =
            crate::comment_trust::TrustPolicy::for_root(self.root).trusted_listing(&listing)?;
        let can_act = can_act(&trusted, mode, self.watch_pid)?;
        let stop_history = crate::role_runner::ratification_policy::stop_history(
            self.root,
            &self.repo,
            self.pr.try_into().ok()?,
            &trusted,
        )
        .ok()?;
        let park_body = match doc.get("body")? {
            Value::Null => String::new(),
            Value::String(body) => body.clone(),
            _ => return None,
        };
        Some(Observation {
            snapshot,
            park_body,
            trusted,
            can_act,
            thrash_heads: crate::hyperparams::review_thrash_heads(self.root),
            stop_history,
        })
    }

    fn content_changed(&mut self, intent: &Intent, expected: &str) -> Option<bool> {
        use crate::verdict_equivalence::Equivalence;
        let pr = self.pr.try_into().ok()?;
        let result = crate::verdict_equivalence::assess(
            &self.held_gh,
            Some(self.root),
            pr,
            intent.from(),
            expected,
        );
        match result.equivalence {
            Equivalence::Changed => Some(true),
            Equivalence::Equivalent(_) => Some(false),
            Equivalence::Indeterminate => None,
        }
    }

    fn record(&mut self, intent: &Intent) -> bool {
        let path = format!("repos/{}/issues/{}/comments", self.repo, self.pr);
        let body = format!("body={}", intent.body());
        self.held_write("verdict.stale_comment", &["api", "-X", "POST", &path, "-f", &body])
    }

    fn ensure_idle(&mut self) -> bool {
        // The installed guard retains preventive disarm and revocation. The
        // review path proceeds only on a positive idle read of this head.
        let Some(doc) = self.pull_document() else {
            return false;
        };
        if !doc.get("auto_merge").is_some_and(Value::is_null) {
            return false;
        }
        let (Ok(pr), Some(head)) =
            (self.pr.try_into(), doc.pointer("/head/sha").and_then(Value::as_str))
        else {
            return false;
        };
        let Ok(queue) = GhQueueApi::new(&self.held_gh.to_string_lossy(), &self.repo) else {
            return false;
        };
        queue.known_unqueued(pr, head)
    }

    fn add(&mut self, label: &str) -> bool {
        let field = format!("labels[]={label}");
        let ok = self
            .held_write("verdict.handback_add", &["api", "-X", "POST", &self.labels, "-f", &field]);
        if ok {
            self.label_applied(label, true);
        }
        ok
    }
    fn remove(&mut self, label: &str) -> bool {
        let path = format!("{}/{}", self.labels, label.replace(':', "%3A"));
        let ok = self.held_write("verdict.handback_remove", &["api", "-X", "DELETE", &path]);
        if ok {
            self.label_applied(label, false);
        }
        ok
    }
    fn snapshot(&mut self) -> Option<hb::Snapshot> {
        let snapshot = hb::snapshot_from_pull(&self.pull_document()?)?;
        self.observed_labels = Some(snapshot.labels.clone());
        Some(snapshot)
    }
    fn pushed_head(&mut self, head: &str) {
        self.confirmed_head = Some(head.to_string());
    }
}

fn report(outcome: Outcome) -> Option<hb::Outcome> {
    match outcome {
        Outcome::Requeued => Some(hb::Outcome::HeldReview),
        Outcome::Interrupted => Some(hb::Outcome::Failed(
            "held repair remains pending; verify the head, hold, and merge admission state before retrying".into(),
        )),
        Outcome::NoIntent | Outcome::Ineligible => None,
    }
}

pub(super) fn doctor(forge: &mut GhHandback<'_>, expected: &str) -> Option<hb::Outcome> {
    report(held::route(forge, Mode::Doctor, expected))
}

pub(super) fn recover_cli(forge: &mut GhHandback<'_>, expected: &str) -> hb::Outcome {
    report(held::route(forge, Mode::Recover, expected)).unwrap_or(hb::Outcome::NoHeldReview)
}

/// Periodic recovery shares the verdict lock and does not wait on a peer.
pub(crate) fn recover(gh_bin: &Path, root: &Path, pr: u32, expected: &str) -> Outcome {
    let crate::write_scope::Verdict::Allow(repo) =
        crate::write_scope::root_writable_with_at(root, gh_bin, "held_review")
    else {
        return Outcome::Ineligible;
    };
    let lock = lock_path(u64::from(pr), &repo);
    if acquire_lock(&lock, Duration::ZERO).is_err() {
        return Outcome::Ineligible;
    }
    let mut forge = GhHandback::new(repo, u64::from(pr), root);
    forge.held_gh = gh_bin.into();
    let outcome = held::route(&mut forge, Mode::Recover, expected);
    let _ = std::fs::remove_dir(lock);
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env_test_support::EnvGuard;
    use serial_test::serial;
    use std::ffi::OsStr;

    type Identity = pr_lease::Identity;

    fn isolated_env() -> EnvGuard {
        EnvGuard::clear(&[
            "LOOM_SWEEP_RUN_ID",
            "LOOM_TERMINAL_ID",
            "LOOM_AGENT_SESSION_PID",
            "CLAUDE_PID",
            "ANTIGRAVITY_AGENT",
            "ANTIGRAVITY_CONVERSATION_ID",
        ])
        .and_set(crate::claim_reconciliation::LEASE_TTL_MINUTES_ENV, Some(OsStr::new("15")))
    }

    fn holder(role: Role, host: &str, sweep: &str) -> Identity {
        Identity {
            role,
            host: host.to_string(),
            sweep: sweep.to_string(),
            step: None,
            runtime: None,
        }
    }

    fn stamp(age: chrono::Duration) -> String {
        (Utc::now() - age).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    }

    fn comment(id: u64, age: chrono::Duration, body: &str) -> Value {
        serde_json::json!({ "id": id, "updated_at": stamp(age), "body": body })
    }

    fn record(id: u64, age: chrono::Duration, marker: &str) -> Value {
        comment(id, age, &format!("{marker}\nprose"))
    }

    fn fresh(id: u64, who: &Identity) -> Value {
        record(id, chrono::Duration::zero(), &who.lease_marker())
    }

    fn expired(id: u64, who: &Identity) -> Value {
        record(id, chrono::Duration::hours(24), &who.lease_marker())
    }

    fn without(mut row: Value, key: &str) -> Value {
        row.as_object_mut().unwrap().remove(key);
        row
    }

    fn pid_sweep() -> String {
        pr_lease::resolve_sweep(None, Some(std::process::id()), |_| None)
    }

    fn own() -> Identity {
        holder(Role::Doctor, &pr_lease::published_host(), &pid_sweep())
    }

    fn own_pid() -> Option<u32> {
        Some(std::process::id())
    }

    fn other(who: &Identity, role: Role) -> Identity {
        holder(role, &format!("{}-x", who.host), &format!("{}-x", who.sweep))
    }

    #[test]
    #[serial]
    fn attended_doctor_owns_only_when_every_live_doctor_lease_matches_its_sweep_and_host() {
        let _env = isolated_env();
        let me = own();
        assert_ne!(me.sweep, "pr-lease-unknown");
        let other_host = holder(Role::Doctor, &format!("{}-x", me.host), &me.sweep);
        let other_sweep = holder(Role::Doctor, &me.host, &format!("{}-x", me.sweep));
        let pid = own_pid();
        let prose = comment(1, chrono::Duration::zero(), "LGTM");

        assert_eq!(can_act(&[prose, fresh(10, &me)], Mode::Doctor, pid), Some(true));
        assert_eq!(can_act(&[], Mode::Doctor, pid), Some(false));
        assert_eq!(can_act(&[fresh(10, &other_host)], Mode::Doctor, pid), Some(false));
        assert_eq!(can_act(&[fresh(10, &other_sweep)], Mode::Doctor, pid), Some(false));
        assert_eq!(
            can_act(&[fresh(10, &me), fresh(20, &other_host)], Mode::Doctor, pid),
            Some(false)
        );
        assert_eq!(
            can_act(&[fresh(20, &other_sweep), fresh(10, &me)], Mode::Doctor, pid),
            Some(false)
        );
    }

    #[test]
    #[serial]
    fn a_session_pid_in_the_environment_stands_in_for_the_explicit_one() {
        let me = own();
        let pid_text = std::process::id().to_string();

        {
            let _env =
                isolated_env().and_set("LOOM_AGENT_SESSION_PID", Some(OsStr::new(&pid_text)));
            assert_eq!(can_act(&[fresh(10, &me)], Mode::Doctor, None), Some(true));
        }
        {
            let _env = isolated_env()
                .and_set("LOOM_AGENT_SESSION_PID", Some(OsStr::new("not-a-pid")))
                .and_set("CLAUDE_PID", Some(OsStr::new(&pid_text)));
            assert_eq!(can_act(&[fresh(10, &me)], Mode::Doctor, None), Some(true));
        }
    }

    #[test]
    #[serial]
    fn a_sweep_run_id_in_the_environment_outranks_the_explicit_pid() {
        let me = own();
        let _env = isolated_env().and_set("LOOM_SWEEP_RUN_ID", Some(OsStr::new("step-doctor-7")));
        let by_env = holder(Role::Doctor, &me.host, "step-doctor-7");

        assert_eq!(can_act(&[fresh(10, &by_env)], Mode::Doctor, None), Some(true));
        assert_eq!(can_act(&[fresh(10, &by_env)], Mode::Doctor, own_pid()), Some(true));
        assert_eq!(can_act(&[fresh(10, &me)], Mode::Doctor, own_pid()), Some(false));
    }

    #[test]
    #[serial]
    fn doctor_without_a_resolvable_identity_refuses_even_a_lease_bearing_the_unknown_sentinel() {
        let _env = isolated_env();
        let me = own();
        let sentinel = holder(Role::Doctor, &me.host, "pr-lease-unknown");

        assert_eq!(can_act(&[fresh(10, &me)], Mode::Doctor, None), Some(false));
        assert_eq!(can_act(&[fresh(10, &sentinel)], Mode::Doctor, None), Some(false));
        assert_eq!(
            can_act(&[fresh(10, &me), fresh(20, &sentinel)], Mode::Doctor, None),
            Some(false)
        );
        assert_eq!(can_act(&[fresh(10, &me)], Mode::Doctor, own_pid()), Some(true));
    }

    #[test]
    #[serial]
    fn a_live_judge_or_champion_lease_vetoes_both_modes() {
        let _env = isolated_env();
        let me = own();
        for role in [Role::Judge, Role::Champion] {
            let peer = other(&me, role);
            let beside_own = [fresh(10, &me), fresh(20, &peer)];
            let peer_only = [fresh(20, &peer)];

            assert_eq!(can_act(&beside_own, Mode::Doctor, own_pid()), Some(false), "{role:?}");
            assert_eq!(can_act(&beside_own, Mode::Recover, own_pid()), Some(false), "{role:?}");
            assert_eq!(can_act(&peer_only, Mode::Doctor, None), Some(false), "{role:?}");
            assert_eq!(can_act(&peer_only, Mode::Recover, None), Some(false), "{role:?}");
        }
    }

    #[test]
    #[serial]
    fn recover_acts_only_when_no_doctor_lease_is_live_whatever_pid_it_is_given() {
        let _env = isolated_env();
        let me = own();

        assert_eq!(can_act(&[], Mode::Recover, None), Some(true));
        assert_eq!(can_act(&[], Mode::Recover, own_pid()), Some(true));
        assert_eq!(can_act(&[fresh(10, &me)], Mode::Recover, own_pid()), Some(false));
        assert_eq!(
            can_act(&[fresh(10, &other(&me, Role::Doctor))], Mode::Recover, None),
            Some(false)
        );
        assert_eq!(can_act(&[expired(10, &me)], Mode::Recover, None), Some(true));
    }

    #[test]
    #[serial]
    fn a_lease_older_than_the_resolved_ttl_is_not_live() {
        let me = own();
        let foreign = other(&me, Role::Doctor);
        let peers = [other(&me, Role::Judge), other(&me, Role::Champion)];

        {
            let _env = isolated_env();
            assert_eq!(can_act(&[expired(10, &me)], Mode::Doctor, own_pid()), Some(false));
            assert_eq!(
                can_act(&[fresh(10, &me), expired(20, &foreign)], Mode::Doctor, own_pid()),
                Some(true)
            );
            for peer in &peers {
                assert_eq!(
                    can_act(&[fresh(10, &me), expired(20, peer)], Mode::Doctor, own_pid()),
                    Some(true)
                );
                assert_eq!(can_act(&[expired(20, peer)], Mode::Recover, None), Some(true));
            }
        }
        let _env = isolated_env()
            .and_set(crate::claim_reconciliation::LEASE_TTL_MINUTES_ENV, Some(OsStr::new("2880")));
        assert_eq!(can_act(&[expired(10, &me)], Mode::Doctor, own_pid()), Some(true));
        assert_eq!(
            can_act(&[fresh(10, &me), expired(20, &foreign)], Mode::Doctor, own_pid()),
            Some(false)
        );
        for peer in &peers {
            assert_eq!(
                can_act(&[fresh(10, &me), expired(20, peer)], Mode::Doctor, own_pid()),
                Some(false)
            );
        }
    }

    #[test]
    #[serial]
    fn a_malformed_row_fails_closed_in_both_modes_even_beside_an_owned_lease() {
        let _env = isolated_env();
        let me = own();
        let owned = fresh(10, &me);
        assert_eq!(can_act(std::slice::from_ref(&owned), Mode::Doctor, own_pid()), Some(true));

        let malformed = [
            without(fresh(20, &me), "id"),
            without(fresh(20, &me), "updated_at"),
            without(comment(20, chrono::Duration::zero(), "prose"), "body"),
            serde_json::json!({ "id": 20, "updated_at": "yesterday", "body": me.lease_marker() }),
            serde_json::json!({ "id": 20, "updated_at": stamp(chrono::Duration::zero()), "body": null }),
            comment(20, chrono::Duration::zero(), "<!-- loom:pr-lease doctor host= sweep=s -->"),
        ];

        for row in &malformed {
            assert_eq!(can_act(std::slice::from_ref(row), Mode::Recover, None), None, "{row}");
            let beside_owned = [owned.clone(), row.clone()];
            assert_eq!(can_act(&beside_owned, Mode::Doctor, own_pid()), None, "{row}");
            assert_eq!(can_act(&beside_owned, Mode::Recover, own_pid()), None, "{row}");
        }
    }

    #[test]
    #[serial]
    fn released_and_yielded_records_neither_fail_closed_nor_count_as_live() {
        let _env = isolated_env();
        let me = own();
        let foreign = other(&me, Role::Doctor);
        let released = record(10, chrono::Duration::zero(), &foreign.released_marker());
        let yielded = record(30, chrono::Duration::zero(), &foreign.yield_marker(&me));

        assert_eq!(can_act(&[released, fresh(40, &me)], Mode::Doctor, own_pid()), Some(true));
        assert_eq!(
            can_act(&[fresh(20, &foreign), yielded, fresh(40, &me)], Mode::Doctor, own_pid()),
            Some(true)
        );
        assert_eq!(
            can_act(&[fresh(20, &foreign), fresh(40, &me)], Mode::Doctor, own_pid()),
            Some(false)
        );
    }

    #[test]
    #[serial]
    fn antigravity_conversation_scopes_doctor_handback_watch_pid_and_sweep() {
        use crate::cli::lease_ensure::session::ProcInfo;

        let agy_pid = std::process::id();
        let child_pid = agy_pid + 100_000;
        let fake_tree = |pid: u32| -> Option<ProcInfo> {
            if pid == child_pid {
                Some(ProcInfo {
                    ppid: agy_pid,
                    comm: "zsh".into(),
                })
            } else if pid == agy_pid {
                Some(ProcInfo {
                    ppid: 1,
                    comm: "agy".into(),
                })
            } else {
                None
            }
        };
        let conv_a = "11111111-2222-3333-4444-555555555555";
        let conv_b = "99999999-2222-3333-4444-555555555555";
        let sweep_a = pr_lease::resolve_sweep(None, Some(agy_pid), |k| {
            (k == "ANTIGRAVITY_CONVERSATION_ID").then(|| conv_a.to_string())
        });
        assert_ne!(
            sweep_a,
            pr_lease::resolve_sweep(None, Some(agy_pid), |k| {
                (k == "ANTIGRAVITY_CONVERSATION_ID").then(|| conv_b.to_string())
            })
        );
        let holder_a = holder(Role::Doctor, &pr_lease::published_host(), &sweep_a);

        let _env = isolated_env();
        let env_a = |k: &str| match k {
            "ANTIGRAVITY_AGENT" => Some("1".into()),
            "ANTIGRAVITY_CONVERSATION_ID" => Some(conv_a.into()),
            _ => None,
        };
        let env_b = |k: &str| match k {
            "ANTIGRAVITY_AGENT" => Some("1".into()),
            "ANTIGRAVITY_CONVERSATION_ID" => Some(conv_b.into()),
            _ => None,
        };

        // Direct `agy_pid`, child-script `child_pid`, and omitted `--watch-pid`
        // (`None`) inside conversation A all resolve to the exact same lease.
        assert_eq!(
            can_act_with(
                &[fresh(10, &holder_a)],
                Mode::Doctor,
                Some(agy_pid),
                child_pid,
                env_a,
                fake_tree
            ),
            Some(true)
        );
        assert_eq!(
            can_act_with(
                &[fresh(10, &holder_a)],
                Mode::Doctor,
                Some(child_pid),
                child_pid,
                env_a,
                fake_tree
            ),
            Some(true)
        );
        assert_eq!(
            can_act_with(&[fresh(10, &holder_a)], Mode::Doctor, None, child_pid, env_a, fake_tree),
            Some(true)
        );
        // Conversation B sharing the same `agy_pid` must not treat A's lease as its own.
        assert_eq!(
            can_act_with(&[fresh(10, &holder_a)], Mode::Doctor, None, child_pid, env_b, fake_tree),
            Some(false)
        );
    }
}
