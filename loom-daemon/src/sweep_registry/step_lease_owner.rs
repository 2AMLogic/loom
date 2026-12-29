//! Who holds a step's claim, read from its role-keyed lease (Issue #11898).
//!
//! When a step dies, the reaper restores its claim unless a newer claimant
//! holds the item. For a non-Builder step the label is no evidence of who
//! that is: the daemon pre-takes only the role-keyed lease
//! (`loom-daemon lease pr claim --role <role>`), and the role prompt applies
//! the label itself, at a time of its own. So the question is asked of the
//! lease: is the role's earliest live lease on the item still this step's
//! (its sweep id), or someone else's?
//!
//! This is a reader of the `loom:pr-lease` family `cli/pr_lease.rs` writes,
//! and the home of that family's shared record syntax (#16540): the three
//! first-line prefixes, [`role_lease_fields`] (which reads the first three
//! marker tokens only, like every reader of the family) and the
//! `{id, updated_at, body}` row decode, all of which `cli/pr_lease.rs` builds
//! its own `parse_record` on. This reader applies the same liveness rule: a
//! lease is live while its `updated_at` is inside the lease TTL and no later
//! yield record names the same identity. The CLI's tests pin the two parsers
//! to each other.
//!
//! The lease alone misses one claimant: an attended session that claims by
//! label only (Doctor, `doctor.md`; the Curator path, `curator.md`) takes no
//! lease. So the same read also bounds this step's **own** lease
//! ([`own_lease_end`]), and a claim label applied after the step started
//! that this lease does not cover is someone else's (#11969,
//! [`super::step_reap::label_claimed_elsewhere`]).
//!
//! Fail-open, like every release-path probe: an unreadable list, or no live
//! lease of the role and no foreign label, is "not held elsewhere", so the
//! claim is restored.
//!
//! A Curator's or a promotion's claim may be on the captain's record alone
//! (#18065), so for those two the record is asked first: a row for another
//! claimant holds the item. A step that was itself record-only has no lease
//! to bound it: the record says when its claim ended, and with no answer it
//! covered the claim no longer than a lease nothing renewed would have.

use super::*;
use crate::fleet_dispatch::worker::{self, Held};
use crate::gh_invocation::AccessIntent;
use crate::step_role::StepRole;

/// The role-keyed lease family's first-line prefixes: the one definition the
/// writer (`cli/pr_lease.rs`) and every reader share.
pub const ROLE_LEASE_PREFIX: &str = "<!-- loom:pr-lease role=";
pub const ROLE_YIELD_PREFIX: &str = "<!-- loom:pr-lease-yield role=";
pub const ROLE_RELEASED_PREFIX: &str = "<!-- loom:pr-lease-released role=";

/// What one role-lease comment's first line records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleLeaseKind {
    Lease,
    Yield,
    Released,
}

/// One parsed role-lease record: kind, role token, host, sweep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleLeaseRecord {
    pub kind: RoleLeaseKind,
    pub role: String,
    pub host: String,
    pub sweep: String,
}

/// The required fields of a role-lease marker's first line, as
/// [`role_lease_fields`] reads them.
#[derive(Debug)]
pub struct RoleLeaseFields<'a> {
    pub kind: RoleLeaseKind,
    /// The role token as written: any token is accepted here, and a caller
    /// that knows the roles checks it itself.
    pub role: &'a str,
    pub host: &'a str,
    pub sweep: &'a str,
    /// The first line's tokens after `sweep=`, unread: an optional `step=`,
    /// a yield's `earliest_host=`/`earliest_sweep=`, a release's fields.
    pub rest: std::str::SplitWhitespace<'a>,
}

/// Recognize a role-lease comment body's first line and read its three
/// required tokens. Pure. Nothing past `sweep=` is interpreted: the role is
/// returned as written and [`RoleLeaseFields::rest`] is the caller's.
#[must_use]
pub fn role_lease_fields(body: &str) -> Option<RoleLeaseFields<'_>> {
    let first = body.lines().next()?;
    // The yield/released prefixes extend the lease prefix's `loom:pr-lease`,
    // so they are tried first.
    let (kind, rest) = if let Some(rest) = first.strip_prefix(ROLE_YIELD_PREFIX) {
        (RoleLeaseKind::Yield, rest)
    } else if let Some(rest) = first.strip_prefix(ROLE_RELEASED_PREFIX) {
        (RoleLeaseKind::Released, rest)
    } else {
        (RoleLeaseKind::Lease, first.strip_prefix(ROLE_LEASE_PREFIX)?)
    };
    let rest = rest.trim_end().strip_suffix("-->")?;
    let mut tokens = rest.split_whitespace();
    let role = tokens.next()?;
    let host = tokens.next()?.strip_prefix("host=")?;
    let sweep = tokens.next()?.strip_prefix("sweep=")?;
    if role.is_empty() || host.is_empty() || sweep.is_empty() {
        return None;
    }
    Some(RoleLeaseFields {
        kind,
        role,
        host,
        sweep,
        rest: tokens,
    })
}

