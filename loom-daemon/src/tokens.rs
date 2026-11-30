//! Token-pool sizing for the autonomous work finder (#3811, Phase B of epic
//! #3809).
//!
//! The multi-account token pool lives at `{workspace}/.loom/tokens/` — one
//! `<account>.token` file per rotated Claude OAuth account, materialized by
//! `loom-tokens bootstrap` (see CLAUDE.md → "Multi-Account Token Pool"). Each
//! dispatched sweep child consumes exactly one account via `spawn-claude.sh`, so
//! the **pool size is the hard ceiling on concurrent autonomous sweeps** — a cap
//! above it would over-subscribe an account (two live sweeps sharing one OAuth
//! token, defeating the rotation that spreads weekly-limit load).
//!
//! [`token_pool_size`] counts the `*.token` files in the pool directory
//! [`crate::tokens_pool::paths::resolve_tokens_dir`] picks for the workspace:
//! the per-repo pool above when it is valid, else the shared machine-level pool.
//! The sibling bookkeeping files the rotation logic writes there — `index.json`,
//! `.ranking`, `.allowlist`, `.bad_tokens`, `.failure_counts` — are **not**
//! `*.token` files and so are naturally excluded by the suffix filter.
//!
//! # Bad-token-aware counting is a deliberate follow-up
//!
//! A fully-accurate *usable* pool size would subtract accounts currently listed
//! in `.bad_tokens` (auth failures / exhaustion). That entails mirroring
//! `loom_tools.tokens.bad_tokens`' reason-aware TTL + word-boundary parsing —
//! meaningful scope the #3811 curator note explicitly permits deferring. This
//! first pass counts `*.token` files; the spawn path itself already skips
//! bad-marked tokens and hard-fails (`EX_CONFIG`) when the usable pool is empty,
//! so an over-count here at most defers one issue to the next tick rather than
//! over-subscribing (the claim lock + registry dedup still hold). Bad-token-aware
//! subtraction is tracked as a follow-up.

use crate::tokens_pool::paths::is_token_file;
use std::path::Path;

pub use crate::tokens_pool::account_registry::account_capacity;

/// Count the `*.token` files directly under `dir` (no recursion).
fn count_token_files(dir: &Path) -> usize {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return 0,
    };
    entries.filter_map(Result::ok).filter(is_token_file).count()
}

/// Count the `*.token` files in the pool that selection would actually use for
/// `workspace_root` — the size of the multi-account rotation pool, and the hard
/// ceiling on concurrent autonomous sweeps.
///
/// Resolution *is* [`crate::tokens_pool::paths::resolve_tokens_dir`] (issue
/// #3938): this function delegates to it rather than keeping a private copy, so
/// the cap can never disagree with the pool selection resolves — the per-repo
/// pool at `{workspace_root}/.loom/tokens/` when it holds tokens **and does not
/// live inside a git worktree** (issue #9135), else the shared machine-level
/// pool (`~/.loom/tokens`, override `LOOM_SHARED_TOKENS_DIR`). Without this
/// fallback the multi-workspace work finder measured 0 tokens for a consumer
/// repo that had no pool of its own even though a shared pool existed — the
/// accounting the spawn path then contradicted by succeeding via the shared
/// pool.
///
/// Returns 0 when no pool holds a token — the same condition under which
/// `spawn-claude.sh` refuses to dispatch, so a 0 pool correctly yields a 0
/// dynamic cap (dispatch nothing that could not spawn) rather than silently
/// over-subscribing.
#[must_use]
pub fn token_pool_size(workspace_root: &Path) -> usize {
    token_pool_size_at_dir(&crate::tokens_pool::paths::resolve_tokens_dir(workspace_root))
}

