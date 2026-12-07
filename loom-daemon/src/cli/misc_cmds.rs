//! Miscellaneous `loom-daemon` subcommand handlers with no obvious sibling
//! grouping (Issue #4712 — split out of `main.rs`): `init`,
//! `update-gitignore`, `validate`, `sweep-outcomes`.

use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, Utc};

use crate::role_validation;

/// Arguments for `loom-daemon init [PATH]`. Lives here rather than inline in
/// `main.rs`'s `Commands` enum.
#[derive(clap::Args, Debug)]
pub(crate) struct InitArgs {
    /// Target workspace directory (must be a git repository)
    #[arg(value_name = "PATH", default_value = ".")]
    pub(crate) workspace: String,

    /// Path to defaults directory
    #[arg(long, default_value = "defaults")]
    pub(crate) defaults: String,

    /// Overwrite existing .loom directory if it exists
    #[arg(long)]
    pub(crate) force: bool,

    /// Install-time workspace mode (#8884). `session` writes an
    /// attended-operator config: `terminals: []` plus the daemon-tier work
    /// generators off, persisted as `"mode": "session"` in
    /// `.loom/config.json` so a later reinstall/resync re-asserts it.
    /// Omitting the flag (or passing `default`) is the stock install; it
    /// never REMOVES a marker already on disk.
    #[arg(long, value_name = "MODE", default_value = "default")]
    pub(crate) mode: crate::init::InstallMode,

    /// Linked install mode (#16399): deliver the Loom payload as the layout's
    /// directory symlinks into a host install instead of copying it in, and
    /// commit them. `--link` alone is the `stable` channel; `--link=canary`
    /// names another. Copy mode stays the default.
    #[arg(
        long,
        value_name = "CHANNEL",
        require_equals = true,
        num_args = 0..=1,
        default_missing_value = "stable"
    )]
    pub(crate) link: Option<String>,

    /// The link root a `--link` install points at: the directory holding
    /// `loom/`. Committed in every symlink, so it must be the same absolute
    /// path on every machine that opens the repository.
    #[arg(long, value_name = "DIR", default_value = crate::init::linked::DEFAULT_LINK_ROOT)]
    pub(crate) link_root: String,

    /// Print what would be done without making changes
    #[arg(long)]
    pub(crate) dry_run: bool,
}