/// Parse a role-lease comment body's first line. Pure: the role token is
/// taken as written and anything past `sweep=` is ignored.
#[must_use]
pub fn parse_role_lease(body: &str) -> Option<RoleLeaseRecord> {
    let RoleLeaseFields {
        kind,
        role,
        host,
        sweep,
        ..
    } = role_lease_fields(body)?;
    Some(RoleLeaseRecord {
        kind,
        role: role.to_string(),
        host: host.to_string(),
        sweep: sweep.to_string(),
    })
}

/// One role-lease comment as read off the forge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleLeaseRow {
    pub id: u64,
    pub updated_at: DateTime<Utc>,
    pub body: String,
}

impl RoleLeaseRow {
    pub(crate) fn from_comment(value: &serde_json::Value) -> Option<Self> {
        Some(Self {
            id: value.get("id")?.as_u64()?,
            updated_at: DateTime::parse_from_rfc3339(value.get("updated_at")?.as_str()?)
                .ok()?
                .with_timezone(&Utc),
            body: value.get("body")?.as_str()?.to_string(),
        })
    }
}

/// Parse the read's NDJSON (`{id, updated_at, body}` per line — never a
/// `[...]` array, which `--paginate` corrupts, #4637). Malformed lines drop.
#[must_use]
pub fn parse_role_lease_rows(ndjson: &[u8]) -> Vec<RoleLeaseRow> {
    String::from_utf8_lossy(ndjson)
        .lines()
        .filter_map(|line| {
            let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
            RoleLeaseRow::from_comment(&v)
        })
        .collect()
}

/// The sweep id holding `role`'s earliest live lease among `rows` at `now`,
/// `None` when no lease of the role is live. Pure; the same rule as
/// `pr_lease::live_leases`.
#[must_use]
pub fn earliest_live_holder(
    rows: &[RoleLeaseRow],
    role: &str,
    now: DateTime<Utc>,
    ttl: chrono::Duration,
) -> Option<String> {
    let parsed: Vec<(&RoleLeaseRow, RoleLeaseRecord)> = rows
        .iter()
        .filter_map(|r| parse_role_lease(&r.body).map(|p| (r, p)))
        .filter(|(_, p)| p.role == role)
        .collect();
    parsed
        .iter()
        .filter(|(r, p)| p.kind == RoleLeaseKind::Lease && now - r.updated_at < ttl)
        .filter(|(r, p)| {
            !parsed.iter().any(|(y, q)| {
                q.kind == RoleLeaseKind::Yield
                    && y.id > r.id
                    && q.host == p.host
                    && q.sweep == p.sweep
            })
        })
        .min_by_key(|(r, _)| r.id)
        .map(|(_, p)| p.sweep.clone())
}

/// When `sweep`'s own `role` lease stopped covering the item, among `rows`:
/// a released (or reaped) record's time, a later yield record's time, or else
/// the last renewal plus `ttl` (a lease still live ends in the future). The
/// latest over the sweep's records; `None` when it has none. Pure.
#[must_use]
pub fn own_lease_end(
    rows: &[RoleLeaseRow],
    role: &str,
    sweep: &str,
    ttl: chrono::Duration,
) -> Option<DateTime<Utc>> {
    let ours: Vec<(&RoleLeaseRow, RoleLeaseKind)> = rows
        .iter()
        .filter_map(|r| parse_role_lease(&r.body).map(|p| (r, p)))
        .filter(|(_, p)| p.role == role && p.sweep == sweep)
        .map(|(r, p)| (r, p.kind))
        .collect();
    ours.iter()
        .filter_map(|(r, kind)| match kind {
            RoleLeaseKind::Released => Some(r.updated_at),
            RoleLeaseKind::Yield => None,
            RoleLeaseKind::Lease => Some(
                ours.iter()
                    .filter(|(y, k)| *k == RoleLeaseKind::Yield && y.id > r.id)
                    .map(|(y, _)| y.updated_at)
                    .min()
                    .unwrap_or(r.updated_at + ttl),
            ),
        })
        .max()
}

