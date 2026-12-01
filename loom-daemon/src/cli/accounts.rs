//! `loom-daemon accounts` handler (Issue #4492): secret-safe machine-level
//! Codex account lifecycle commands over
//! `crate::tokens_pool::account_lifecycle`.

use crate::tokens_pool::account_scope::{
    resolve_accounts_registry, resolve_shared_registry, shadowed_shared_accounts, AccountsRegistry,
};
use anyhow::{anyhow, Result};

use super::accounts_session::handle_session_command;
use super::tokens::resolve_tokens_workspace;
use crate::cli::AccountsAction;

/// The `--workspace` default. A value equal to this is "wherever I am", which
/// [`resolve_accounts_registry`] may resolve to an enclosing Loom workspace or
/// to the shared machine-level registry; any other value is an explicitly
/// named workspace and is honoured literally (issue #8540).
const WORKSPACE_DEFAULT: &str = ".";

/// Resolve the registry this invocation acts on, from the raw `--workspace`
/// string (issue #8540).
fn resolve_registry(workspace: &str) -> Result<AccountsRegistry> {
    let resolved = resolve_tokens_workspace(workspace)?;
    resolve_accounts_registry(&resolved, workspace != WORKSPACE_DEFAULT)
}

/// Say which registry is in effect, and whether it shadows same-named accounts
/// in the shared one (issue #8540 acceptance criteria 2 and 3).
///
/// On **stderr**, and *before* the verb runs rather than after: `--json`
/// output stays machine-parseable on stdout, and a verb that fails (the
/// `no such account <name>` a shadowed shared account produces) still says
/// which registry it looked in — which is the whole diagnostic the operator
/// was missing.
fn announce_registry(registry: &AccountsRegistry) {
    eprintln!("Registry: {}", registry.describe());
    let shadowed = shadowed_shared_accounts(registry);
    if !shadowed.is_empty() {
        eprintln!(
            "note: this workspace's own registry shadows the shared machine-level registry for \
             account(s) {}; changes here do not affect the shared entries. Manage those with \
             `--workspace <the shared root>`.",
            shadowed.join(", ")
        );
    }
}