/// Handle `loom-daemon init [PATH]`: initialize (or, for the Loom source repo
/// itself, validate) a Loom workspace. Extracted from `handle_cli_command`'s
/// `Commands::Init` match arm (Issue #4712).
pub(crate) fn run_init(args: InitArgs) -> Result<()> {
    let InitArgs {
        workspace,
        defaults,
        force,
        mode,
        link,
        link_root,
        dry_run,
    } = args;
    let workspace_path = std::path::Path::new(&workspace);
    let absolute_workspace = if workspace_path.is_absolute() {
        workspace_path.to_path_buf()
    } else {
        std::env::current_dir()?.join(workspace_path)
    };

    let workspace_str = absolute_workspace
        .to_str()
        .ok_or_else(|| anyhow!("Invalid workspace path"))?;

    // Linked install mode (#16399) has its own plan, its own refusals and its
    // own report: a dry run runs the same checks and prints what would change.
    if let Some(channel) = link {
        return super::linked_install::run_init_link(
            workspace_str,
            &defaults,
            force,
            mode,
            dry_run,
            &channel,
            &link_root,
        );
    }

    if dry_run {
        println!("Dry run mode - no changes will be made\n");
        println!("Would initialize Loom workspace:");
        println!("  Workspace: {workspace_str}");
        println!("  Defaults:  {defaults}");
        println!("  Force:     {force}");
        println!("  Mode:      {mode:?}");
        println!("\nActions that would be performed:");
        println!("  1. Validate {workspace_str} is a git repository");
        println!("  2. Copy .loom/ configuration from {defaults}");
        println!("  3. Setup repository scaffolding (CLAUDE.md, AGENTS.md, .claude/, .github/)");
        println!("  4. Update .gitignore with Loom ephemeral patterns");
        return Ok(());
    }

    println!("Initializing Loom workspace...");
    println!("  Workspace: {workspace_str}");
    println!("  Defaults:  {defaults}");
    if mode.is_session() {
        println!("  Mode:      session (no tmux agent pool, no daemon-tier work generation)");
    }

    match crate::init::initialize_workspace_with_mode(workspace_str, &defaults, force, mode) {
        Ok(report) => {
            if report.is_self_install {
                println!("\nLoom source repository detected!");
                println!("\nMode: Validation only (self-installation)");
                println!("\nValidating configuration...");

                if let Some(ref validation) = report.validation {
                    println!(
                        "  .loom/roles/    - {} role definitions found",
                        validation.roles_found.len()
                    );
                    println!(
                        "  .loom/scripts/  - {} scripts found",
                        validation.scripts_found.len()
                    );
                    println!(
                        "  .claude/commands/loom/ - {} slash commands found",
                        validation.commands_found.len()
                    );

                    if validation.has_claude_md {
                        println!("  CLAUDE.md       - Present");
                    } else {
                        println!("  CLAUDE.md       - Missing");
                    }

                    // AGENTS.md is not mandatory (see ValidationReport::has_agents_md),
                    // so its absence is informational only, never an issue.
                    if validation.has_agents_md {
                        println!("  AGENTS.md       - Present");
                    } else {
                        println!("  AGENTS.md       - Not present (optional)");
                    }

                    if validation.has_labels_yml {
                        println!("  .github/labels.yml - Present");
                    } else {
                        println!("  .github/labels.yml - Missing");
                    }

                    if validation.issues.is_empty() {
                        println!("\nLoom source repository is properly configured");
                    } else {
                        println!("\nIssues found:");
                        for issue in &validation.issues {
                            println!("  - {issue}");
                        }
                    }

                    println!("\nRoles found: {}", validation.roles_found.join(", "));
                }

                println!("\nSelf-installation skips file copying to prevent data loss.");
                println!("   The Loom repo's .loom/ directory IS the source of truth.");
                println!("\nTo use Loom orchestration:");
                println!("  - Open Claude Code terminals with /loom:builder, /loom:judge, etc.");
                println!("  - Or start the daemon: ./.loom/scripts/cli/loom-daemon-start.sh");
                return Ok(());
            }

            println!("\nLoom workspace initialized successfully!");
            println!("\nFiles installed:");
            println!("  .loom/          - Configuration directory");
            println!("  .loom/config.json - Terminal configuration");
            println!("  .loom/roles/    - Agent role definitions");
            println!("  CLAUDE.md       - AI context documentation (Claude Code)");
            println!("  AGENTS.md       - AI context documentation (OpenAI Codex)");
            println!("  .claude/        - Claude Code configuration");
            println!("  .github/        - GitHub labels and issue templates");
            println!("  .gitignore      - Updated with Loom patterns");

            if !report.added.is_empty()
                || !report.preserved.is_empty()
                || !report.removed.is_empty()
                || !report.linked.is_empty()
                || !report.preserved_repo_owned.is_empty()
                || !report.discarded_pin_edits.is_empty()
                || !report.preserved_unmanaged.is_empty()
                || !report.migrated_repo_owned.is_empty()
                || !report.migration_conflicts.is_empty()
                || !report.migration_kept.is_empty()
            {
                println!();
                if !report.added.is_empty() {
                    println!("Files added ({}):", report.added.len());
                    for file in &report.added {
                        println!("  + {file}");
                    }
                }
                if !report.preserved.is_empty() {
                    println!("\nFiles preserved ({}):", report.preserved.len());
                    for file in &report.preserved {
                        println!("  = {file}");
                    }
                    println!("\n  Preserved files were not overwritten. To update them,");
                    println!("     delete them and run install again, or use --force.");
                }
                if !report.updated.is_empty() {
                    println!("\nFiles updated ({}):", report.updated.len());
                    for file in &report.updated {
                        println!("  ~ {file}");
                    }
                }
                if !report.removed.is_empty() {
                    println!("\nFiles removed ({}):", report.removed.len());
                    for file in &report.removed {
                        println!("  - {file}");
                    }
                }
                // Issue #16917: a pin on a path the current defaults/ ships
                // cannot hold against the clean-then-copy refresh. The file
                // is listed as removed and added like any other, so the edit
                // that went missing with it is named here.
                if !report.discarded_pin_edits.is_empty() {
                    println!(
                        "\nWarning: pinned but shipped: refreshed on reinstall, local edit discarded ({}):",
                        report.discarded_pin_edits.len()
                    );
                    for file in &report.discarded_pin_edits {
                        println!("  ! {file}");
                    }
                    println!("\n  Each path is pinned in .loom/resync-ignore, but the current");
                    println!(
                        "     defaults/ ships it, so the reinstall refreshed it from defaults/"
                    );
                    println!(
                        "     and the pinned edit is gone. resync-installed.sh still honors the"
                    );
                    println!("     pin between installs. For a durable fork, use a name Loom does");
                    println!("     not ship.");
                }
                // #16390: a managed directory committed as a symlink (linked
                // install mode) is never written through — named here so the
                // operator can see the install left it to its link target.
                if !report.linked.is_empty() {
                    println!("\nLinked directories skipped ({}):", report.linked.len());
                    for dir in &report.linked {
                        println!("  > {dir}");
                    }
                    println!("\n  These directories are symlinks. Loom does not clean, copy");
                    println!("  or remove anything through them; update the link target instead.");
                }
                // Issue #5971: a file inside a managed .loom/ directory that
                // Loom cannot attribute to itself is preserved, never silently
                // deleted — and named here so the outcome is reviewable.
                if !report.preserved_repo_owned.is_empty() {
                    println!(
                        "\nRepo-owned files preserved ({}):",
                        report.preserved_repo_owned.len()
                    );
                    for file in &report.preserved_repo_owned {
                        println!("  = {file}");
                    }
                    println!("\n  Declared repo-owned in .loom/resync-ignore — Loom will not");
                    println!("     overwrite or delete these.");
                }
                if !report.preserved_unmanaged.is_empty() {
                    println!("\nUnmanaged files preserved ({}):", report.preserved_unmanaged.len());
                    for file in &report.preserved_unmanaged {
                        println!("  ? {file}");
                    }
                    println!("\n  These live in a Loom-managed directory but Loom did not");
                    println!("     install them, so the reinstall left them in place. Pin the");
                    println!("     ones you own in .loom/resync-ignore (one .loom/-relative");
                    println!(
                        "     path per line) to declare that intent; delete the rest by hand."
                    );
                }
                if !report.migrated_repo_owned.is_empty() {
                    println!(
                        "\nRepo-owned files moved to .loom-project/ ({}):",
                        report.migrated_repo_owned.len()
                    );
                    for file in &report.migrated_repo_owned {
                        println!("  > {file}");
                    }
                    println!(
                        "\n  Loom reads .loom-project/ first, so nothing else needs to change."
                    );
                    println!("  Commit the new location; .loom/hooks and .loom/roles are Loom's.");
                }
                if !report.migration_conflicts.is_empty() {
                    println!(
                        "\nRepo-owned files NOT moved, a different file is already there ({}):",
                        report.migration_conflicts.len()
                    );
                    for file in &report.migration_conflicts {
                        println!("  ! {file}");
                    }
                    println!("\n  Both copies were kept. .loom-project/ wins at resolution time;");
                    println!("     delete the .loom/ copy once you have confirmed which is right.");
                }
                if !report.migration_kept.is_empty() {
                    println!(
                        "\nRepo-owned files left in place, something is wired to that path ({}):",
                        report.migration_kept.len()
                    );
                    for file in &report.migration_kept {
                        println!("  = {file}");
                    }
                    println!("\n  They still work where they are. To move one to .loom-project/:");
                    println!("     move it, update whatever names its old path, and drop its pin.");
                }
                if !report.verification_failures.is_empty() {
                    eprintln!(
                        "\nUnexpected file divergence ({}):",
                        report.verification_failures.len()
                    );
                    for failure in &report.verification_failures {
                        eprintln!("  {failure}");
                    }
                    eprintln!("\n  These files were copied from defaults but their installed");
                    eprintln!("  contents differ from the source. This is informational only —");
                    eprintln!("  installation completed. Inspect the listed files to confirm");
                    eprintln!("  they look correct.");
                }
            }

            println!("\nNext steps:");
            println!(
                "  1. Commit the changes: git add -A && git commit -m 'Add Loom configuration'"
            );
            println!("  2. Choose your workflow:");
            println!("     Manual Mode (recommended to start):");
            println!("       cd {workspace_str} && claude");
            println!("       Then use /loom:builder, /loom:judge, or other role commands");
            println!("     Daemon Mode (autonomous orchestration):");
            println!("       cd {workspace_str} && ./.loom/scripts/cli/loom-daemon-start.sh");
            println!("       Then in Claude Code: /loom:loom");
            Ok(())
        }
        Err(e) => {
            eprintln!("\nFailed to initialize workspace: {e}");
            std::process::exit(1);
        }
    }
}

