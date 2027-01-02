//! The tick's snapshot, for readers that run outside the tick (#12307).
//!
//! The step driver publishes each repo its gather read; the blocked-queue
//! gauge, quarantine reconciliation and claim reconciliation read their
//! listing from it when the chain is the mirror's worklist
//! ([`BackendKind::Mirror`]), so they make no listing of their own. On any
//! other chain they list as before ([`Lookup::NotMirror`]).
//!
//! A repo's entry is replaced when a later tick reads it again and is never
//! dropped, so a repo a deadline-truncated tick skipped is served from its
//! last read, however old: the readers act on listings only after live
//! checks of their own (`scan_issue`, `mergeable_of`, PR state). A repo the
//! snapshot has never read is [`Lookup::Absent`]: the reader treats it as a
//! failed listing, never as an empty one, unless it can ask for one
//! ([`on_demand`], #12314).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use std::time::{Duration, Instant};

use super::{BackendKind, Chain, Discovery, RepoSnapshot, Target, TickSnapshot};

static LATEST: Mutex<BTreeMap<String, Arc<RepoSnapshot>>> = Mutex::new(BTreeMap::new());

/// What a reader finds for one workspace.
#[derive(Debug, Clone)]
pub enum Lookup {
    /// The chain is not the mirror's: list the repo as before.
    NotMirror,
    /// Mirror chain, and no tick has read this repo (or it has no
    /// `github.com` slug): the reader must not list, and must not read this
    /// as "no items".
    Absent,
    /// The repo's part of the latest snapshot.
    Repo(Arc<RepoSnapshot>),
}

fn latest() -> std::sync::MutexGuard<'static, BTreeMap<String, Arc<RepoSnapshot>>> {
    LATEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Record every repo `snapshot` read. A no-op unless it is a mirror tick.
pub fn publish(snapshot: &TickSnapshot) {
    if snapshot.kind() != BackendKind::Mirror {
        return;
    }
    let mut latest = latest();
    for repo in snapshot.repos() {
        latest.insert(repo.slug.to_ascii_lowercase(), repo);
    }
}

/// The latest snapshot's part for the workspace at `root`.
#[must_use]
pub fn lookup(root: &Path) -> Lookup {
    if Chain::for_root(root).backend() != BackendKind::Mirror {
        return Lookup::NotMirror;
    }
    lookup_slug(crate::forge_mirror::resolve_repo(Some(root), None).as_deref())
}

fn lookup_slug(slug: Option<&str>) -> Lookup {
    slug.and_then(|s| latest().get(&s.to_ascii_lowercase()).cloned())
        .map_or(Lookup::Absent, Lookup::Repo)
}

/// How long an on-demand snapshot is reused by a later reader of the same
/// repo.
const ON_DEMAND_TTL: Duration = Duration::from_secs(30);

/// The discovery state of snapshots taken outside the step tick (#12314).
struct OnDemand {
    discovery: Discovery,
    /// Per repo (lowercase slug) [`on_demand`] asked for alone: when, and the
    /// snapshot (#18139).
    ticks: BTreeMap<String, (Instant, Arc<TickSnapshot>)>,
}

impl OnDemand {
    fn new() -> Self {
        Self {
            discovery: Discovery::unseeded(crate::work_finder::resolve_interval()),
            ticks: BTreeMap::new(),
        }
    }

    /// One snapshot naming `slugs`.
    fn take(&mut self, chain: Chain, slugs: &[String]) -> Arc<TickSnapshot> {
        Arc::new(self.discovery.begin_tick(chain, chrono::Utc::now(), slugs))
    }
}

static ON_DEMAND: Mutex<Option<OnDemand>> = Mutex::new(None);

