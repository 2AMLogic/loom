//! Cross-host deterministic repository affinity identity and hashing (#18122).
//!
//! All three credential pools — Claude OAuth ([`super::select`]), Codex seats
//! ([`super::health`]), and native API keys ([`crate::api_keys_pool::select`]) —
//! need consecutive launches of the same repository to stick to the same
//! healthy account/seat for prompt-cache and container-clone locality without
//! cross-host coordination state.
//!
//! Explicit affinity wins over `LOOM_REPO`, then the effective Git origin,
//! then the checkout basename. Without any repository identity the selectors
//! retain their legacy rotation strategies.

use std::path::Path;
use std::time::Duration;

/// Explicit repository affinity slug override. Setting it to an empty string
/// (`LOOM_REPO_AFFINITY_SLUG=""`) disables repo-sticky selection.
pub const REPO_AFFINITY_SLUG_ENV: &str = "LOOM_REPO_AFFINITY_SLUG";

const FNV1A_64_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV1A_64_PRIME: u64 = 0x0100_0000_01b3;

/// Deterministic 64-bit FNV-1a hash over `bytes`.
#[must_use]
pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = FNV1A_64_OFFSET_BASIS;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV1A_64_PRIME);
    }
    hash
}

/// Deterministic 64-bit FNV-1a hash of a repository identity slug (trimmed and
/// ASCII-lowercased so case differences across clone URLs never diverge).
#[must_use]
pub fn repo_affinity_hash(slug: &str) -> u64 {
    let normalized = slug.trim().to_ascii_lowercase();
    fnv1a_64(normalized.as_bytes())
}

/// Canonical lowercase repository identity for `workspace`, or `None` when
/// `workspace` carries no repository identity (or affinity is explicitly
/// disabled via `LOOM_REPO_AFFINITY_SLUG=""`).
#[must_use]
pub fn repo_affinity_slug(workspace: &Path) -> Option<String> {
    if let Ok(raw) = std::env::var(REPO_AFFINITY_SLUG_ENV) {
        let trimmed = raw.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_ascii_lowercase());
    }
    if let Ok(raw) = std::env::var("LOOM_REPO") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let slug = crate::write_scope::target::nwo_from_repo_arg(trimmed)
                .unwrap_or_else(|| trimmed.to_owned());
            return Some(slug.to_ascii_lowercase());
        }
    }

    // Only a checkout has a meaningful basename. A plain token directory
    // with no explicit identity must still use the legacy cursor.
    if !workspace.join(".git").exists() {
        return None;
    }
    // Let Git resolve includes, URL rewrites and linked worktrees. The shared
    // checkout cache avoids spawning Git for a warm lookup.
    let slug = crate::git_utils::origin_url_bounded(workspace, Duration::from_secs(2))
        .and_then(|url| crate::forge_cmd::parse_nwo_from_remote_url(&url))
        .unwrap_or_else(|| crate::host_identity::repo_slug(workspace));
    let trimmed = slug.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_ascii_lowercase())
}

/// Let the fixture's own workspace determine affinity, including the cursor
/// fallback for a plain directory. Hold the crate's default `#[serial]` lock
/// like every other test that changes `LOOM_REPO` (#8496).
#[cfg(test)]
pub(crate) fn clear_overrides() -> crate::env_test_support::EnvGuard {
    crate::env_test_support::EnvGuard::clear(&[REPO_AFFINITY_SLUG_ENV, "LOOM_REPO"])
}

#[cfg(test)]
pub(crate) fn init_with_origin(workspace: &Path, slug: &str) {
    use crate::test_git_helpers::run;
    run(workspace, &["init", "-q"]);
    run(
        workspace,
        &[
            "remote",
            "add",
            "origin",
            &format!("https://github.com/{slug}.git"),
        ],
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_git_helpers::run;
    use serial_test::serial;
    use std::fs;

    #[test]
    fn fnv1a_64_matches_reference_vectors() {
        assert_eq!(fnv1a_64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a_64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a_64(b"foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn repo_affinity_hash_normalizes_case_and_whitespace() {
        assert_eq!(
            repo_affinity_hash("2AMLogic/klayout-tools"),
            repo_affinity_hash("  2amlogic/klayout-tools \n")
        );
        assert_ne!(
            repo_affinity_hash("2amlogic/klayout-tools"),
            repo_affinity_hash("2amlogic/kicad-tools")
        );
    }

    #[test]
    #[serial]
    fn only_a_checkout_falls_back_to_its_basename() {
        let _env = clear_overrides();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("Local-Checkout");
        fs::create_dir(&root).unwrap();
        assert_eq!(repo_affinity_slug(&root), None);
        run(&root, &["init", "-q"]);
        run(
            &root,
            &[
                "remote",
                "add",
                "upstream",
                "git@github.com:other/project.git",
            ],
        );
        assert_eq!(repo_affinity_slug(&root).as_deref(), Some("local-checkout"));
    }

    #[test]
    #[serial]
    fn linked_worktree_shares_included_origin_with_unicode_config() {
        let _env = clear_overrides();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        run(root, &["init", "-q"]);
        // A byte slice at offset six in this valid section header would panic.
        run(root, &["config", "--local", "url.例.insteadOf", "unused:"]);
        run(root, &["config", "--local", "include.path", "remotes.inc"]);
        fs::write(
            root.join(".git/remotes.inc"),
            "[remote \"origin\"]\n\turl = git@github.com:2AMLogic/Loom.git\n",
        )
        .unwrap();
        run(root, &["commit", "-q", "--allow-empty", "-m", "base"]);
        run(
            root,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                ".loom/worktrees/issue-18122",
            ],
        );
        let worktree = root.join(".loom/worktrees/issue-18122");
        assert_eq!(repo_affinity_slug(root).as_deref(), Some("2amlogic/loom"));
        assert_eq!(repo_affinity_slug(&worktree).as_deref(), Some("2amlogic/loom"));
    }

    #[test]
    #[serial]
    fn explicit_identity_precedes_origin_and_affinity_override_can_disable_it() {
        let _env = clear_overrides();
        let tmp = tempfile::tempdir().unwrap();
        init_with_origin(tmp.path(), "a/b");
        assert_eq!(repo_affinity_slug(tmp.path()).as_deref(), Some("a/b"));

        std::env::set_var("LOOM_REPO", " A/C ");
        assert_eq!(repo_affinity_slug(tmp.path()).as_deref(), Some("a/c"));
        std::env::set_var(REPO_AFFINITY_SLUG_ENV, "2AMLogic/Custom-Slug");
        assert_eq!(repo_affinity_slug(tmp.path()).as_deref(), Some("2amlogic/custom-slug"));
        std::env::set_var(REPO_AFFINITY_SLUG_ENV, "");
        assert_eq!(repo_affinity_slug(tmp.path()), None);
    }
}