/// Handle CLI commands (init, stats, validate modes)
/// Handle `loom-daemon update-gitignore [PATH]` (Issue #4280).
///
/// Rewrites only the marker-delimited Loom-managed `.gitignore` block, converging
/// it on the current `EPHEMERAL_PATTERNS` set. This is the standalone refresh
/// entry point `resync-installed.sh` calls so existing consumer installs pick up
/// newly-ignored runtime paths without a full `init`. Idempotent: a workspace
/// already carrying the current block is a byte-for-byte no-op.
pub(crate) fn handle_update_gitignore_command(workspace: &str) -> Result<()> {
    let workspace_path = std::path::Path::new(workspace);
    let absolute_workspace = if workspace_path.is_absolute() {
        workspace_path.to_path_buf()
    } else {
        std::env::current_dir()?.join(workspace_path)
    };

    crate::init::update_gitignore(&absolute_workspace)
        .map_err(|e| anyhow!("Failed to update .gitignore: {e}"))?;

    println!(
        "Refreshed the Loom-managed .gitignore block in {}",
        absolute_workspace.display()
    );
    Ok(())
}

pub(crate) fn handle_validate_command(
    workspace: &str,
    format: &str,
    strict: bool,
    verbose: bool,
) -> Result<()> {
    use crate::config_resolver;
    use role_validation::{format_validation_result, validate_from_config, ValidationMode};

    let workspace_path = std::path::Path::new(workspace);
    let absolute_workspace = if workspace_path.is_absolute() {
        workspace_path.to_path_buf()
    } else {
        std::env::current_dir()?.join(workspace_path)
    };

    // #4059: resolve the effective config through the full tier chain rather
    // than reading the legacy `.loom/config.json` directly. Under tiering,
    // "the legacy file is absent" no longer implies "there is no config" — a
    // repo may configure `terminals` entirely from `.loom-project/project.json`
    // or `.loom-local/local.json`.
    let config = config_resolver::resolve_effective_config(&absolute_workspace);

    // The tiers searched, in precedence order — named in every "not found" error
    // (Finding 5: both text and json branches).
    let mut searched_tiers: Vec<String> = Vec::new();
    if let Some(defaults) = config_resolver::private_defaults_path() {
        searched_tiers.push(defaults.display().to_string());
    }
    searched_tiers.push(
        absolute_workspace
            .join(config_resolver::LEGACY_CONFIG_REL)
            .display()
            .to_string(),
    );
    searched_tiers.push(
        absolute_workspace
            .join(config_resolver::PROJECT_CONFIG_REL)
            .display()
            .to_string(),
    );
    searched_tiers.push(
        absolute_workspace
            .join(config_resolver::FLEET_REPO_CONFIG_REL)
            .display()
            .to_string(),
    );
    searched_tiers.push(
        absolute_workspace
            .join(config_resolver::LOCAL_CONFIG_REL)
            .display()
            .to_string(),
    );

    // #11703: surface repo-vs-fleet disagreements so silent shadowing can't happen.
    let conflicts = config_resolver::tier_conflicts(&absolute_workspace);
    if format != "json" && !conflicts.is_empty() {
        eprintln!("Config conflicts between fleet and other tiers (first value is in effect):");
        for c in &conflicts {
            eprintln!("  {}", c.key);
            for (i, (path, val)) in c.values.iter().enumerate() {
                let tag = if i == 0 { " (in effect)" } else { "" };
                eprintln!("    {val} <- {}{tag}", path.display());
            }
        }
    }

    // Retargeted precondition (#4059) — stated verbatim for #4062 to mirror:
    //   "A workspace is validatable iff resolve_effective_config(workspace)
    //    yields a `terminals` array with at least one element; otherwise the
    //    command exits 1, naming every tier it searched."
    let has_terminals = config
        .get("terminals")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|arr| !arr.is_empty());

    if !has_terminals {
        if format == "json" {
            let err = serde_json::json!({
                "error": "No Loom config with a non-empty terminals array found in any tier",
                "searched": searched_tiers,
            });
            println!("{}", serde_json::to_string(&err)?);
        } else {
            eprintln!(
                "Error: No Loom config with a non-empty `terminals` array found in any tier."
            );
            eprintln!("\nSearched (lowest to highest precedence):");
            for tier in &searched_tiers {
                eprintln!("  - {tier}");
            }
            eprintln!("\nMake sure you're in a Loom workspace or specify the path:");
            eprintln!("  loom-daemon validate /path/to/workspace");
        }
        std::process::exit(1);
    }

    let mode = if strict {
        ValidationMode::Strict
    } else {
        ValidationMode::Warn
    };

    let result = validate_from_config(&config, mode);

    if format == "json" {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        if verbose {
            println!("\nValidating role configuration...");
            println!("  Workspace: {}", absolute_workspace.display());
            println!();
        }

        let output = format_validation_result(&result, verbose);
        if !output.is_empty() {
            print!("{output}");
        }

        if result.warnings.is_empty() && result.errors.is_empty() {
            println!("All role dependencies are satisfied.");
        }
    }

    if !result.errors.is_empty() {
        std::process::exit(1);
    } else if !result.warnings.is_empty() && strict {
        std::process::exit(2);
    }

    Ok(())
}

