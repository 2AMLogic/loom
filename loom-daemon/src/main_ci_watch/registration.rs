//! Daemon-side admission. The worker may have a completely separate clone.
//! Resolve the store from the daemon's own reconciliation roots and origin,
//! never from a worker-supplied path.

use std::path::{Path, PathBuf};

use super::{forge::GhForge, record::Store, tick};
use crate::types::Response;

pub(crate) fn register_on_daemon(
    fallback: &Path,
    repo: &str,
    pr: u64,
    head: &str,
    by: &str,
) -> Result<Response, String> {
    if !crate::claim_reconciliation::reconciliation_enabled() {
        return Err("main CI watch reconciliation is disabled".into());
    }
    let roots = crate::workspace_registry::WorkspaceRegistry::load_default()
        .map_err(|e| format!("cannot read the daemon workspace registry: {e}"))?
        .effective_roots(fallback);
    register_for_roots(&roots, Path::new(&crate::gh_invocation::gh_bin()), repo, pr, head, by)
}

pub(crate) fn register_for_roots(
    roots: &[PathBuf],
    gh: &Path,
    repo: &str,
    pr: u64,
    head: &str,
    by: &str,
) -> Result<Response, String> {
    let root = watch_root(roots, repo)?;
    if !crate::write_scope::gate_repo_with(&root, repo, gh, "main CI watch registration") {
        return Err(format!("the daemon cannot manage {repo}"));
    }
    let mut forge = GhForge::resolve(gh, &root).ok_or("cannot resolve the daemon forge")?;
    let nwo = forge.nwo().to_owned();
    if !nwo.eq_ignore_ascii_case(repo) {
        return Err("daemon and worker repository identities disagree".into());
    }
    let registration = tick::register(
        &mut forge,
        &Store::for_root(&root),
        &nwo,
        pr,
        head,
        by,
        chrono::Utc::now(),
    )?;
    let (tick::Registered::New(w) | tick::Registered::Already(w)) = registration;
    Ok(Response::MainCiWatchRegistered {
        repo: w.repo,
        pr: w.pr,
        head: w.head,
        state: w.state.token().into(),
        root,
    })
}

fn watch_root(roots: &[PathBuf], repo: &str) -> Result<PathBuf, String> {
    let mut matching = roots.iter().filter(|root| {
        crate::release_resolve::host::repo_slug(root)
            .is_some_and(|slug| slug.eq_ignore_ascii_case(repo))
    });
    let root = matching
        .next()
        .ok_or_else(|| format!("no reconciled workspace for {repo}"))?;
    if matching.next().is_some() {
        return Err(format!("multiple reconciled workspaces for {repo}"));
    }
    Ok(root.clone())
}
