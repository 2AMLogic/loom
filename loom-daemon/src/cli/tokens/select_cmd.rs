//! `loom-daemon tokens select` — the pool's token-selection entry point.
//!
//! Extracted from `cli/tokens.rs`'s inline `TokensAction::Select` match arm
//! (issue #8146) so the parent file does not grow while this handler gains
//! arguments. Behavior is otherwise unchanged.

use anyhow::{anyhow, Result};

use super::resolve_tokens_workspace;
use crate::shell_quote::shell_quote;
use std::path::Path;

/// Set by `spawn-claude.sh` on the one `tokens select` that draws a launch's
/// seat (#15418), so that draw is carried back to the launch's open
/// `loom.runtime.run` span. Only the adapter's own launch-time call sets it:
/// a manual `tokens select`, and `claude-wrapper.sh`'s mid-run rotation
/// reselect, draw a seat the launch did not start on and must not be recorded.
const FOR_LAUNCH_ENV: &str = "LOOM_TOKENS_SELECT_FOR_LAUNCH";

fn record_launch_seat(workspace: &Path, account: &str) {
    if std::env::var_os(FOR_LAUNCH_ENV).is_some_and(|value| !value.is_empty()) {
        crate::observability::llm_account::record_drawn_seat(workspace, "claude", account);
    }
}

/// The pool account the calling process runs on: the one its credential
/// matches, else the one its launcher named.
fn current_account(workspace: &Path) -> Option<String> {
    std::env::var("CLAUDE_CODE_OAUTH_TOKEN")
        .ok()
        .and_then(|token| crate::tokens_pool::select::account_for_token(workspace, &token))
        .or_else(|| std::env::var("LOOM_TOKEN_NAME").ok())
        .filter(|name| !name.is_empty())
}

/// Parsed `tokens select` arguments. A struct rather than six positional
/// parameters so the call site stays readable and a future flag cannot be
/// silently transposed with a neighbour of the same type.
pub(crate) struct SelectArgs {
    pub workspace: String,
    pub provider: String,
    pub export: bool,
    pub no_key: bool,
    pub auto_unpin: bool,
    /// Raw model alias or pinned ID this spawn will run (`--model`, issue
    /// #8058). Narrows the `.bad_tokens` skip to that model's class; `None`,
    /// or a value the classifier does not recognize, selects account-wide.
    pub model: Option<String>,
    /// The spawning role's name (`LOOM_ROLE`), when the caller knows it.
    /// Used for Codex guard readiness; `None` — the default, and every
    /// pre-#8146 caller — selects exactly as before.
    pub role: Option<String>,
    /// `--pin-account` (issue #14981): the one Claude account a session
    /// resume may run in. `None` selects as before.
    pub pin_account: Option<String>,
}