pub(crate) fn handle_accounts_command(action: AccountsAction, workspace: &str) -> Result<()> {
    use crate::tokens_pool::account_lifecycle::{
        login_exit_code, AccountLifecycle, AccountStatus, ProcessCodexRunner,
    };

    fn preserve_login_exit<T>(result: Result<T>) -> Result<T> {
        match result {
            Ok(value) => Ok(value),
            Err(error) => {
                if let Some(code) = login_exit_code(&error) {
                    eprintln!("error: {error}");
                    std::process::exit(code);
                }
                Err(error)
            }
        }
    }

    fn require_codex(provider: &str) -> Result<()> {
        if provider.eq_ignore_ascii_case("codex") {
            Ok(())
        } else {
            Err(anyhow!(
                "provider {provider:?} is not supported by `accounts`; Claude token behavior is unchanged"
            ))
        }
    }

    fn print_status(status: &AccountStatus, json: bool) -> Result<()> {
        if json {
            println!("{}", serde_json::to_string_pretty(status)?);
        } else {
            let mut line = format!(
                "codex/{}: {} ({:?}); credential={}, directory-permissions={}, \
                 auth-permissions={}, owner={}, session={}, login={:?}, hook-trust={}",
                status.name,
                if status.enabled {
                    "enabled"
                } else {
                    "disabled"
                },
                status.provenance,
                status.diagnostics.auth_shape,
                if status.diagnostics.directory_mode_valid {
                    "valid"
                } else {
                    "unsafe"
                },
                if status.diagnostics.auth_mode_valid {
                    "valid"
                } else {
                    "unsafe"
                },
                if status.diagnostics.owner_valid {
                    "valid"
                } else {
                    "mismatch"
                },
                // Which probe transport produced `login` below: the account's
                // own session container (issue #6927) or a host-direct
                // `codex login status`.
                if status.session_managed {
                    "container"
                } else {
                    "host"
                },
                status.login_state,
                status.hook_trust,
            );
            // Issue #14298: `accounts list` also reports each account's
            // registered private-clone repositories and session image.
            // Appended, and only when present, so every verb that does not
            // populate them keeps its line unchanged.
            if let Some(private) = &status.private_clone {
                let mut repos = vec![private.repository.as_str()];
                repos.extend(private.additional_repositories.iter().map(String::as_str));
                line.push_str(&format!(", repos={}", repos.join(",")));
            }
            if let Some(image) = &status.image {
                line.push_str(&format!(", image={image}"));
            }
            println!("{line}");
        }
        Ok(())
    }

    // `accounts list --provider claude` reads the Claude pool and its seats; it
    // never touches the Codex registry below (#14371). `--provider opencode`
    // lists registered OpenCode seats the same way (#14370).
    if let AccountsAction::List { provider, json } = &action {
        if super::accounts_session_opencode::is_opencode(provider) {
            let registry = resolve_registry(workspace)?;
            return super::accounts_session_opencode::list(registry.workspace.clone(), *json);
        }
        if super::accounts_session_claude::is_claude(provider)? {
            // Same workspace resolution as `accounts session status --provider claude`.
            let registry = resolve_registry(workspace)?;
            return super::accounts_session_claude::list(registry.workspace.clone(), *json);
        }
    }

    let registry = match &action {
        AccountsAction::Disable { shared: true, .. }
        | AccountsAction::Enable { shared: true, .. } => resolve_shared_registry()?,
        _ => resolve_registry(workspace)?,
    };
    announce_registry(&registry);
    let workspace = registry.workspace.clone();
    let service = AccountLifecycle::new(workspace.clone(), ProcessCodexRunner)?;
    match action {
        AccountsAction::Add {
            provider,
            name,
            device_auth,
            email,
            json,
        } => {
            require_codex(&provider)?;
            print_status(
                &preserve_login_exit(service.add_with_email(&name, device_auth, email.as_deref()))?,
                json,
            )
        }
        AccountsAction::Import {
            provider,
            name,
            auth_file,
            email,
            json,
        } => {
            require_codex(&provider)?;
            print_status(&service.import_with_email(&name, &auth_file, email.as_deref())?, json)
        }
        AccountsAction::List { provider, json } => {
            require_codex(&provider)?;
            let statuses = service.list(false)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&statuses)?);
            } else if statuses.is_empty() {
                println!("No Codex accounts registered.");
            } else {
                for status in &statuses {
                    print_status(status, false)?;
                }
            }
            Ok(())
        }
        AccountsAction::Check {
            provider,
            ranking,
            live,
            json,
        } => {
            require_codex(&provider)?;
            run_availability_check(&workspace, ranking, live, json)
        }
        AccountsAction::Status {
            provider,
            name,
            json,
        } => {
            require_codex(&provider)?;
            print_status(&service.status(&name)?, json)
        }
        AccountsAction::Disable {
            provider,
            name,
            json,
            ..
        } => {
            require_codex(&provider)?;
            print_status(&service.disable(&name)?, json)
        }
        AccountsAction::Enable {
            provider,
            name,
            json,
            ..
        } => {
            require_codex(&provider)?;
            print_status(&service.enable(&name)?, json)
        }
        AccountsAction::Reauth {
            provider,
            name,
            device_auth,
            json,
        } => {
            require_codex(&provider)?;
            print_status(&preserve_login_exit(service.reauth(&name, device_auth))?, json)
        }
        AccountsAction::Remove {
            provider,
            name,
            purge,
            json,
        } => {
            require_codex(&provider)?;
            let result = service.remove(&name, purge)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else if let Some(reference) = result.recovery_reference {
                println!(
                    "Retired codex/{} to private quarantine as {reference}. Recovery remains \
                     machine-local; re-import its auth.json to restore.",
                    result.name
                );
            } else {
                println!("Irreversibly purged codex/{}.", result.name);
            }
            Ok(())
        }
        AccountsAction::Session { action } => handle_session_command(action, workspace),
        AccountsAction::Rename {
            provider,
            old_name,
            new_name,
            json,
        } => {
            require_codex(&provider)?;
            print_status(&service.rename(&old_name, &new_name)?, json)
        }
        AccountsAction::Adopt {
            provider,
            name,
            json,
        } => {
            require_codex(&provider)?;
            print_status(&service.adopt(&name)?, json)
        }
        AccountsAction::Provision {
            provider,
            name,
            all,
            from,
            dry_run,
            skip_hooks,
            json,
        } => run_provision(
            &provider,
            name.as_deref(),
            all,
            from,
            dry_run,
            skip_hooks,
            json,
            &workspace,
        ),
        AccountsAction::ResetCredit { action } => match action {
            super::accounts_args::ResetCreditAction::Consume {
                provider,
                account,
                idempotency_key,
                force,
                json,
            } => {
                require_codex(&provider)?;
                run_reset_credit_consume(&account, idempotency_key, force, json, &workspace)
            }
        },
    }
}

