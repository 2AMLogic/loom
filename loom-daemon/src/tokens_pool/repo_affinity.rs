//! Cross-host deterministic repository affinity identity and hashing (#18122).
//!
//! All three credential pools — Claude OAuth ([`super::select`]), Codex seats
//! ([`super::health`]), and native API keys ([`crate::api_keys_pool::select`]) —
//! need consecutive launches of the same repository to stick to the same
//! healthy account/seat for prompt-cache and container-clone locality without
//! cross-host coordination state.
//!
//! # Resolution contract
//!
//! [`repo_affinity_slug`] resolves a canonical lowercase repository key from
//! `workspace` using pure filesystem reads (never forking a `git` subprocess on
//! the selection hot path):
//!
//! 1. `$LOOM_REPO_AFFINITY_SLUG` when set (`""` explicitly disables repo
//!    affinity and restores legacy round-robin rotation).
//! 2. `workspace`'s git `origin` remote `owner/repo` slug (following a linked
//!    worktree's `.git` `gitdir:` pointer and `commondir` back to the common
//!    `config`, so a primary checkout and every `.loom/worktrees/issue-<N>`
//!    worktree resolve to the identical `owner/repo` key).
//! 3. Outside unit tests (`#[cfg(not(test))]`, preserving `#8496`'s process-wide
//!    `$LOOM_REPO` test isolation), `$LOOM_REPO` or a git checkout's directory
//!    basename via [`crate::host_identity::repo_slug`].
//!
//! A bare non-git directory (such as an ephemeral `TempDir` in unit tests)
//! resolves to `None`, leaving legacy round-robin cursor behavior unchanged.

use std::path::{Path, PathBuf};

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
    if let Some(slug) = git_remote_repo_slug(workspace) {
        return Some(slug);
    }
    #[cfg(not(test))]
    {
        if let Ok(raw) = std::env::var("LOOM_REPO") {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let slug = crate::write_scope::target::nwo_from_repo_arg(trimmed)
                    .unwrap_or_else(|| trimmed.to_string());
                return Some(slug.to_ascii_lowercase());
            }
        }
        if workspace.join(".git").exists() {
            let fallback = crate::host_identity::repo_slug(workspace);
            let trimmed = fallback.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('.') {
                return Some(trimmed.to_ascii_lowercase());
            }
        }
    }
    None
}

/// Resolve `owner/repo` (lowercased) from `workspace`'s git config without
/// spawning `git`. Handles both ordinary checkouts (`<workspace>/.git/config`)
/// and linked worktrees (`<workspace>/.git` `gitdir:` file + `commondir`).
fn git_remote_repo_slug(workspace: &Path) -> Option<String> {
    let dot_git = workspace.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else if dot_git.is_file() {
        let pointer = std::fs::read_to_string(&dot_git).ok()?;
        let raw = pointer
            .lines()
            .find_map(|line| line.trim().strip_prefix("gitdir:"))?
            .trim();
        if raw.is_empty() {
            return None;
        }
        resolve_relative(workspace, raw)
    } else {
        return None;
    };

    let common_dir = match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(rel) if !rel.trim().is_empty() => resolve_relative(&git_dir, rel.trim()),
        _ => git_dir.clone(),
    };

    if let Ok(text) = std::fs::read_to_string(common_dir.join("config")) {
        if let Some(slug) = parse_git_config_remote_slug(&text) {
            return Some(slug);
        }
    }
    if common_dir != git_dir {
        if let Ok(text) = std::fs::read_to_string(git_dir.join("config.worktree")) {
            if let Some(slug) = parse_git_config_remote_slug(&text) {
                return Some(slug);
            }
        }
    }
    None
}

fn resolve_relative(base: &Path, target: &str) -> PathBuf {
    let p = Path::new(target);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    }
}