/// Handle `loom-daemon tokens select`.
///
/// # Errors
/// Returns an error for an unparseable `--provider`, an unresolvable
/// `--workspace`, or a failed Codex account selection. An empty Claude pool
/// exits the process with `EX_CONFIG` (78) rather than returning, preserving
/// the exit code `spawn-claude.sh` keys on.
pub(crate) fn handle_select(args: SelectArgs) -> Result<()> {
    use crate::tokens_pool::select;

    let SelectArgs {
        workspace,
        provider,
        export,
        no_key,
        auto_unpin,
        model,
        role,
        pin_account,
    } = args;
    // #5609 (design D8/D9): parsed through `AccountProvider`'s
    // `FromStr` rather than compared against two hardcoded string
    // literals, so the valid vocabulary has exactly one definition
    // and the error message enumerates it from that same place.
    let provider: crate::tokens_pool::AccountProvider =
        provider.parse().map_err(|error| anyhow!("{error}"))?;
    let ws = resolve_tokens_workspace(&workspace)?;
    // Resolved workspace (issue #4948, suggested-fix option 3) —
    // always stderr so `--export`'s stdout stays eval-safe and
    // `--json`'s (non-`--export`) stdout stays a bare JSON object.
    eprintln!("Resolved workspace: {}", ws.display());
    if provider == crate::tokens_pool::AccountProvider::Codex {
        // #8277: the same `--model` this arm's Claude sibling already
        // accepts (see `select_token_for_model`) now also
        // narrows Codex selection past a class-scoped
        // `MODEL_CREDITS_EXHAUSTED` hold (#8058 Phase 2).
        let selected = crate::runtime_preference::codex_guard::select(
            &ws,
            model.as_deref(),
            role.as_deref(),
            |_| true,
        )?;
        let crate::tokens_pool::AccountBinding::CodexHome { directory } = &selected.binding;
        if export {
            println!("export CODEX_HOME={}", shell_quote(&directory.display().to_string()));
            println!(
                "export LOOM_ACCOUNT_PROVIDER='{}'\nexport LOOM_ACCOUNT_NAME={}",
                selected.id.provider,
                shell_quote(&selected.id.name)
            );
            // #5609 AC 6: alongside the existing PROVIDER/NAME pair,
            // so a dispatched sweep can be correlated back to the
            // exact upstream account. Codex's storage backend has no
            // upstream id to carry (see `SelectedAccount::upstream_id`
            // doc comment), so this is a no-op today and becomes live
            // the day a Codex-backed `ProviderAdapter` gains one.
            if let Some(upstream_id) = &selected.upstream_id {
                println!("export LOOM_ACCOUNT_UPSTREAM_ID={}", shell_quote(upstream_id));
            }
            println!("LOOM_TOKEN_MODE='{}'", selected.mode);
        } else {
            println!(
                "{}",
                serde_json::json!({
                    "provider": selected.id.provider.to_string(),
                    "name": selected.id.name,
                    "upstream_id": selected.upstream_id,
                    "credential_kind": "codex_home",
                    "credential_reference": directory,
                    "mode": selected.mode,
                })
            );
        }
        return Ok(());
    }
    debug_assert_eq!(provider, crate::tokens_pool::AccountProvider::Claude);
    // #15975: the launcher draws an unpinned Claude launch's seat itself, through
    // this same function, so the adapter's `tokens select` and that draw ask
    // the pool for exactly the same thing.
    // Only claude-wrapper's post-failure draw sets LOOM_TOKEN_ROTATE_FROM.
    // LOOM_TOKEN_NAME alone is inherited by normal launches and must not
    // defeat affinity.
    let rotate_from = std::env::var("LOOM_TOKEN_ROTATE_FROM").ok();
    // Wrappers released before #18122 send nothing on a retry. They are still
    // within SUPPORTS_INSTALLED, and a repo runs its installed copy until the
    // workspace resync lands.
    // Every spawn-claude.sh launch passes --auto-unpin, so an exported draw
    // without it that already runs on a pool account is such a retry.
    let unreported = (rotate_from.is_none() && export && !auto_unpin)
        .then(|| current_account(&ws))
        .flatten();
    let rotation = rotate_from.filter(|name| !name.is_empty()).map(|name| {
        let mut history = std::env::var("LOOM_TOKEN_ROTATE_HISTORY")
            .ok()
            .and_then(|raw| serde_json::from_str::<select::RotationHistory>(&raw).ok())
            .unwrap_or_default();
        history.record(&name);
        history
    });
    let selection = select::select_launch_seat(
        &ws,
        select::LaunchSeatRequest {
            model: model.as_deref(),
            pin_account: pin_account.as_deref(),
            rotate_from: match (&rotation, &unreported) {
                (Some(history), _) => select::RotateFrom::Tried(history),
                (None, Some(current)) => select::RotateFrom::Unreported(current),
                (None, None) => select::RotateFrom::Launch,
            },
            auto_unpin,
        },
    );
    match selection {
        Ok(sel) => {
            record_launch_seat(&ws, &sel.name);
            if export {
                if no_key {
                    println!(
                        "# selected={} mode={} file={}",
                        sel.name,
                        sel.mode,
                        sel.file.display()
                    );
                } else {
                    // Tokens are base64/hex-like and never contain a
                    // single quote in practice; this is a simple
                    // wrap, not a full Python repr() escape.
                    println!("export CLAUDE_CODE_OAUTH_TOKEN='{}'", sel.key);
                    // Shell-evalable (issue #4228): lets
                    // spawn-claude.sh / claude-wrapper.sh `eval` this
                    // output directly instead of round-tripping
                    // through `python3 -c 'import json...'`.
                    println!("export LOOM_TOKEN_NAME='{}'", sel.name);
                    if let Some(history) = rotation {
                        // Like LOOM_TOKEN_MODE, this stays local to the wrapper.
                        println!(
                            "_rotation_history={}",
                            shell_quote(&serde_json::to_string(&history)?)
                        );
                    }
                    // #5609 AC 6: alongside the existing
                    // LOOM_TOKEN_NAME, so a dispatched sweep can be
                    // correlated back to the exact upstream account.
                    // `None` for a `.token` file with no `index.json`
                    // row (fail-open pool) — never fabricated.
                    if let Some(upstream_id) = &sel.upstream_id {
                        println!("export LOOM_ACCOUNT_UPSTREAM_ID='{upstream_id}'");
                    }
                    println!("LOOM_TOKEN_MODE='{}'", sel.mode);
                    println!(
                        "# selected={} mode={} file={}",
                        sel.name,
                        sel.mode,
                        sel.file.display()
                    );
                }
            } else {
                let mut obj = serde_json::Map::new();
                obj.insert("name".to_string(), serde_json::Value::String(sel.name));
                obj.insert("provider".to_string(), serde_json::Value::String(provider.to_string()));
                obj.insert("upstream_id".to_string(), serde_json::json!(sel.upstream_id));
                obj.insert(
                    "file".to_string(),
                    serde_json::Value::String(sel.file.display().to_string()),
                );
                obj.insert("mode".to_string(), serde_json::Value::String(sel.mode.to_string()));
                // Never the key: this form is for looking at the pool, and an
                // agent that runs it keeps stdout in its transcript. A launcher
                // that needs the credential asks for it with `--export`.
                println!("{}", serde_json::Value::Object(obj));
            }
            Ok(())
        }
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(select::EX_CONFIG);
        }
    }
}
