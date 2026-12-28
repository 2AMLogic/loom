//! A checkout without an identity record stays where it is (#17848).
//! Only a clearly self-contained checkout lets the rest of the pass run.
//! We never follow a dependency or try to enumerate its targets.

use std::path::Path;

use anyhow::{ensure, Result};

use super::{repository, Budget};

/// Restrict the pass to ordinary, private repositories with one working tree.
pub(super) fn standalone(root: &Path, dir: &Path, budget: &Budget) -> Result<bool> {
    let git = dir.join(".git");
    ensure!(
        dir.symlink_metadata()?.is_dir()
            && git.symlink_metadata()?.is_dir()
            && dir.canonicalize()? == dir,
        "not a real checkout with a private Git directory"
    );
    if !plain_layout(dir, &git, budget)? {
        return Ok(false);
    }

    let entries = repository::worktree_entries(dir)?;
    ensure!(
        entries.first().is_some_and(|entry| entry.path == dir),
        "Git did not list its primary checkout"
    );
    // Git can silently omit a broken registration from its listing.
    let registrations = match std::fs::read_dir(git.join("worktrees")) {
        Ok(entries) => entries.collect::<std::io::Result<Vec<_>>>()?.len(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => return Err(error.into()),
    };
    ensure!(entries.len() == registrations + 1, "incomplete Git worktree listing");
    Ok(registrations == 0 && plain_config(root, dir)? && repository::resolves_to_itself(dir)?)
}

/// Inspect local entry types only, including ignored files. A link, a
/// special file or a second repository is enough to stop the pass.
fn plain_layout(dir: &Path, git: &Path, budget: &Budget) -> Result<bool> {
    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        if budget.exhausted() {
            return Ok(false);
        }
        for entry in std::fs::read_dir(&current)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if !kind.is_dir() && !kind.is_file() {
                return Ok(false);
            }
            if let Ok(admin) = current.strip_prefix(git) {
                if !plain_admin_entry(admin, &entry, kind) {
                    return Ok(false);
                }
            } else if entry.path() != git
                && matches!(entry.file_name().to_str(), Some(".git" | "HEAD" | "commondir"))
            {
                return Ok(false);
            }
            if kind.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    Ok(true)
}

/// Accept the ordinary Git directory shape. In particular, a private
/// object store has an empty info directory and only normal pack files.
fn plain_admin_entry(parent: &Path, entry: &std::fs::DirEntry, kind: std::fs::FileType) -> bool {
    let name = entry.file_name();
    match parent.to_str() {
        Some("") => match name.to_str() {
            Some(
                "HEAD" | "config" | "description" | "index" | "packed-refs" | "FETCH_HEAD"
                | "ORIG_HEAD" | "COMMIT_EDITMSG",
            ) => kind.is_file(),
            Some("branches" | "hooks" | "info" | "logs" | "objects" | "refs" | "worktrees") => {
                kind.is_dir()
            }
            _ => false,
        },
        Some("info") => name == "exclude" && kind.is_file(),
        Some("hooks") => kind.is_file() && name.to_string_lossy().ends_with(".sample"),
        Some("objects/info") => false,
        Some("objects/pack") => {
            kind.is_file()
                && matches!(
                    entry.path().extension().and_then(|s| s.to_str()),
                    Some("idx" | "pack" | "rev")
                )
        }
        _ => true,
    }
}

/// Git supplies the key/value boundaries. Allow only ordinary settings,
/// including the worker's command-line defaults. An include is itself an
/// unfamiliar setting, so the check need never open it.
fn plain_config(root: &Path, dir: &Path) -> Result<bool> {
    let config = repository::git(dir, &["config", "--no-includes", "--null", "--list"])?;
    Ok(config.split_terminator('\0').all(|entry| {
        let Some((key, value)) = entry.split_once('\n') else {
            return false;
        };
        match key {
            "core.repositoryformatversion" => value == "0",
            "core.bare" => value == "false",
            "core.filemode"
            | "core.logallrefupdates"
            | "core.ignorecase"
            | "core.precomposeunicode"
            | "core.symlinks"
            | "commit.gpgsign" => matches!(value, "true" | "false"),
            "user.name" | "user.email" | "safe.directory" | "init.defaultbranch" => true,
            "credential.helper" => {
                matches!(value, "" | "!loom-daemon private-workspace credential")
            }
            "remote.origin.url" => {
                super::super::repository_url(value).is_ok()
                    || Path::new(value).is_absolute()
                        && Path::new(value)
                            .canonicalize()
                            .is_ok_and(|path| path == Path::new(value) && !path.starts_with(root))
            }
            "remote.origin.fetch" => value == repository::STANDARD_ORIGIN_FETCH,
            _ if key.starts_with("branch.") && key.ends_with(".remote") => value == "origin",
            _ if key.starts_with("branch.") && key.ends_with(".merge") => {
                value.starts_with("refs/heads/")
            }
            _ => false,
        }
    }))
}