fn parse_git_config_remote_slug(config_text: &str) -> Option<String> {
    let mut current_remote: Option<String> = None;
    let mut origin_nwo: Option<String> = None;
    let mut fallback_nwo: Option<String> = None;

    for raw_line in config_text.lines() {
        let line = strip_git_config_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(header) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            current_remote = parse_remote_section_header(header);
            continue;
        }
        let Some(remote_name) = current_remote.as_deref() else {
            continue;
        };
        let Some((key, raw_val)) = line.split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("url") {
            continue;
        }
        let url = unquote_git_config_value(raw_val.trim());
        let trimmed = url.trim_end_matches('/').trim_end_matches(".git");
        let Some(nwo) = crate::forge_cmd::parse_nwo_from_remote_url(trimmed) else {
            continue;
        };
        let slug = nwo.to_ascii_lowercase();
        if remote_name == "origin" {
            if origin_nwo.is_none() {
                origin_nwo = Some(slug);
            }
        } else if fallback_nwo.is_none() {
            fallback_nwo = Some(slug);
        }
    }
    origin_nwo.or(fallback_nwo)
}

fn strip_git_config_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '#' | ';' if !in_quotes => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn parse_remote_section_header(header: &str) -> Option<String> {
    let trimmed = header.trim();
    if trimmed.len() < "remote".len() || !trimmed[..6].eq_ignore_ascii_case("remote") {
        return None;
    }
    let rest = trimmed[6..].trim();
    let inner = rest.strip_prefix('"')?.strip_suffix('"')?;
    (!inner.is_empty()).then(|| unescape_git_quoted(inner))
}

fn unquote_git_config_value(raw: &str) -> String {
    if let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        unescape_git_quoted(inner)
    } else {
        raw.to_string()
    }
}

fn unescape_git_quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('b') => out.push('\u{0008}'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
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
    fn bare_tempdir_without_git_resolves_none() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(repo_affinity_slug(tmp.path()), None);
    }

    #[test]
    fn resolves_primary_checkout_and_linked_worktree_to_identical_slug() {
        let tmp = tempfile::tempdir().unwrap();
        let primary = tmp.path().join("loom-checkout");
        let git_dir = primary.join(".git");
        let wt_git_dir = git_dir.join("worktrees").join("issue-18122");
        let worktree = primary.join(".loom").join("worktrees").join("issue-18122");
        fs::create_dir_all(&wt_git_dir).unwrap();
        fs::create_dir_all(&worktree).unwrap();

        fs::write(
            git_dir.join("config"),
            "[core]\n\trepositoryformatversion = 0\n\
             [remote \"upstream\"]\n\turl = https://github.com/rjwalters/loom.git\n\
             [remote \"origin\"]\n\tpushurl = git@github.com:other/ignored.git\n\
             \turl = git@github.com:2AMLogic/Loom.git # inline comment\n",
        )
        .unwrap();
        fs::write(wt_git_dir.join("commondir"), "../..\n").unwrap();
        fs::write(worktree.join(".git"), format!("gitdir: {}\n", wt_git_dir.display())).unwrap();

        assert_eq!(repo_affinity_slug(&primary).as_deref(), Some("2amlogic/loom"));
        assert_eq!(repo_affinity_slug(&worktree).as_deref(), Some("2amlogic/loom"));
    }

    #[test]
    fn falls_back_to_non_origin_remote_when_origin_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let git_dir = tmp.path().join(".git");
        fs::create_dir_all(&git_dir).unwrap();
        fs::write(
            git_dir.join("config"),
            "[remote \"github\"]\n\turl = \"https://github.com/2AMLogic/everyblock.git\"\n",
        )
        .unwrap();
        assert_eq!(repo_affinity_slug(tmp.path()).as_deref(), Some("2amlogic/everyblock"));
    }

    #[test]
    #[serial]
    fn env_override_sets_or_disables_affinity_slug() {
        let tmp = tempfile::tempdir().unwrap();
        let git_dir = tmp.path().join(".git");
        fs::create_dir_all(&git_dir).unwrap();
        fs::write(
            git_dir.join("config"),
            "[remote \"origin\"]\n\turl = https://github.com/2AMLogic/loom.git\n",
        )
        .unwrap();

        std::env::set_var(REPO_AFFINITY_SLUG_ENV, "2AMLogic/Custom-Slug");
        assert_eq!(repo_affinity_slug(tmp.path()).as_deref(), Some("2amlogic/custom-slug"));

        std::env::set_var(REPO_AFFINITY_SLUG_ENV, "");
        assert_eq!(repo_affinity_slug(tmp.path()), None);
        std::env::remove_var(REPO_AFFINITY_SLUG_ENV);
    }
}