/// The lease TTL (`LOOM_LEASE_TTL_MINUTES`, the bin crate's liveness rule).
pub(super) fn lease_ttl() -> chrono::Duration {
    let ttl_minutes = crate::claim_reconciliation::resolve_lease_ttl_minutes();
    #[allow(clippy::cast_possible_truncation)]
    chrono::Duration::seconds((ttl_minutes * 60.0) as i64)
}

impl SweepRegistry {
    /// Every trusted role-lease comment on `item`; `None` when unreadable.
    pub(crate) fn read_role_lease_rows(&self, item: u32) -> Option<Vec<RoleLeaseRow>> {
        self.read_role_lease_rows_with_policy(item, false)
    }

    pub(crate) fn read_roll_role_lease_rows(&self, item: u32) -> Option<Vec<RoleLeaseRow>> {
        self.read_role_lease_rows_with_policy(item, true)
    }

    fn read_role_lease_rows_with_policy(
        &self,
        item: u32,
        strict: bool,
    ) -> Option<Vec<RoleLeaseRow>> {
        if self.config.skip_label_flip {
            return None;
        }
        let (owner, repo) = self.resolve_owner_repo()?;
        let gh = self.resolved_gh();
        let query = crate::forge_check_claim::lease_comments_query_suffix(
            Utc::now(),
            crate::claim_reconciliation::resolve_lease_ttl_minutes(),
        );
        let mut cmd = self.gh_inv("guard.role_lease_comments", AccessIntent::Read, &gh);
        cmd = cmd
            .arg("api")
            .arg(format!("repos/{owner}/{repo}/issues/{item}/comments{query}"))
            .arg("--paginate")
            .arg("--jq")
            .arg(format!(
                r#".[] | select(.body | startswith("<!-- loom:pr-lease")) | {{id: .id, updated_at: .updated_at, body: .body, {author}}}"#,
                author = crate::comment_trust::records::AUTHOR_JQ,
            ));
        let output = self.run_counted(cmd).ok().flatten()?;
        if !output.status.success() {
            return None;
        }
        // #9548: an untrusted author's lease is prose; it holds nothing.
        let policy = crate::comment_trust::TrustPolicy::for_root(&self.config.workspace_root);
        if strict
            && String::from_utf8_lossy(&output.stdout).lines().any(|line| {
                !serde_json::from_str::<serde_json::Value>(line).is_ok_and(|v| v.is_object())
            })
        {
            return None;
        }
        let trusted = policy.trusted_ndjson(&output.stdout);
        let rows = parse_role_lease_rows(&trusted);
        if strict
            && (rows.len()
                != String::from_utf8_lossy(&trusted)
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                    .count()
                || rows
                    .iter()
                    .any(|row| crate::cli::pr_lease::parse_record(&row.body).is_none()))
        {
            return None;
        }
        Some(rows)
    }

    /// What the captain's record says of the claim of the ending step
    /// `sweep_id` (#18065): `Err(())` when the item is another claimant's, or
    /// cannot be shown to be this step's and so is left alone; `Ok(Some(t))`
    /// when the step ran record-only and its claim covered the item up to
    /// `t`; `Ok(None)` when the thread decides.
    fn record_claim_end(
        &self,
        item: u32,
        role: StepRole,
        sweep_id: &str,
        started_at: DateTime<Utc>,
    ) -> std::result::Result<Option<DateTime<Utc>>, ()> {
        if !matches!(role, StepRole::Curator | StepRole::ChampionPromote) {
            return Ok(None);
        }
        let root = &self.config.workspace_root;
        let record_only = crate::pr_lease_reap::record_only_path(root, sweep_id).exists();
        let held = worker::held(root, item);
        if held
            .as_ref()
            .is_some_and(|h| worker::held_by_another(h, role))
        {
            return Err(());
        }
        if !record_only {
            return Ok(None);
        }
        let now = Utc::now();
        match held {
            Some(Held::Row { .. }) => Ok(Some(now)),
            Some(Held::Lapsed { ended_ago_s }) => Ok(i64::try_from(ended_ago_s)
                .ok()
                .and_then(chrono::Duration::try_seconds)
                .map(|ago| now - ago)),
            Some(Held::Free) => Ok(None),
            // No answer: nobody else can have been granted an item whose
            // claim is younger than a lease's life.
            None | Some(Held::Rebuilding) if now - started_at < lease_ttl() => Ok(Some(now)),
            None | Some(Held::Rebuilding) => Err(()),
        }
    }