/// Count the `*.token` files in an **already-resolved** pool directory (issue
/// #4292). Unlike [`token_pool_size`], this performs no per-repo/shared
/// resolution of its own — callers that have already anchored a directory via
/// [`crate::tokens_pool::paths::resolve_tokens_dir_anchored`] (registry-aware,
/// so a non-workspace `workspace_root` like a bare daemon's `$HOME` cwd
/// correctly lands on the shared pool instead of a coincidentally-identical
/// but empty per-repo(`$HOME`) path) pass the result straight through here.
#[must_use]
pub fn token_pool_size_at_dir(tokens_dir: &Path) -> usize {
    count_token_files(tokens_dir)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::fs;

    fn write_flat_pool(dir: &Path, files: &[&str]) {
        fs::create_dir_all(dir).unwrap();
        for f in files {
            fs::write(dir.join(f), "sk-ant-oat01-fake").unwrap();
        }
    }

    // The counter is exercised through `token_pool_size_at_dir` on an
    // already-resolved directory, so these tests never touch process env or the
    // real home directory (issue #3938). Every per-repo / shared-fallback /
    // in-worktree resolution case is covered by `tokens_pool::paths::tests`
    // against the one resolver this module delegates to.

    #[test]
    fn test_counts_only_token_files() {
        let tmp = tempfile::tempdir().unwrap();
        write_flat_pool(
            tmp.path(),
            &[
                "agent-1.token",
                "agent-2.token",
                "agent-3.token",
                // Non-token bookkeeping siblings — must NOT be counted.
                "index.json",
                ".ranking",
                ".allowlist",
                ".bad_tokens",
                ".failure_counts",
            ],
        );
        assert_eq!(token_pool_size_at_dir(tmp.path()), 3);
    }

    #[test]
    fn test_token_pool_size_at_dir_ignores_a_token_subdirectory() {
        let tmp = tempfile::tempdir().unwrap();
        write_flat_pool(tmp.path(), &["a.token"]);
        fs::create_dir_all(tmp.path().join("dir.token")).unwrap();
        assert_eq!(token_pool_size_at_dir(tmp.path()), 1);
    }

    #[test]
    fn test_token_pool_size_at_dir_counts_directly_no_further_resolution() {
        let tmp = tempfile::tempdir().unwrap();
        // Note: files placed directly in `tmp`, not under `.loom/tokens/` — the
        // caller is expected to have already resolved the pool dir (#4292).
        write_flat_pool(tmp.path(), &["a.token", "b.token", "index.json"]);
        assert_eq!(token_pool_size_at_dir(tmp.path()), 2);
    }

    #[test]
    fn test_token_pool_size_at_dir_missing_dir_is_zero() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(token_pool_size_at_dir(&tmp.path().join("does-not-exist")), 0);
    }

    // ---- end-to-end through the real resolver -------------------------------

    use crate::tokens_pool::paths::{per_repo_tokens_dir, SHARED_TOKENS_DIR_ENV};
    use serial_test::serial;

    /// A `~`-prefixed `LOOM_SHARED_TOKENS_DIR` is expanded the same way token
    /// selection expands it, so the cap counts that pool instead of a literal
    /// `./~` path.
    #[test]
    #[serial]
    fn token_pool_size_honors_a_tilde_prefixed_shared_dir() {
        let home = tempfile::tempdir().unwrap();
        write_flat_pool(&home.path().join("shared-pool"), &["a.token", "b.token"]);
        let repo = tempfile::tempdir().unwrap();

        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        std::env::set_var(SHARED_TOKENS_DIR_ENV, "~/shared-pool");
        assert_eq!(token_pool_size(repo.path()), 2);
        std::env::remove_var(SHARED_TOKENS_DIR_ENV);
        match prev_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
    }

    /// A repo-local pool inside a git worktree contributes nothing to the cap;
    /// the shared pool is counted instead (issue #9135).
    #[test]
    #[serial]
    fn token_pool_size_refuses_an_in_worktree_pool_in_favor_of_shared() {
        let repo = tempfile::tempdir().unwrap();
        fs::write(repo.path().join(".git"), "gitdir: /elsewhere\n").unwrap();
        write_flat_pool(&per_repo_tokens_dir(repo.path()), &["r1.token", "r2.token", "r3.token"]);
        let shared = tempfile::tempdir().unwrap();
        write_flat_pool(shared.path(), &["s.token"]);
        std::env::set_var(SHARED_TOKENS_DIR_ENV, shared.path().to_str().unwrap());
        assert_eq!(token_pool_size(repo.path()), 1);
        std::env::remove_var(SHARED_TOKENS_DIR_ENV);
    }
}