/// `loom-daemon accounts provision [--all|<name>]` (issue #8672).
///
/// # Exit-code contract
///
/// | Exit | Meaning |
/// |---|---|
/// | `0` | Every selected profile was provisioned (or was already up to date). |
/// | `1` | At least one profile could not be provisioned; each failure is named on stderr. The others were still provisioned. |
/// | other | The ordinary CLI error path (no such provider, unresolvable default profile). |
///
/// Output is secret-free by construction: a profile is identified by its
/// directory name only, and the provisioner never opens the credential file.
#[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
fn run_provision(
    provider: &str,
    name: Option<&str>,
    all: bool,
    from: Option<std::path::PathBuf>,
    dry_run: bool,
    skip_hook_bridge: bool,
    json: bool,
    workspace: &std::path::Path,
) -> Result<()> {
    use crate::tokens_pool::profile_provisioning::{
        default_profile_home, profile_dir_for, provision_all, provision_profile, ProvisionOptions,
        ProvisionReport,
    };
    use crate::tokens_pool::profile_sharing::rules_for;

    let rules = rules_for(provider).ok_or_else(|| {
        anyhow!(
            "provider {provider:?} has no profile sharing table; `accounts provision` supports: \
             codex"
        )
    })?;
    if name.is_none() && !all {
        return Err(anyhow!("name an account, or pass --all"));
    }
    let source = match from {
        Some(explicit) => explicit,
        None => default_profile_home(rules).ok_or_else(|| {
            anyhow!(
                "could not locate the default {} profile; pass --from <dir> or set {}",
                rules.provider,
                rules.default_home_env
            )
        })?,
    };
    let options = ProvisionOptions {
        source,
        workspace: workspace.to_path_buf(),
        dry_run,
        skip_hook_bridge,
    };

    let results: Vec<(String, Result<ProvisionReport>)> = match name {
        Some(one) => vec![(
            one.to_string(),
            profile_dir_for(rules, workspace, one)
                .and_then(|profile| provision_profile(rules, &profile, &options)),
        )],
        None => provision_all(rules, workspace, &options),
    };
    if results.is_empty() {
        println!("No {} accounts registered on this host; nothing to provision.", rules.provider);
        return Ok(());
    }

    let mut failed = 0usize;
    let mut reports = Vec::new();
    for (account, result) in results {
        match result {
            Ok(report) => {
                if !json {
                    println!(
                        "{}/{}: {}{}",
                        rules.provider,
                        report.profile,
                        if report.changed {
                            "provisioned"
                        } else {
                            "already up to date"
                        },
                        if dry_run { " (dry run)" } else { "" }
                    );
                    for surface in &report.surfaces {
                        println!(
                            "    {:<10} {:<18} {}",
                            surface.action, surface.path, surface.detail
                        );
                    }
                    if let Some(hooks) = &report.hook_bridge {
                        println!("    hook-bridge  {}", hooks.detail);
                    }
                }
                reports.push(report);
            }
            Err(error) => {
                failed += 1;
                eprintln!("error: {}/{account}: {error:#}", rules.provider);
            }
        }
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&reports)?);
    }
    if failed > 0 {
        std::process::exit(1);
    }
    Ok(())
}

/// `loom-daemon accounts check [--ranking]` (issue #8407) — the Codex
/// availability probe, the `tokens check --ranking` analogue.
///
/// # Exit-code contract
///
/// | Exit | Meaning |
/// |---|---|
/// | `0` | A report was produced. **Includes a host with no Codex profiles**, which says so and exits `0` — "no pool" is not a pool failure, and a script gating on this must not treat an un-provisioned host as an outage. |
/// | `1` | Codex accounts exist but **none is dispatchable right now** — every one is rate-limited, exhausted, blocked, disabled, or errored. This is the pre-dispatch signal that routing codex work here will fail at selection. |
/// | other | The ordinary CLI error path (unreadable registry, unwritable ranking file). |
///
/// This is deliberately stricter than `tokens check`, which exits `1` only
/// when every row is `error`/`skipped`: that command's consumers re-derive
/// selectability from `.ranking` themselves, whereas this one exists
/// precisely to answer "can this host take codex work right now".
///
/// Output is secret-free by construction: every field comes from the account
/// registry, `account-health.json`, or the numeric `rate_limits` snapshot —
/// `auth.json` is never opened.
fn run_availability_check(
    workspace: &std::path::Path,
    ranking: bool,
    live: bool,
    json: bool,
) -> Result<()> {
    use crate::tokens_pool::codex_check::{self, CheckOptions};

    eprintln!("Resolved workspace: {}", workspace.display());
    let (report, effects) = codex_check::run_check(
        workspace,
        CheckOptions {
            write_ranking: ranking,
            live,
        },
        chrono::Utc::now(),
    )?;

    for diagnostic in &effects.probe_diagnostics {
        eprintln!("{diagnostic}");
    }

    if report.accounts.is_empty() {
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "workspace": workspace.display().to_string(),
                    "accounts": [],
                    "ranking_path": serde_json::Value::Null,
                }))?
            );
        } else {
            println!(
                "No Codex accounts registered on this host; nothing to probe. Add one with \
                 `loom-daemon accounts add codex <name>`."
            );
        }
        return Ok(());
    }

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "workspace": workspace.display().to_string(),
                "report": report.to_json(),
                "ranking_path": effects
                    .ranking_written
                    .as_ref()
                    .map(|path| path.display().to_string()),
                "marked_exhausted": effects.marked_exhausted,
                "cleared": effects.cleared,
            }))?
        );
    } else {
        println!("{}", codex_check::format_table_for(&report, live));
        if let Some(path) = &effects.ranking_written {
            println!("Ranking written to {}", path.display());
        }
        for name in &effects.marked_exhausted {
            println!("Held codex/{name} from selection until its window rolls over.");
        }
        for name in &effects.cleared {
            println!("Released codex/{name}'s exhaustion hold — measured headroom is newer.");
        }
    }

    if !codex_check::has_usable_account(&report) {
        std::process::exit(1);
    }
    Ok(())
}