fn on_demand_state() -> std::sync::MutexGuard<'static, Option<OnDemand>> {
    ON_DEMAND
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The workspace's part of a snapshot taken now, for a reader that runs
/// before the first step tick (quarantine reconciliation's startup pass,
/// #12314). A pass over several roots names them together first ([`prime`])
/// and comes here only for a root that did not.
///
/// The repo is published like a tick's, and the mirror's worklist and ETag
/// stay behind for the step driver ([`take_mirror_seed`]), so its first tick
/// asks conditionally and gets a `304` instead of a second full worklist
/// when it names exactly the same repos.
///
/// # Errors
///
/// The workspace has no `github.com` slug, or no tier answered for it.
pub fn on_demand(gh_bin: &Path, root: &Path) -> anyhow::Result<Arc<RepoSnapshot>> {
    let target = github_target(gh_bin, root)?;
    let key = target.key();
    let mut state = on_demand_state();
    let state = state.get_or_insert_with(OnDemand::new);
    let tick = match state.ticks.get(&key) {
        Some((at, tick)) if at.elapsed() < ON_DEMAND_TTL => tick.clone(),
        _ => {
            let tick = state.take(Chain::for_root(root), std::slice::from_ref(&key));
            state.ticks.insert(key, (Instant::now(), tick.clone()));
            tick
        }
    };
    read(&tick, &target)
}

/// The workspace's `github.com` repo.
fn github_target(gh_bin: &Path, root: &Path) -> anyhow::Result<Target> {
    let slug =
        crate::forge_mirror::resolve_repo(Some(root), None).ok_or_else(|| absent_error(root))?;
    Ok(Target {
        slug,
        gh_bin: gh_bin.to_path_buf(),
        root_dir: root.to_path_buf(),
        off_mirror: None,
    })
}

/// `target`'s part of `tick`, published.
fn read(tick: &TickSnapshot, target: &Target) -> anyhow::Result<Arc<RepoSnapshot>> {
    let repo = tick.repo(target);
    publish(tick);
    repo
}

/// The one snapshot of a startup pass over several roots (#18139), held by
/// the pass itself: however long its earlier roots take, and whenever the
/// step driver takes the mirror seed ([`take_mirror_seed`]), its later roots
/// are still served from it.
#[derive(Default)]
pub struct Primed {
    /// The lowercase slugs the snapshot's requests named.
    slugs: BTreeSet<String>,
    tick: Option<Arc<TickSnapshot>>,
}

impl Primed {
    /// The workspace's part of the pass's snapshot, or of one taken now
    /// ([`on_demand`]) when the pass did not name it.
    ///
    /// # Errors
    ///
    /// As [`on_demand`].
    pub fn repo(&self, gh_bin: &Path, root: &Path) -> anyhow::Result<Arc<RepoSnapshot>> {
        let target = github_target(gh_bin, root)?;
        match &self.tick {
            Some(tick) if self.slugs.contains(&target.key()) => read(tick, &target),
            _ => on_demand(gh_bin, root),
        }
    }
}

/// Ask for every mirror-mode root of a startup pass at once (#18139): a
/// worklist request answers only for the repos it names, so without this each
/// root's [`on_demand`] would be a request, and a slow mirror a wait, of its
/// own. Sends nothing when no root is on the mirror's worklist.
#[must_use]
pub fn prime(roots: &[PathBuf]) -> Primed {
    let mut chain = None;
    let mut slugs = Vec::new();
    for root in roots {
        let own = Chain::for_root(root);
        if own.backend() != BackendKind::Mirror {
            continue;
        }
        if let Some(slug) = crate::forge_mirror::resolve_repo(Some(root), None) {
            slugs.push(slug);
            chain.get_or_insert(own);
        }
    }
    let Some(chain) = chain else {
        return Primed::default();
    };
    let tick = on_demand_state()
        .get_or_insert_with(OnDemand::new)
        .take(chain, &slugs);
    Primed {
        slugs: slugs.into_iter().collect(),
        tick: Some(tick),
    }
}

/// The mirror cache (last worklist and ETag) an on-demand snapshot left, for
/// the step driver's [`Discovery`] to start from. Taken once.
pub(super) fn take_mirror_seed() -> Option<super::mirror::MirrorBackend> {
    on_demand_state().take().map(|s| s.discovery.mirror)
}