/// `loom-daemon sweep-outcomes` — local inspection path for the durable
/// `sweep.outcome` telemetry journal (Issue #4704, absorbs #4137). Purely
/// file-based, like `calibrate` — no running daemon required. With no
/// `--records` flag, prints the "success rate and median duration by model"
/// summary #4137 AC4 asked for; `--records` lists individual outcome records
/// instead (newest first), both respecting `--model`/`--result`/`--limit`.
pub(crate) fn handle_sweep_outcomes_command(
    workspace: &str,
    model_filter: Option<&str>,
    result_filter: Option<&str>,
    records_mode: bool,
    limit: Option<usize>,
    pending_export: bool,
    json: bool,
) -> Result<()> {
    use crate::observability::backfill;
    use crate::sweep_outcomes;
    use crate::telemetry;
    use crate::worktree_ops::repo;

    let repo_root = repo::resolve_repo_root(workspace)?;
    let path = sweep_outcomes::default_outcome_telemetry_path(&repo_root);

    if pending_export {
        let pending = backfill::pending_count(&repo_root);
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({ "pending_export": pending }))?
            );
        } else if pending == 0 {
            println!("0 local outcome record(s) pending export — the backfill drain is caught up.");
        } else {
            println!(
                "{pending} local outcome record(s) recorded at {} but not yet attempted for export \
                 (Issue #5084 — self-heals on the daemon's next backfill pass).",
                path.display()
            );
        }
        return Ok(());
    }

    let result_filter: Option<telemetry::SweepResult> =
        result_filter.map(parse_sweep_result_arg).transpose()?;

    let mut entries: Vec<(DateTime<Utc>, telemetry::SweepOutcomeRecord)> =
        sweep_outcomes::read_all_outcome_telemetry(&path)
            .into_iter()
            .filter_map(|envelope| match envelope.record {
                telemetry::TelemetryRecord::SweepOutcome(record) => {
                    Some((envelope.emitted_at, record))
                }
                _ => None,
            })
            .filter(|(_, record)| {
                let model_key = record.model.as_deref().unwrap_or("default");
                let model_ok = model_filter.is_none() || model_filter == Some(model_key);
                let result_ok = result_filter.is_none() || result_filter == Some(record.result);
                model_ok && result_ok
            })
            .collect();

    // Newest first — `emitted_at` is the daemon-stamped envelope time, not
    // file position, so this is correct even across a rotation boundary.
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    if let Some(limit) = limit {
        entries.truncate(limit);
    }

    if records_mode {
        if json {
            let records: Vec<&telemetry::SweepOutcomeRecord> =
                entries.iter().map(|(_, r)| r).collect();
            println!("{}", serde_json::to_string_pretty(&records)?);
        } else if entries.is_empty() {
            println!("No sweep.outcome telemetry records found at {}", path.display());
        } else {
            println!(
                "{:<8} {:<26} {:<10} {:<10} {:>10}  {:<6} EMITTED_AT",
                "ISSUE", "SWEEP_ID", "MODEL", "RESULT", "DURATION", "PR"
            );
            for (emitted_at, record) in &entries {
                let model = record.model.as_deref().unwrap_or("default");
                let pr = record
                    .pr_number
                    .map_or_else(|| "-".to_string(), |n| format!("#{n}"));
                println!(
                    "{:<8} {:<26} {:<10} {:<10} {:>9}s  {:<6} {}",
                    record.issue,
                    record.sweep_id,
                    model,
                    format!("{:?}", record.result).to_lowercase(),
                    record.total_duration_sec,
                    pr,
                    emitted_at.to_rfc3339(),
                );
            }
        }
        return Ok(());
    }

    let records: Vec<telemetry::SweepOutcomeRecord> = entries.into_iter().map(|(_, r)| r).collect();
    let summary = sweep_outcomes::summarize_by_model(&records);
    if json {
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else if summary.is_empty() {
        println!("No sweep.outcome telemetry records found at {}", path.display());
    } else {
        println!("{:<12} {:>8} {:>10} {:>14}", "MODEL", "TOTAL", "SUCCESS%", "MEDIAN_SEC");
        for group in &summary {
            println!(
                "{:<12} {:>8} {:>9.1}% {:>14}",
                group.model,
                group.total,
                group.success_rate * 100.0,
                group.median_duration_sec
            );
        }
    }
    Ok(())
}

/// Parse `loom-daemon sweep-outcomes --result <VALUE>` into a
/// [`crate::telemetry::SweepResult`]. Case-insensitive; accepts both
/// `cancelled` and `canceled` spellings.
fn parse_sweep_result_arg(s: &str) -> Result<crate::telemetry::SweepResult> {
    use crate::telemetry::SweepResult;
    match s.to_ascii_lowercase().as_str() {
        "success" => Ok(SweepResult::Success),
        "failure" => Ok(SweepResult::Failure),
        "cancelled" | "canceled" => Ok(SweepResult::Cancelled),
        "blocked" => Ok(SweepResult::Blocked),
        other => bail!(
            "unknown --result value {other:?} (expected one of: success, failure, cancelled, blocked)"
        ),
    }
}