/// `loom-daemon accounts reset-credit consume <account>` (issue #16348):
/// spend one Codex rate-limit reset credit through `codex app-server`.
///
/// # Exit-code contract
///
/// | Exit | Meaning |
/// |---|---|
/// | `0` | The backend answered `reset`. |
/// | `1` | Everything else, each reported by its own word: the backend's other three answers, `unknown` (retry with the printed key), `unsupported`, `refused` (nothing sent), or a probe detail such as `session_unavailable` (nothing attempted). |
/// | other | The ordinary CLI error path: no such account, or an `--idempotency-key` outside the charset, which clap refuses before anything runs. |
///
/// The account is consumed inside its session container when it is
/// session-managed (ADR-0017); with no container running nothing is attempted.
/// Output is secret-free by construction: the report carries the outcome, the
/// key and the windows' numbers — no credit id, token or email.
fn run_reset_credit_consume(
    reference: &str,
    idempotency_key: Option<String>,
    force: bool,
    json: bool,
    workspace: &std::path::Path,
) -> Result<()> {
    use crate::tokens_pool::account_registry::{
        account_inventory, account_matches_reference, AccountProvider,
    };
    use crate::tokens_pool::codex_probe::{ProbeOutcome, ProcessProbeTransport};
    use crate::tokens_pool::codex_reset_credit::{consume_reset_credit, new_idempotency_key};

    // Resolved to its descriptor first: the container name, the `account`
    // label and the output all use the profile's short name, never the raw
    // reference, which may be an email.
    let account = account_inventory(workspace, AccountProvider::Codex)?
        .into_iter()
        .find(|account| account_matches_reference(account, reference))
        .ok_or_else(|| {
            anyhow!(
                "Codex account {reference:?} does not exist (checked profile names and registered \
                 emails)"
            )
        })?;
    let name = account.id.name.clone();
    let key = idempotency_key.unwrap_or_else(new_idempotency_key);

    // Said before anything is sent, so a process killed mid-attempt still
    // leaves the key a retry needs. On stderr: stdout is the report's.
    eprintln!("idempotency key: {key} (retry this attempt with --idempotency-key {key})");

    // A one-shot caller registers the standalone ops sink so the attempt's
    // `loom.codex_session.reset_credit_consumes` point exports instead of
    // vanishing with the process (#14129's precedent), then drains it once.
    const RESET_CREDIT_QUEUE_TAG: &str = "reset-credit";
    let config = crate::observability::read_config(workspace);
    let export_in_process = crate::observability::standalone_ops::register_sink(
        &config,
        workspace,
        RESET_CREDIT_QUEUE_TAG,
    );
    let report = consume_reset_credit(
        &ProcessProbeTransport,
        &name,
        &account.credential_reference,
        &key,
        force,
        chrono::Utc::now(),
    )?;
    if export_in_process {
        let _ = crate::observability::standalone_ops::flush_pending(
            &config,
            workspace,
            RESET_CREDIT_QUEUE_TAG,
            std::time::Duration::from_secs(10),
        );
    }

    if let Some(diagnostic) = &report.diagnostic {
        eprintln!("{diagnostic}");
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&report.to_json(&name))?);
    } else {
        println!("codex/{name}: {} — {}", report.outcome.token(), report.outcome.explain(&key));
        if let Some(before) = &report.before {
            println!("  before: {}", before.line());
        }
        if let Some(after) = &report.after {
            println!("  after:  {}", after.line());
        }
        if let Some(detail) = report.after_error.as_ref().and_then(ProbeOutcome::detail) {
            println!("  after:  the re-probe measured nothing ({detail})");
        }
    }
    if !report.outcome.spent() {
        std::process::exit(1);
    }
    Ok(())
}