/// The error a reader reports for [`Lookup::Absent`], so its caller treats
/// the listing as failed.
#[must_use]
pub fn absent_error(root: &Path) -> anyhow::Error {
    anyhow::anyhow!(
        "discovery: {} is not in the tick's snapshot (mirror mode lists nothing itself)",
        root.display()
    )
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    pub(crate) fn repo(slug: &str) -> RepoSnapshot {
        RepoSnapshot {
            slug: slug.to_string(),
            source: super::super::Source::Worklist,
            tier: super::super::Tier::Mirror,
            status: super::super::RepoStatus::Ok,
            rows: Vec::new(),
            pulls: Some(Vec::new()),
            extras: BTreeMap::new(),
            watermark: None,
        }
    }

    /// Forget the on-demand snapshot state.
    pub(crate) fn reset_on_demand() {
        *on_demand_state() = None;
    }

    /// Replace the published repos.
    pub(crate) fn set(repos: Vec<RepoSnapshot>) {
        let mut latest = latest();
        latest.clear();
        for repo in repos {
            latest.insert(repo.slug.to_ascii_lowercase(), Arc::new(repo));
        }
    }

    /// A workspace whose chain is the mirror's worklist and whose `origin`
    /// is `github.com/<slug>`, plus a `gh` that records every call in
    /// `calls.log` and fails: a reader that lists shows up there.
    pub(crate) struct MirrorRoot {
        pub(crate) dir: tempfile::TempDir,
        pub(crate) gh: std::path::PathBuf,
    }

    impl MirrorRoot {
        pub(crate) fn new(slug: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            std::fs::create_dir_all(root.join(".loom-local")).unwrap();
            std::fs::write(
                root.join(crate::config_resolver::LOCAL_CONFIG_REL),
                r#"{"forge":{"mirror":{"origin":"https://events.example.com","keyRef":"file:/k","discovery":"worklist"}}}"#,
            )
            .unwrap();
            for args in [
                vec!["init", "-q"],
                vec![
                    "remote",
                    "add",
                    "origin",
                    &format!("https://github.com/{slug}"),
                ],
            ] {
                let ok = std::process::Command::new("git")
                    .args(&args)
                    .current_dir(root)
                    .status()
                    .unwrap()
                    .success();
                assert!(ok, "git {args:?}");
            }
            let gh = root.join("fake-gh");
            std::fs::write(
                &gh,
                format!(
                    "#!/bin/sh\necho \"$*\" >> '{}'\nexit 1\n",
                    root.join("calls.log").display()
                ),
            )
            .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            Self { dir, gh }
        }

        pub(crate) fn path(&self) -> &Path {
            self.dir.path()
        }

        /// The `gh` calls made so far.
        pub(crate) fn gh_calls(&self) -> String {
            std::fs::read_to_string(self.dir.path().join("calls.log")).unwrap_or_default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{repo, set};
    use super::*;

    #[test]
    #[serial_test::serial]
    fn a_repo_is_found_by_its_lowercase_slug_and_an_unread_one_is_absent() {
        set(vec![repo("Acme/Widgets")]);
        assert!(matches!(lookup_slug(Some("acme/WIDGETS")), Lookup::Repo(_)));
        assert!(matches!(lookup_slug(Some("acme/other")), Lookup::Absent));
        assert!(matches!(lookup_slug(None), Lookup::Absent));
        set(Vec::new());
    }

    /// #12314: the worklist and ETag an on-demand snapshot left are the step
    /// driver's first tick's cache: it asks conditionally, a `304` reuses the
    /// worklist without a second full fetch, and the seed is taken once.
    #[test]
    #[serial_test::serial]
    fn the_on_demand_seed_makes_the_first_tick_conditional() {
        use super::super::mirror::Fetched;
        use super::super::{Mode, Target, Tier};
        use crate::forge_mirror::client::Conditional;

        let now = chrono::Utc::now();
        let chain = || Chain::fleet(Mode::Worklist, Tier::Gateway);
        let body = serde_json::json!({ "repos": { "acme/widgets": {
            "watermark": { "known": true, "repo": "acme/widgets", "latest_seq": 1,
                           "last_reconciled_at": "2026-10-16T08:00:00Z" },
            "items": [{ "number": 7, "type": "issue", "state": "open",
                        "labels": ["loom:blocked"] }],
        } } });

        // The on-demand snapshot's one full fetch, naming its one repo.
        let mut on_demand_discovery = Discovery::unseeded(Duration::from_secs(3600));
        on_demand_discovery.begin_mirror_tick_with(
            chain(),
            now,
            ["acme/widgets"],
            |slugs, etag| {
                assert_eq!(slugs, ["acme/widgets"], "the on-demand fetch names the root");
                assert_eq!(etag, None, "the on-demand fetch is unconditional");
                Fetched {
                    outcome: Ok(Conditional::Modified {
                        etag: Some("\"w1\"".to_string()),
                        body: body.clone(),
                    }),
                    latency: Duration::from_millis(1),
                }
            },
        );
        reset_on_demand_with(on_demand_discovery);

        // The first tick's Discovery starts from that seed and names the
        // same repo, so it is conditional.
        let mut first = Discovery::with_backstop(Duration::from_secs(3600));
        let mut requests = 0;
        let snap = first.begin_mirror_tick_with(chain(), now, ["acme/widgets"], |slugs, etag| {
            requests += 1;
            assert_eq!(slugs, ["acme/widgets"]);
            assert_eq!(etag, Some("\"w1\""), "the first tick must be conditional");
            Fetched {
                outcome: Ok(Conditional::NotModified),
                latency: Duration::from_millis(1),
            }
        });
        assert_eq!(requests, 1);
        let target = Target {
            slug: "acme/widgets".to_string(),
            gh_bin: std::path::PathBuf::from("gh"),
            root_dir: std::path::PathBuf::from("."),
            off_mirror: None,
        };
        assert_eq!(snap.repo(&target).unwrap().rows.len(), 1, "the 304 reused the worklist");
        assert_eq!(snap.stats().not_modified, Some(true));

        // Taken once: a later Discovery starts cold (unconditional).
        assert!(take_mirror_seed().is_none());
        let mut later = Discovery::with_backstop(Duration::from_secs(3600));
        later.begin_mirror_tick_with(chain(), now, ["acme/widgets"], |_, etag| {
            assert_eq!(etag, None);
            Fetched {
                outcome: Err(crate::forge_mirror::client::MirrorError::Status(503)),
                latency: Duration::from_millis(1),
            }
        });
    }

    /// #18139: a startup pass over several roots names them to the mirror in
    /// one request, each root's read is served from it, and a root on another
    /// chain is not named.
    #[test]
    #[serial_test::serial]
    fn a_primed_startup_pass_is_one_request_for_every_mirror_root() {
        use super::test_support::{reset_on_demand, MirrorRoot};
        let (base, seen) = crate::discovery::tests::strict_mirror(|_| Duration::ZERO);
        let _mirror = crate::discovery::tests::LiveMirror::at(&base);
        reset_on_demand();
        let roots = [MirrorRoot::new("Acme/Widgets"), MirrorRoot::new("acme/old")];
        let direct = tempfile::tempdir().unwrap();

        let none = prime(&[direct.path().to_path_buf()]);
        assert!(none.tick.is_none());
        assert!(seen.lock().unwrap().is_empty(), "no mirror root, no request");

        let mut paths: Vec<PathBuf> = roots.iter().map(|r| r.path().to_path_buf()).collect();
        paths.push(direct.path().to_path_buf());
        let primed = prime(&paths);
        for root in &roots {
            let repo = primed.repo(&root.gh, root.path()).unwrap();
            assert_eq!((repo.tier, repo.rows.len()), (crate::discovery::Tier::Mirror, 1));
            assert_eq!(root.gh_calls(), "", "a vouched root lists nothing");
            // The step driver starts mid-pass and takes the seed, and with it
            // the process-wide on-demand state: the pass keeps its snapshot.
            let _driver = Discovery::default();
            assert!(on_demand_state().is_none());
        }

        reset_on_demand();
        set(Vec::new());
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].repos, Some(vec!["acme/old".into(), "acme/widgets".into()]));
    }

    fn reset_on_demand_with(discovery: Discovery) {
        *on_demand_state() = Some(OnDemand {
            discovery,
            ticks: BTreeMap::new(),
        });
    }

    #[test]
    #[serial_test::serial]
    fn a_non_mirror_chain_is_not_served_from_the_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        set(vec![repo("acme/widgets")]);
        assert!(matches!(lookup(dir.path()), Lookup::NotMirror));
        set(Vec::new());
    }
}