    /// Whether a non-Builder step `sweep_id` that started at `started_at`
    /// no longer holds `item`, from one read of the role leases:
    ///
    /// - `role`'s earliest live lease belongs to another sweep (#11898); or
    /// - the role's claim label was applied after the step started and while
    ///   no lease of this step's was live (#11969): a label-only claimant;
    /// - or the captain's record says so (#18065, module docs).
    ///
    /// Fail-open: an unreadable lease list or label time is `false`.
    pub(crate) fn step_lease_held_elsewhere(
        &self,
        item: u32,
        role: StepRole,
        sweep_id: &str,
        started_at: DateTime<Utc>,
    ) -> bool {
        let Ok(record_end) = self.record_claim_end(item, role, sweep_id, started_at) else {
            return true;
        };
        let Some(rows) = self.read_role_lease_rows(item) else {
            return false;
        };
        let ttl = lease_ttl();
        if earliest_live_holder(&rows, role.role_name(), Utc::now(), ttl)
            .is_some_and(|holder| holder != sweep_id)
        {
            return true;
        }
        let Some(claim) = role.claim_label() else {
            return false;
        };
        let own_end = own_lease_end(&rows, role.role_name(), sweep_id, ttl).or(record_end);
        self.fetch_label_applied_at(item, claim)
            .is_some_and(|at| super::step_reap::label_claimed_elsewhere(at, started_at, own_end))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn row(id: u64, age_min: i64, body: &str) -> RoleLeaseRow {
        RoleLeaseRow {
            id,
            updated_at: Utc::now() - chrono::Duration::minutes(age_min),
            body: body.to_string(),
        }
    }

    fn ttl() -> chrono::Duration {
        chrono::Duration::minutes(15)
    }

    #[test]
    fn parses_each_record_kind_and_ignores_extra_tokens() {
        let lease =
            parse_role_lease("<!-- loom:pr-lease role=curator host=h sweep=s step=curator -->\nx")
                .unwrap();
        assert_eq!(
            (lease.kind, lease.role.as_str(), lease.sweep.as_str()),
            (RoleLeaseKind::Lease, "curator", "s")
        );
        let y = parse_role_lease(
            "<!-- loom:pr-lease-yield role=judge host=h sweep=s earliest_host=a earliest_sweep=b -->",
        )
        .unwrap();
        assert_eq!(y.kind, RoleLeaseKind::Yield);
        let r =
            parse_role_lease("<!-- loom:pr-lease-released role=judge host=h sweep=s -->").unwrap();
        assert_eq!(r.kind, RoleLeaseKind::Released);
        assert!(parse_role_lease("<!-- loom:lease host=h sweep=s -->").is_none());
        assert!(parse_role_lease("<!-- loom:pr-lease role=judge host= sweep=s -->").is_none());
    }

    /// #16540: the shared recognizer takes the role token as written and
    /// hands back what follows `sweep=` unread; a missing or empty required
    /// token, or a line that is not a family marker, is rejected.
    #[test]
    fn role_lease_fields_reads_the_required_tokens_and_leaves_the_rest() {
        let f = role_lease_fields(
            "<!-- loom:pr-lease role=stranger host=h sweep=s step=judge head=abc -->\nprose",
        )
        .unwrap();
        assert_eq!((f.kind, f.role, f.host, f.sweep), (RoleLeaseKind::Lease, "stranger", "h", "s"));
        assert_eq!(f.rest.collect::<Vec<_>>(), ["step=judge", "head=abc"]);
        let mut bare =
            role_lease_fields("<!-- loom:pr-lease role=judge host=h sweep=s -->").unwrap();
        assert_eq!(bare.rest.next(), None);

        for body in [
            "<!-- loom:pr-lease role=judge sweep=s -->",
            "<!-- loom:pr-lease role=judge host=h -->",
            "<!-- loom:pr-lease role=judge host=h sweep= -->",
            "<!-- loom:pr-lease judge host=h sweep=s -->",
            "<!-- loom:lease host=h sweep=s -->",
            "prose",
        ] {
            assert!(role_lease_fields(body).is_none(), "{body}");
            assert!(parse_role_lease(body).is_none(), "{body}");
        }
    }

    #[test]
    fn the_earliest_live_lease_of_the_role_holds() {
        let rows = [
            row(1, 30, "<!-- loom:pr-lease role=curator host=a sweep=old -->"),
            row(2, 1, "<!-- loom:pr-lease role=judge host=a sweep=judge -->"),
            row(3, 1, "<!-- loom:pr-lease role=curator host=b sweep=mine -->"),
            row(4, 1, "<!-- loom:pr-lease role=curator host=c sweep=later -->"),
        ];
        // `old` aged out; `judge` is another role.
        assert_eq!(
            earliest_live_holder(&rows, "curator", Utc::now(), ttl()).as_deref(),
            Some("mine")
        );
    }

    #[test]
    fn a_yielded_or_released_lease_holds_nothing() {
        let rows = [
            row(1, 1, "<!-- loom:pr-lease role=doctor host=a sweep=first -->"),
            row(2, 1, "<!-- loom:pr-lease-yield role=doctor host=a sweep=first earliest_host=b earliest_sweep=x -->"),
            row(3, 1, "<!-- loom:pr-lease-released role=doctor host=b sweep=second -->"),
        ];
        assert_eq!(earliest_live_holder(&rows, "doctor", Utc::now(), ttl()), None);
    }

    /// #11969: the step's own lease ends at its release, at a later yield, or
    /// at the last renewal plus the TTL; other sweeps and roles do not count.
    #[test]
    fn own_lease_end_reads_release_yield_or_ttl() {
        let at = |id: u64, age: i64, body: &str| row(id, age, body);
        let rows = [
            at(1, 20, "<!-- loom:pr-lease-released role=doctor host=a sweep=mine -->"),
            at(2, 1, "<!-- loom:pr-lease role=doctor host=b sweep=peer -->"),
            at(3, 1, "<!-- loom:pr-lease role=judge host=a sweep=mine -->"),
        ];
        let end = own_lease_end(&rows, "doctor", "mine", ttl()).unwrap();
        assert_eq!(end, rows[0].updated_at, "released: the release time");
        assert_eq!(own_lease_end(&rows, "doctor", "nobody", ttl()), None);

        let live = [at(
            1,
            2,
            "<!-- loom:pr-lease role=curator host=a sweep=mine -->",
        )];
        let end = own_lease_end(&live, "curator", "mine", ttl()).unwrap();
        assert_eq!(end, live[0].updated_at + ttl(), "live: renewal plus TTL");
        assert!(end > Utc::now());

        let yielded = [
            at(1, 10, "<!-- loom:pr-lease role=curator host=a sweep=mine -->"),
            at(2, 9, "<!-- loom:pr-lease-yield role=curator host=a sweep=mine earliest_host=b earliest_sweep=x -->"),
        ];
        assert_eq!(
            own_lease_end(&yielded, "curator", "mine", ttl()),
            Some(yielded[1].updated_at),
            "yielded: the yield time"
        );
    }

    #[test]
    fn rows_parse_from_ndjson_and_drop_malformed_lines() {
        let nd = b"{\"id\":7,\"updated_at\":\"2026-10-14T10:00:00Z\",\"body\":\"<!-- loom:pr-lease role=judge host=h sweep=s -->\"}\nnot json\n";
        let rows = parse_role_lease_rows(nd);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, 7);
    }

    #[test]
    fn lease_comments_query_suffix_bounds_since_and_sets_per_page_100() {
        let now = DateTime::parse_from_rfc3339("2026-12-21T17:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        // Default 15-minute TTL clamps up to the 48h minimum lookback.
        assert_eq!(
            crate::forge_check_claim::lease_comments_query_suffix(now, 15.0),
            "?since=2026-12-19T17:00:00Z&per_page=100"
        );
        // A custom TTL whose 4x window exceeds 48h expands the lookback proportionally.
        assert_eq!(
            crate::forge_check_claim::lease_comments_query_suffix(now, 24.0 * 60.0),
            "?since=2026-12-17T17:00:00Z&per_page=100"
        );
    }
}
