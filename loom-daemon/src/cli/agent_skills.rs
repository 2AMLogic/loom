//! `loom-daemon generate-agent-skills` — the CLI surface over
//! [`crate::agent_skills`] (issue #8673, contract point 5).
//!
//! Backs `defaults/scripts/generate-agent-skills.sh`, a Shape-A stub per the
//! shell-language policy (issue #7762, ADR-0018): this subcommand is brand
//! new logic, so it is native Rust from the start rather than a script that
//! would later need porting.

use crate::agent_skills;
use crate::repo_root;
use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(clap::Args)]
pub(crate) struct AgentSkillsArgs {
    /// Verify every generated file is up to date and that no `loom-<name>/`
    /// mirror outlived its role doc; write nothing. Exit 1 (via an error) when
    /// any file is missing, stale, or orphaned.
    #[arg(long, conflicts_with = "list")]
    pub check: bool,

    /// Print "loom-<name> -> <path>" for every discovered role/sub-skill;
    /// write nothing.
    #[arg(long, conflicts_with = "check")]
    pub list: bool,

    /// The Loom `defaults/` directory to read from and write into. Defaults
    /// to `<worktree root>/defaults` (the worktree containing the current
    /// directory — issue #8499's "which tree am I reasoning about" resolver,
    /// so a Builder's own worktree content is used, not the main checkout's).
    #[arg(long, value_name = "PATH")]
    pub defaults: Option<PathBuf>,
}

impl AgentSkillsArgs {
    pub(crate) fn run(self) -> Result<()> {
        let defaults_dir = match self.defaults {
            Some(p) => p,
            None => {
                let root = repo_root::find_worktree_root_from_cwd().context(
                    "not inside a Loom checkout (no ancestor with both .git and .loom/) — pass --defaults explicitly",
                )?;
                root.join("defaults")
            }
        };

        let skills = agent_skills::generate_all(&defaults_dir).map_err(|e| anyhow::anyhow!(e))?;

        if self.list {
            for skill in &skills {
                println!("loom-{} -> {}", skill.name, skill.out_path.display());
            }
            return Ok(());
        }

        if self.check {
            let mut problems = Vec::new();
            for skill in &skills {
                match fs::read_to_string(&skill.out_path) {
                    Ok(existing) if existing == skill.content => {}
                    Ok(_) => problems.push(("STALE", skill.out_path.clone())),
                    Err(_) => problems.push(("MISSING", skill.out_path.clone())),
                }
            }
            let orphans = agent_skills::find_orphans(&defaults_dir, &skills)
                .map_err(|e| anyhow::anyhow!(e))?;
            let skills_root = defaults_dir.join(".agents").join("skills");
            for orphan in orphans {
                // A file the write path keeps is not one to `git rm`.
                let verb = if proven_generated(&skills_root, &orphan) {
                    "ORPHAN"
                } else {
                    "UNOWNED"
                };
                problems.push((verb, orphan));
            }
            if problems.is_empty() {
                println!(
                    "generate-agent-skills: OK — defaults/.agents/skills/loom-*/ is in sync with defaults/.claude/commands/loom/ and within size caps."
                );
                return Ok(());
            }
            for (verb, path) in &problems {
                println!("{verb}: {}", path.display());
            }
            anyhow::bail!(
                "{} generated .agents/skills/loom-*/ file(s) stale, missing, orphaned or unowned — run `loom-daemon generate-agent-skills` and commit the result, and `git rm` every ORPHAN (its role/command doc was retired). An UNOWNED file is not proven generated, so it is never removed for you: move it out of defaults/.agents/skills/ to keep its contents",
                problems.len()
            );
        }

        // Check every destination before writing any of them.
        for skill in &skills {
            anyhow::ensure!(
                !agent_skills::output_has_symlink(&defaults_dir, &skill.out_path),
                "refusing to write through a symlink: {}",
                skill.out_path.display()
            );
        }
        for skill in &skills {
            if let Some(parent) = skill.out_path.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("failed to create {}", parent.display()))?;
            }
            fs::write(&skill.out_path, &skill.content)
                .with_context(|| format!("failed to write {}", skill.out_path.display()))?;
            eprintln!("generate-agent-skills: wrote {}", skill.out_path.display());
        }

        // Remove orphaned generated files (e.g. retired sub-doc skills or
        // stale chunks), then prune empty dirs. Only a file proven generated
        // by position goes (#17962): a draft that quotes the marker is kept.
        let skills_root = defaults_dir.join(".agents").join("skills");
        let orphans =
            agent_skills::find_orphans(&defaults_dir, &skills).map_err(|e| anyhow::anyhow!(e))?;
        for orphan in orphans {
            if !proven_generated(&skills_root, &orphan) {
                continue;
            }
            fs::remove_file(&orphan)
                .with_context(|| format!("failed to remove orphan {}", orphan.display()))?;
            eprintln!("generate-agent-skills: removed orphan {}", orphan.display());
            let mut dir = orphan.parent();
            while let Some(d) = dir {
                if d == skills_root {
                    break;
                }
                if fs::remove_dir(d).is_err() {
                    break;
                }
                dir = d.parent();
            }
        }
        Ok(())
    }
}

/// Whether the file at `path` is proven to be the generator's by the marker's
/// position (#17962). An unreadable file is not.
fn proven_generated(skills_root: &Path, path: &Path) -> bool {
    fs::read_to_string(path).is_ok_and(|content| {
        let site = agent_skills::MarkerSite::of(skills_root, path);
        agent_skills::is_generated(&content, site)
    })
}
