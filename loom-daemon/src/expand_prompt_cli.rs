//! Native CLI subcommand `loom-daemon expand-prompt` (#17339).
//!
//! Single canonical Rust implementation of prompt-profile resolution
//! (`LOOM_PROMPT_PROFILE` > `runtimes.rolePromptProfiles.<role>` >
//! `runtimes.promptProfile` > `"auto"`), `"auto"` model-tier routing
//! (`frontier` Claude/Freehand -> `"freehand"`, `executor` & other runtimes ->
//! `"minimal"`, no minimal contract -> `"stock"`, `/loom:sweep*` ->
//! `"stock"`), and shell-adapter `/loom:<role>` prompt expansion with the
//! 1-line truthful `Time budget:` header.
//!
//! `defaults/scripts/lib/expand-role-prompt.sh` delegates here when a capable
//! `loom-daemon` binary is available (and retains a pure shell/python fallback
//! for binary-less hermetic environments), eliminating Rust-vs-Shell drift.

use anyhow::Result;
use clap::{Args, Subcommand};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::worker_spawn::prompt::{
    format_time_budget_header, has_minimal_contract, minimal_role_candidates,
    resolve_prompt_profile, role_invocation,
};

#[derive(Debug, Args)]
pub struct ExpandPromptArgs {
    /// Workspace root directory (defaults to `LOOM_WORKSPACE`, else `.`).
    #[arg(long, global = true)]
    pub workspace: Option<PathBuf>,

    #[command(subcommand)]
    pub action: ExpandPromptAction,
}

#[derive(Debug, Subcommand)]
pub enum ExpandPromptAction {
    /// Resolve the configured or effective prompt profile (`stock`, `slim-tools`,
    /// `minimal`, or `freehand`).
    Resolve(ResolveProfileArgs),

    /// Pre-expand a `/loom:<role> [args]` prompt string for a shell runtime adapter.
    Expand(ExpandRoleArgs),

    /// Print the `skills.config` override that leaves the `loom-*` skills out
    /// of a short-contract Codex launch; `args` are the caller's Codex arguments.
    CodexSkills {
        #[arg(last = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

#[derive(Debug, Clone, Args)]
pub struct ResolveProfileArgs {
    /// Raw role name (defaults to `LOOM_ROLE`, else extracted from `--prompt`).
    #[arg(long, allow_hyphen_values = true)]
    pub role: Option<String>,

    /// Target runtime (`claude`, `codex`, `freehand`, `agy`, etc.).
    #[arg(long, default_value = "claude", allow_hyphen_values = true)]
    pub runtime: String,

    /// Model identifier or alias (defaults to `LOOM_MODEL`).
    #[arg(long, allow_hyphen_values = true)]
    pub model: Option<String>,

    /// Optional prompt string (used to extract role and protect `/loom:sweep*`).
    #[arg(long, allow_hyphen_values = true)]
    pub prompt: Option<String>,

    /// Explicit requested profile override (defaults to `LOOM_PROMPT_PROFILE`, else config).
    #[arg(long, allow_hyphen_values = true)]
    pub requested: Option<String>,

    /// Print the raw configured profile token before runtime/model-tier mapping.
    #[arg(long)]
    pub configured_only: bool,
}

#[derive(Debug, Clone, Args)]
pub struct ExpandRoleArgs {
    /// Prompt text to expand (e.g. `/loom:judge 123`).
    #[arg(long, allow_hyphen_values = true)]
    pub prompt: String,

    /// Profile to expand under (`stock`, `slim-tools`, `minimal`, `freehand`, `auto`).
    #[arg(long, allow_hyphen_values = true)]
    pub profile: Option<String>,
}

/// Classify a model id or alias into `"frontier"` or `"executor"` (#17331 / #17339).
#[must_use]
pub fn classify_model_tier(model: Option<&str>) -> &'static str {
    let m = model.unwrap_or("").trim().to_ascii_lowercase();
    if m.contains("opus") || m.contains("fable") || m.contains("astra") {
        "frontier"
    } else if m.contains("sonnet")
        || m.contains("haiku")
        || m.contains("sol")
        || m.contains("flash")
        || m.contains("neon")
        || m.contains("glm")
    {
        "executor"
    } else {
        "frontier"
    }
}

/// Map a requested profile (`stock`, `slim-tools`, `minimal`, `freehand`, `auto`)
/// + `(runtime, model, prompt)` under `root` to the effective adapter profile.
///
/// `/loom:sweep*` (case-insensitive) always stays `"stock"` so Claude Code
/// retains `Task` subagent tools and slash-command expansion. `auto` is also
/// `"stock"` unless `prompt` is a `/loom:<role>` launch whose role has a
/// minimal contract under `root` (#17713): it only selects between contracts
/// that exist, so a launch without one keeps the `stock` tools, flags and
/// system prompt.
#[must_use]
pub fn resolve_effective_prompt_profile(
    requested: &str,
    runtime: &str,
    model: Option<&str>,
    prompt: Option<&str>,
    root: &Path,
) -> &'static str {
    if let Some(p) = prompt {
        if p.to_ascii_lowercase().starts_with("/loom:sweep") {
            return "stock";
        }
    }
    let req = requested.trim().to_ascii_lowercase().replace('_', "-");
    let rt = runtime.trim().to_ascii_lowercase();
    match req.as_str() {
        "" | "stock" | "default" => "stock",
        "slim-tools" | "slim-tools-only" => {
            if rt == "claude" {
                "slim-tools"
            } else {
                "stock"
            }
        }
        "minimal" => "minimal",
        "freehand" => {
            if matches!(rt.as_str(), "claude" | "freehand") {
                "freehand"
            } else {
                "minimal"
            }
        }
        "auto" if !has_minimal_contract(root, prompt) => "stock",
        "auto" => {
            if classify_model_tier(model) == "frontier"
                && matches!(rt.as_str(), "claude" | "freehand")
            {
                "freehand"
            } else {
                "minimal"
            }
        }
        _ => "stock",
    }
}

/// Expand a `/loom:<role> [args]` prompt for shell runtime adapters (`claude`,
/// `codex`, `freehand`, `agy`/Tier-3) without duplicating `CLAUDE.md` or
/// appending native-harness (`loom_read`/`loom_bash`) instructions.
///
/// Unknown roles, non-`/loom:*` prompts, and `/loom:sweep*` prompts pass through
/// byte-for-byte unchanged.
#[must_use]
pub fn expand_adapter_role_prompt(
    repo_root: &Path,
    prompt: &str,
    profile: &str,
    started_utc: Option<&str>,
    timeout_secs: Option<&str>,
    deadline_utc: Option<&str>,
) -> String {
    expand_adapter_role_prompt_with(
        repo_root,
        prompt,
        profile,
        started_utc,
        timeout_secs,
        deadline_utc,
        |path| path.is_file().then(|| path.to_path_buf()),
    )
}

/// Run the adapter's lookup against the files visible to its launch.
pub(crate) fn expand_adapter_role_prompt_with(
    repo_root: &Path,
    prompt: &str,
    profile: &str,
    started_utc: Option<&str>,
    timeout_secs: Option<&str>,
    deadline_utc: Option<&str>,
    backing: impl Fn(&Path) -> Option<PathBuf>,
) -> String {
    if !prompt.starts_with("/loom:") || prompt.to_ascii_lowercase().starts_with("/loom:sweep") {
        return prompt.to_string();
    }
    let Some((raw_role, args)) = role_invocation(prompt) else {
        return prompt.to_string();
    };
    let canonical = crate::runtime_admission::canonical_role(raw_role)
        .map(str::to_string)
        .unwrap_or_else(|| raw_role.trim().to_ascii_lowercase().replace('_', "-"));
    if canonical == "sweep-lifecycle" || canonical.starts_with("sweep") {
        return prompt.to_string();
    }

    let mut prof_norm = profile.trim().to_ascii_lowercase().replace('_', "-");
    let use_minimal = matches!(prof_norm.as_str(), "minimal" | "freehand" | "auto");
    let file = format!("{canonical}.md");

    let mut candidate: Option<PathBuf> = None;
    if use_minimal {
        candidate = minimal_role_candidates(repo_root, &file)
            .into_iter()
            .find_map(|p| backing(&p));
    }
    // `auto` only swaps in a contract the role has. Without one it is `stock`,
    // time-budget header included (#17713).
    if prof_norm == "auto" && candidate.is_none() {
        prof_norm = "stock".to_string();
    }
    if candidate.is_none() {
        candidate = [
            repo_root.join(".loom-project/roles").join(&file),
            repo_root.join(".loom/roles").join(&file),
            repo_root.join("defaults/roles").join(&file),
        ]
        .into_iter()
        .find_map(|p| backing(&p));
    }

    let Some(path) = candidate else {
        return prompt.to_string();
    };
    // Read only the first file found. A read failure passes through exactly
    // as the adapter does, even if a lower-priority file is readable.
    let Ok(raw_body) = std::fs::read_to_string(path) else {
        return prompt.to_string();
    };
    // An invocation wrapper alone cannot stand in for role instructions.
    if raw_body.trim().is_empty() {
        return prompt.to_string();
    }

    let inv = if args.is_empty() {
        format!("This session was invoked as `/loom:{raw_role}`, with no argument.")
    } else {
        format!(
            "This session was invoked as `/loom:{raw_role} {args}`, with the argument `{args}`."
        )
    };

    let budget_suffix = if matches!(prof_norm.as_str(), "" | "stock" | "default") {
        String::new()
    } else {
        format_time_budget_header(started_utc, timeout_secs, deadline_utc)
            .map(|line| format!("\n{line}"))
            .unwrap_or_default()
    };

    let body = raw_body.replace("$ARGUMENTS", args);
    let body_trimmed = body.trim_end_matches('\n');
    format!("{inv}{budget_suffix}\n\n{body_trimmed}\n\n{inv}")
}

fn resolve_workspace(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    if let Some(ws) = std::env::var_os("LOOM_WORKSPACE").filter(|v| !v.is_empty()) {
        return PathBuf::from(ws);
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if let Some(common_git) = crate::git_utils::git_common_dir(&cwd) {
        if let Some(primary) = common_git.parent() {
            return primary.to_path_buf();
        }
    }
    cwd
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn dispatch(args: ExpandPromptArgs) -> Result<()> {
    let root = resolve_workspace(args.workspace.as_deref());
    dispatch_to(args, &root, &mut io::stdout().lock())
}

fn dispatch_to(args: ExpandPromptArgs, root: &Path, stdout: &mut dyn Write) -> Result<()> {
    match args.action {
        ExpandPromptAction::CodexSkills { args } => {
            if let Some(value) = crate::codex_skills::override_value(root, &args) {
                write!(stdout, "{value}")?;
            }
            Ok(stdout.flush()?)
        }
        ExpandPromptAction::Resolve(res) => {
            let env_profile = res
                .requested
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| non_empty_env("LOOM_PROMPT_PROFILE"));
            let inferred_role = res
                .role
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| non_empty_env("LOOM_ROLE"))
                .or_else(|| {
                    res.prompt
                        .as_deref()
                        .and_then(role_invocation)
                        .map(|(r, _)| r.to_string())
                });
            let configured = if let Some(ref ov) = env_profile {
                ov.trim().to_string()
            } else {
                let effective_cfg = crate::config_resolver::resolve_effective_config(root);
                resolve_prompt_profile(&effective_cfg, inferred_role.as_deref(), None)
            };
            if res.configured_only {
                write!(stdout, "{configured}")?;
            } else {
                let model = res
                    .model
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| non_empty_env("LOOM_MODEL"));
                let eff = resolve_effective_prompt_profile(
                    &configured,
                    &res.runtime,
                    model.as_deref(),
                    res.prompt.as_deref(),
                    root,
                );
                write!(stdout, "{eff}")?;
            }
            stdout.flush()?;
            Ok(())
        }
        ExpandPromptAction::Expand(exp) => {
            let profile = exp
                .profile
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| non_empty_env("LOOM_PROMPT_PROFILE"))
                .unwrap_or_else(|| {
                    let role = role_invocation(&exp.prompt).map(|(r, _)| r);
                    let effective_cfg = crate::config_resolver::resolve_effective_config(root);
                    resolve_prompt_profile(&effective_cfg, role, None)
                });
            let started = non_empty_env(crate::launch_env::STEP_STARTED_UTC_ENV);
            let timeout = non_empty_env(crate::launch_env::STEP_TIMEOUT_SECS_ENV);
            let deadline = non_empty_env(crate::launch_env::STEP_DEADLINE_UTC_ENV);
            let out = expand_adapter_role_prompt(
                root,
                &exp.prompt,
                &profile,
                started.as_deref(),
                timeout.as_deref(),
                deadline.as_deref(),
            );
            write!(stdout, "{out}")?;
            stdout.flush()?;
            Ok(())
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::step_dispatch::outcome_ledger::{parse_outcome_line, OutcomeClass};
    use crate::step_role::StepRole;
    use serial_test::serial;

    #[test]
    fn effective_profile_routes_frontier_vs_executor_and_protects_sweep() {
        // The checkout ships every minimal contract the `auto` rows rely on.
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let auto = |runtime: &str, model: &str, prompt: &str| {
            resolve_effective_prompt_profile("auto", runtime, Some(model), Some(prompt), root)
        };
        assert_eq!(auto("claude", "claude-opus-4-7", "/loom:builder 1"), "freehand");
        assert_eq!(auto("claude", "claude-sonnet-4-6", "/loom:builder 1"), "minimal");
        assert_eq!(auto("codex", "gpt-6.2-astra", "/loom:judge 5"), "minimal");
        assert_eq!(auto("freehand", "gpt-6.3-astra", "/loom:builder 1"), "freehand");
        assert_eq!(auto("codex", "gpt-6.3-astra", "/loom:judge 5"), "minimal");
        assert_eq!(auto("agy", "gemini-4-neon", "/loom:judge 5"), "minimal");
        assert_eq!(auto("claude", "opus", "/loom:Sweep 42"), "stock");
        assert_eq!(classify_model_tier(Some("gpt-6.3-astra")), "frontier");
        assert_eq!(classify_model_tier(Some("openai/gpt-6.3-astra")), "frontier");
        assert_eq!(classify_model_tier(Some("codex/gpt-6.3-astra")), "frontier");
        assert_eq!(
            classify_model_tier(Some("gpt-6.3-astra")),
            classify_model_tier(Some("gpt-6.2-astra"))
        );
        assert_eq!(
            resolve_effective_prompt_profile(
                "slim-tools",
                "codex",
                Some("gpt-6.2-sol"),
                Some("/loom:builder 1"),
                root
            ),
            "stock"
        );
    }

    /// #17713: `auto` (the default) only changes a launch that has a minimal
    /// contract to run. Each row is a launch that must keep `stock`.
    #[test]
    fn auto_keeps_stock_for_every_launch_without_a_minimal_contract() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("defaults/roles")).unwrap();
        std::fs::create_dir_all(root.join("defaults/roles/minimal")).unwrap();
        std::fs::write(root.join("defaults/roles/driver.md"), "DRIVER").unwrap();
        std::fs::write(root.join("defaults/roles/minimal/builder.md"), "MINIMAL").unwrap();
        for (runtime, model) in [("claude", "opus"), ("claude", "sonnet"), ("codex", "astra")] {
            let keeps_stock = [
                Some("fix the typo"),
                Some(""),
                Some("/loom:driver 1"),
                Some("/loom:site-local 1"),
                Some("/loom:sweep 1"),
                None,
            ];
            for prompt in keeps_stock {
                assert_eq!(
                    resolve_effective_prompt_profile("auto", runtime, Some(model), prompt, root),
                    "stock",
                    "{runtime} {model} {prompt:?}"
                );
            }
            assert_ne!(
                resolve_effective_prompt_profile(
                    "auto",
                    runtime,
                    Some(model),
                    Some("/loom:builder 1"),
                    root
                ),
                "stock"
            );
        }
        // An explicit profile is not second-guessed: only `auto` looks for a contract.
        for requested in ["minimal", "freehand"] {
            assert_ne!(
                resolve_effective_prompt_profile(
                    requested,
                    "claude",
                    Some("opus"),
                    Some("fix the typo"),
                    root
                ),
                "stock"
            );
        }
        assert_eq!(
            resolve_effective_prompt_profile(
                "stock",
                "claude",
                Some("opus"),
                Some("/loom:builder 1"),
                root
            ),
            "stock"
        );
    }

    /// The `expand-prompt resolve` CLI, as the shell adapters call it, with no
    /// profile in the environment or any config tier (#17713).
    #[test]
    #[serial]
    fn expand_prompt_resolve_defaults_to_auto_only_for_a_role_with_a_contract() {
        use clap::Parser;

        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            args: ExpandPromptArgs,
        }

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("defaults/roles/minimal")).unwrap();
        std::fs::write(root.join("defaults/roles/minimal/builder.md"), "MINIMAL").unwrap();
        let _env = crate::env_test_support::EnvGuard::clear(&[
            "LOOM_PROMPT_PROFILE",
            "LOOM_ROLE",
            "LOOM_MODEL",
            crate::config_resolver::PRIVATE_DEFAULTS_ENV,
        ]);
        let run = |args: &[&str]| -> String {
            let parsed = Cli::try_parse_from(
                std::iter::once("expand-prompt")
                    .chain(args.iter().copied())
                    .chain(["--workspace", root.to_str().unwrap()]),
            )
            .unwrap();
            let mut out = Vec::new();
            dispatch_to(parsed.args, root, &mut out).unwrap();
            String::from_utf8(out).unwrap()
        };
        let resolve = |runtime: &str, model: &str, prompt: Option<&str>| {
            let mut args = vec!["resolve", "--runtime", runtime, "--model", model];
            if let Some(prompt) = prompt {
                args.extend(["--prompt", prompt]);
            }
            run(&args)
        };
        assert_eq!(run(&["resolve", "--configured-only"]), "auto");
        assert_eq!(run(&["resolve", "--configured-only", "--prompt", "/loom:driver 1"]), "auto");
        assert_eq!(resolve("claude", "opus", Some("/loom:builder 1")), "freehand");
        assert_eq!(resolve("claude", "sonnet", Some("/loom:builder 1")), "minimal");
        assert_eq!(resolve("codex", "gpt-6.3-astra", Some("/loom:builder 1")), "minimal");
        assert_eq!(resolve("freehand", "", Some("/loom:builder 1")), "freehand");
        for keeps_stock in [
            Some("/loom:driver 1"),
            Some("fix the typo"),
            Some("/loom:sweep 1"),
            None,
        ] {
            assert_eq!(resolve("claude", "opus", keeps_stock), "stock", "{keeps_stock:?}");
        }

        // An explicit `stock` wins from the environment, the global key or the role key.
        {
            let _stock = crate::env_test_support::EnvGuard::set("LOOM_PROMPT_PROFILE", "stock");
            assert_eq!(resolve("claude", "opus", Some("/loom:builder 1")), "stock");
        }
        std::fs::create_dir_all(root.join(".loom")).unwrap();
        std::fs::write(
            root.join(".loom/config.json"),
            serde_json::json!({"runtimes": {"promptProfile": "stock"}}).to_string(),
        )
        .unwrap();
        assert_eq!(run(&["resolve", "--configured-only"]), "stock");
        assert_eq!(resolve("claude", "opus", Some("/loom:builder 1")), "stock");
        std::fs::remove_file(root.join(".loom/config.json")).unwrap();
        std::fs::create_dir_all(root.join(".loom-project")).unwrap();
        std::fs::write(
            root.join(".loom-project/project.json"),
            serde_json::json!({"runtimes": {"rolePromptProfiles": {"builder": "stock"}}})
                .to_string(),
        )
        .unwrap();
        assert_eq!(run(&["resolve", "--configured-only", "--role", "builder"]), "stock");
        assert_eq!(
            run(&[
                "resolve",
                "--configured-only",
                "--prompt",
                "/loom:development-worker 1"
            ]),
            "stock"
        );
        assert_eq!(run(&["resolve", "--configured-only", "--prompt", "/loom:judge 1"]), "auto");
        assert_eq!(resolve("claude", "opus", Some("/loom:development-worker 1")), "stock");
    }

    #[test]
    fn expand_adapter_role_prompt_matches_shell_wrapper_and_budget_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let min_dir = tmp.path().join("defaults/roles/minimal");
        let stock_dir = tmp.path().join("defaults/roles");
        std::fs::create_dir_all(&min_dir).unwrap();
        std::fs::write(min_dir.join("judge.md"), "MIN_JUDGE $ARGUMENTS\n").unwrap();
        std::fs::write(stock_dir.join("judge.md"), "STOCK_JUDGE $ARGUMENTS\n").unwrap();

        let min_out = expand_adapter_role_prompt(
            tmp.path(),
            "/loom:judge 77",
            "minimal",
            Some("2026-12-09T20:00:00Z"),
            Some("1800"),
            Some("2026-12-09T20:30:00Z"),
        );
        assert!(min_out.starts_with(
            "This session was invoked as `/loom:judge 77`, with the argument `77`.\nTime budget: 1800s hard timeout"
        ));
        assert!(min_out.contains("\n\nMIN_JUDGE 77\n\n"));
        assert!(!min_out.contains("loom_read/loom_edit"));

        let slim_out = expand_adapter_role_prompt(
            tmp.path(),
            "/loom:judge 77",
            "slim-tools",
            Some("2026-12-09T20:00:00Z"),
            Some("1800"),
            Some("2026-12-09T20:30:00Z"),
        );
        assert!(slim_out.contains("Time budget: 1800s hard timeout"));
        assert!(slim_out.contains("STOCK_JUDGE 77"));

        let stock_out = expand_adapter_role_prompt(
            tmp.path(),
            "/loom:judge 77",
            "stock",
            Some("2026-12-09T20:00:00Z"),
            Some("1800"),
            Some("2026-12-09T20:30:00Z"),
        );
        assert!(!stock_out.contains("Time budget:"));
        assert!(stock_out.contains("STOCK_JUDGE 77"));

        // `auto` with no contract to swap in is `stock`, header included (#17713).
        std::fs::write(stock_dir.join("driver.md"), "STOCK_DRIVER $ARGUMENTS\n").unwrap();
        let stock_driver = expand_adapter_role_prompt(
            tmp.path(),
            "/loom:driver 7",
            "stock",
            Some("2026-12-09T20:00:00Z"),
            Some("1800"),
            Some("2026-12-09T20:30:00Z"),
        );
        assert_eq!(
            expand_adapter_role_prompt(
                tmp.path(),
                "/loom:driver 7",
                "auto",
                Some("2026-12-09T20:00:00Z"),
                Some("1800"),
                Some("2026-12-09T20:30:00Z"),
            ),
            stock_driver
        );
        assert!(stock_driver.contains("STOCK_DRIVER 7"));

        assert_eq!(
            expand_adapter_role_prompt(
                tmp.path(),
                "/loom:Sweep 77",
                "minimal",
                None,
                Some("1800"),
                None
            ),
            "/loom:Sweep 77"
        );
        assert_eq!(
            expand_adapter_role_prompt(
                tmp.path(),
                "- Fix foo",
                "minimal",
                None,
                Some("1800"),
                None
            ),
            "- Fix foo"
        );
        use clap::Parser;
        #[derive(Parser)]
        struct TestCli {
            #[command(flatten)]
            args: ExpandPromptArgs,
        }
        let parsed = TestCli::try_parse_from([
            "test",
            "resolve",
            "--requested",
            "auto",
            "--runtime",
            "claude",
            "--model",
            "opus",
            "--prompt",
            "- Fix leading hyphen prompt",
        ])
        .expect("leading hyphen prompt parses cleanly");
        match parsed.args.action {
            ExpandPromptAction::Resolve(r) => {
                assert_eq!(r.prompt.as_deref(), Some("- Fix leading hyphen prompt"));
            }
            _ => panic!("expected resolve"),
        }
    }

    #[test]
    fn minimal_step_contracts_carry_valid_outcome_ledger_templates() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root");
        let min_dir = repo_root.join("defaults/roles/minimal");

        let cases: &[(&str, StepRole, &str, &str, OutcomeClass, &str)] = &[
            (
                "builder.md",
                StepRole::Builder,
                "<N>",
                "pr_opened",
                OutcomeClass::Verdict,
                "pr_opened",
            ),
            (
                "judge.md",
                StepRole::Judge,
                "<PR>",
                "approved",
                OutcomeClass::Verdict,
                "approved",
            ),
            ("doctor.md", StepRole::Doctor, "<PR>", "fixed", OutcomeClass::Verdict, "fixed"),
            (
                "curator.md",
                StepRole::Curator,
                "<N>",
                "curated",
                OutcomeClass::Verdict,
                "curated",
            ),
        ];

        for (file, role, target_ph, sample_reason, want_class, want_reason) in cases {
            let text = std::fs::read_to_string(min_dir.join(file)).unwrap();
            assert!(
                text.contains("#14841"),
                "{file} must warn against Bash tool-call echo (#14841)"
            );
            let tpl = text
                .lines()
                .find(|l| l.contains("LOOM_STEP_OUTCOME role="))
                .unwrap_or_else(|| panic!("missing LOOM_STEP_OUTCOME template in {file}"))
                .trim()
                .trim_matches('`');
            // Check template shape and normalization for each listed reason.
            // The ledger accepts free-form reasons for these roles.
            let filled = tpl
                .replace(target_ph, "4242")
                .replace("<verdict|noop|refused|failed>", "verdict");
            let reason_idx = filled.find("reason=").expect("reason= field in template");
            let reason_spec = filled[reason_idx + "reason=".len()..]
                .trim_start_matches('<')
                .trim_end_matches('>');
            for reason in reason_spec.split('|') {
                assert!(!reason.is_empty(), "empty reason token in {file}");
                let concrete = format!("{}reason={reason}", &filled[..reason_idx]);
                let parsed = parse_outcome_line(&concrete, *role, 4242)
                    .unwrap_or_else(|| panic!("failed to parse {concrete:?} from {file}"));
                assert_eq!(parsed.class, *want_class);
                assert_eq!(parsed.reason, reason.replace('-', "_"));
            }
            let concrete = format!("{}reason={sample_reason}", &filled[..reason_idx]);
            let parsed = parse_outcome_line(&concrete, *role, 4242).unwrap();
            assert_eq!(parsed.reason, *want_reason);
        }

        // Regression guards for live production invariants (#17345)
        let curator_text = std::fs::read_to_string(min_dir.join("curator.md")).unwrap();
        assert!(
            curator_text.lines().any(|line| {
                line.contains("Return `noop` / `nothing_to_add` only if")
                    && line.contains("already `loom:curated`, complete, lacks `loom:triage`")
                    && line.contains("and has no unanswered `NEEDS REVISION`")
            }),
            "curator.md must guard the no-op on both triage and pending revisions (#17345)"
        );
        assert!(
            curator_text
                .contains("<!-- loom:estimate lines=<int> files=<int> doctor_risk=<0..1> -->"),
            "curator.md must provide all required estimate fields (#17345)"
        );
        assert!(
            curator_text.lines().any(|line| {
                line.contains("Only after a successful `curation-complete`, close, park, or operator escalation")
                    && line.contains("--remove-label \"loom:curating\" --remove-label \"loom:triage\"")
                    && line.contains("If `curation-complete` fails, keep `loom:triage`")
            }),
            "curator.md must retain triage on failure and remove both labels after success (#17345)"
        );

        let builder_text = std::fs::read_to_string(min_dir.join("builder.md")).unwrap();
        assert!(
            builder_text.split('`').any(|command| {
                command.starts_with("loom-daemon park-record apply --issue <N>")
                    && command.contains("--remove-label loom:building")
                    && command.contains("--remove-label loom:issue")
            }),
            "builder.md must remove both labels within the park command (#13054 / #17345)"
        );
        assert!(
            builder_text.contains("`+loom:operator -loom:building -loom:issue` (`verdict` / `parked`)")
                && builder_text.contains("`+loom:triage -loom:building -loom:issue` (`verdict` / `rescoped`)")
                && builder_text.contains(concat!(
                    r#"close `--reason "not planned"`, and `"#,
                    "gh ",
                    r#"issue edit <N> --remove-label "loom:building" --remove-label "loom:issue"`"#
                )),
            "builder.md must remove both labels on operator escalation, rescope, and close (#17345)"
        );
        assert!(
            builder_text.contains(
                r#"WORKTREE="$(set -o pipefail; ./.loom/scripts/worktree.sh --json <N> --require-ownership | jq -er '.worktreePath | strings | select(length > 0)')" && cd "$WORKTREE""#
            ) && builder_text.contains(
                r#"write evidence to `"$WORKTREE/.no-changes-needed"` (`noop` / `no_changes_needed`)"#
            ),
            "builder.md must enter the returned worktree and record a no-op there (#17345)"
        );

        let judge_text = std::fs::read_to_string(min_dir.join("judge.md")).unwrap();
        assert!(
            judge_text.contains("| tail -n 1")
                && !judge_text.contains("post-verdict.sh <PR> changes-requested <HEAD_SHA> --label"),
            "judge.md must strip pr-worktree.sh stdout prefix lines and avoid invalid post-verdict.sh --label (#17344)"
        );

        // Champion targeted contract (`CHAMPION-STEP`)
        let champ_text = std::fs::read_to_string(min_dir.join("champion.md")).unwrap();
        assert!(
            champ_text.contains("#14841"),
            "champion.md must warn against Bash tool-call echo (#14841)"
        );
        assert!(
            champ_text.contains(
                "issue view <N> --json body --jq .body | loom-daemon park-record parse --json"
            ) && champ_text.contains(concat!(
                "Keep parked [`blocked`] unless it succeeds and the dependency-only park has nonempty `blockers`, ",
                "all verified closed issues or merged PRs. Then `",
                "gh ", "issue edit <N> --remove-label loom:blocked` and evaluate on success."
            )),
            "champion.md must verify that every blocker is closed or merged before unparking (#17345)"
        );
        assert!(
            champ_text.split('`').any(|command| {
                command.starts_with("loom-daemon lease pr release <N> --role champion")
                    && command.contains("--step <champion_merge|champion_promote>")
                    && command.contains("--outcome <outcome>")
            }),
            "champion.md must release the pre-claimed lease for both targeted steps (#17345)"
        );
        assert!(
            champ_text.contains(
                "Promotion candidates carry `loom:curated`, `loom:architect`, `loom:hermit`, or `loom:auditor`."
            ) && champ_text.contains("`--issue <N>`: only open promotion candidate `<N>`")
                && champ_text.contains("+ open promotion candidates")
                && champ_text.contains("`--non-item`: process `loom:epic` as epics"),
            "champion.md must reserve epic processing for non-item mode"
        );
        let champ_tpl = champ_text
            .lines()
            .find(|l| l.contains("CHAMPION-STEP mode=<pr|issue|non-item>"))
            .expect("champion.md must carry CHAMPION-STEP template");
        let out_start = champ_tpl
            .find("outcome=<")
            .expect("outcome=< in champion.md")
            + "outcome=<".len();
        let out_end = champ_tpl[out_start..]
            .find('>')
            .expect("closing > for outcome")
            + out_start;
        for out_tok in champ_tpl[out_start..out_end].split('|') {
            if matches!(out_tok, "done" | "idle") {
                continue; // `--non-item` outcomes handled by step_verdict::champion
            }
            let pr_line = format!("CHAMPION-STEP mode=pr item=99 outcome={out_tok}");
            let iss_line = format!("CHAMPION-STEP mode=issue item=99 outcome={out_tok}");
            let ok_pr = parse_outcome_line(&pr_line, StepRole::ChampionMerge, 99).is_some();
            let ok_iss = parse_outcome_line(&iss_line, StepRole::ChampionPromote, 99).is_some();
            assert!(
                ok_pr || ok_iss,
                "champion.md outcome token {out_tok:?} rejected by both ChampionMerge and ChampionPromote"
            );
        }
        let pr_merge = parse_outcome_line(
            "CHAMPION-STEP mode=pr item=99 outcome=merged",
            StepRole::ChampionMerge,
            99,
        )
        .expect("ChampionMerge line parses");
        assert_eq!(pr_merge.class, OutcomeClass::Verdict);
        assert_eq!(pr_merge.reason, "merged");

        let issue_promo = parse_outcome_line(
            "CHAMPION-STEP mode=issue item=88 outcome=promoted",
            StepRole::ChampionPromote,
            88,
        )
        .expect("ChampionPromote line parses");
        assert_eq!(issue_promo.class, OutcomeClass::Verdict);
        assert_eq!(issue_promo.reason, "promoted");
    }

    /// #17352: three Doctor passes handed back at `$(git rev-parse HEAD)` of the
    /// handback call's own directory — the primary checkout — so the verb
    /// answered `HEAD-MOVED` at a head they had pushed, released `loom:treating`
    /// and left the review-failure labels on. The contract pins the PR worktree,
    /// reads the SHA through it and maps the verb's real exit codes.
    #[test]
    fn minimal_doctor_contract_hands_back_the_pr_worktree_head() {
        use crate::doctor_handback::{self as handback, Outcome};
        use crate::test_git_helpers as git;
        use std::process::Command;

        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root");
        let text =
            std::fs::read_to_string(repo_root.join("defaults/roles/minimal/doctor.md")).unwrap();

        // Worktree path: the pin command takes the helper's last stdout line, and
        // `pipefail` keeps a failed helper's exit status (a bare `| tail` would
        // report `tail`'s 0). A failed helper names the branch's existing worktree.
        let pin = text
            .split('`')
            .find(|span| span.starts_with("WT=\"$("))
            .unwrap_or_else(|| panic!("doctor.md must pin the PR worktree: {text}"));
        assert_eq!(
            pin, "WT=\"$(set -o pipefail; ./.loom/scripts/pr-worktree.sh <PR> | tail -n 1)\"",
            "doctor.md must take the PR worktree path from pr-worktree.sh's last stdout line, \
             failures kept (#17352)"
        );
        assert!(
            repo_root.join("defaults/scripts/pr-worktree.sh").is_file(),
            "doctor.md names a pr-worktree.sh that does not exist"
        );
        for (needle, why) in [
            ("Exit `1`: reuse only the branch holder it names.", "reuse only a named holder"),
            (
                "`git -C \"$WT\" branch --show-current` must equal the PR's `headRefName`, \
                 else stop (`failed` / `handback_failed`)",
                "verify the PR branch before editing",
            ),
            (
                "Tool calls are fresh shells: write the absolute `WT` literally.",
                "carry the absolute path across tool calls",
            ),
            (
                "print `git -C <WT> rev-parse HEAD` (failed: stop, `failed` / `handback_failed`)",
                "print the pushed SHA and stop on failure",
            ),
        ] {
            assert!(text.contains(needle), "doctor.md must {why} (#17352)");
        }

        // SHA: a literal printed from the worktree, never resolved in the handback call.
        let handback_line = text
            .lines()
            .find(|line| line.contains("forge doctor-handback <PR>"))
            .unwrap_or_else(|| panic!("doctor.md must hand back through forge doctor-handback"));
        assert!(
            handback_line.contains("forge doctor-handback <PR> --expected-head-sha <SHA>`"),
            "doctor.md must hand back a literal SHA (#17352): {handback_line}"
        );
        assert!(
            !text.contains("rev-parse HEAD)"),
            "doctor.md must not resolve the handback SHA inside the handback call (#17352)"
        );

        // Run from the primary checkout, the contract's SHA argument still names
        // the PR worktree's HEAD.
        let tmp = tempfile::tempdir().unwrap();
        let primary = tmp.path().join("primary");
        std::fs::create_dir_all(&primary).unwrap();
        git::run(&primary, &["init", "-q", "-b", "main"]);
        git::commit_file(&primary, "README.md", "base\n", "base");
        let pr_wt = tmp.path().join("pr-8");
        git::run(
            &primary,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature/issue-8",
                pr_wt.to_str().unwrap(),
            ],
        );
        let pr_head = git::commit_file(&pr_wt, "fix.txt", "fix\n", "fix");
        let main_head = git::commit_file(&primary, "README.md", "moved on\n", "main moved on");
        assert_ne!(pr_head, main_head, "the fixture must give the two checkouts different HEADs");
        // Independent processes, as separate tool calls: the SHA command with the
        // absolute path written literally, run from the primary checkout.
        let sha_cmd = text
            .split('`')
            .find(|span| span.starts_with("git -C <WT> rev-parse HEAD"))
            .expect("doctor.md names the SHA command")
            .replace("<WT>", &format!("'{}'", pr_wt.display()));
        let out = Command::new("sh")
            .args(["-c", &sha_cmd])
            .current_dir(&primary)
            .output()
            .expect("sh must spawn");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            pr_head,
            "the printed SHA must be the PR worktree's HEAD from any cwd"
        );
        // A path that is not the worktree fails and prints nothing, never the cwd's HEAD.
        let bad = Command::new("sh")
            .args([
                "-c",
                &sha_cmd.replace(pr_wt.to_str().unwrap(), "/nonexistent-wt"),
            ])
            .current_dir(&primary)
            .output()
            .expect("sh must spawn");
        assert!(
            !bad.status.success() && bad.stdout.is_empty(),
            "a wrong worktree path must not fall back to the cwd"
        );
        // Branch check: attached passes, a detached review-only checkout is empty.
        let detached = tmp.path().join("pr-8-detached");
        git::run(
            &primary,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                detached.to_str().unwrap(),
                &pr_head,
            ],
        );
        let branch_of = |wt: &Path| {
            let out = Command::new("git")
                .args(["-C", wt.to_str().unwrap(), "branch", "--show-current"])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        assert_eq!(branch_of(&pr_wt), "feature/issue-8");
        assert_eq!(branch_of(&detached), "", "a detached worktree must fail the branch check");

        // Exit mapping, read from the contract and applied to every exit the verb
        // can render: `0`/`10` are the success path, `12` reports `head_moved`,
        // and `else` stays the catch-all after them.
        let table = handback_line
            .strip_suffix(").")
            .and_then(|rest| rest.rfind("(`"))
            .map(|at| &handback_line[at + 1..handback_line.len() - 2])
            .unwrap_or_else(|| panic!("doctor.md must map the handback exits: {handback_line}"));
        // One rule is `` `0`/`10` -> `verdict` / `fixed` ``; the last starts with
        // `else` and has no arrow.
        fn rule(text: &str) -> Option<(&str, &str)> {
            text.split_once(" -> ")
                .or_else(|| text.strip_prefix("else ").map(|outcome| ("else", outcome)))
        }
        let prescribed = |exit: i32| {
            table
                .split("; ")
                .filter_map(rule)
                .find(|&(exits, _)| {
                    exits == "else"
                        || exits
                            .split('/')
                            .any(|code| code.trim_matches('`') == exit.to_string())
                })
                .map(|(_, outcome)| outcome.to_string())
                .unwrap_or_else(|| panic!("no rule maps handback exit {exit}: {table}"))
        };
        let cases = [
            (Outcome::HandedBack, "verdict", "fixed"),
            (Outcome::HeldReview, "verdict", "fixed"),
            (Outcome::NoHeldReview, "verdict", "fixed"),
            (Outcome::AlreadyAdvanced(Vec::new()), "verdict", "fixed"),
            (Outcome::HeadMoved(String::new()), "failed", "head_moved"),
            (Outcome::ClaimLost, "failed", "handback_failed"),
            (Outcome::Raced(Vec::new()), "failed", "handback_failed"),
            (Outcome::Failed(String::new()), "failed", "handback_failed"),
        ];
        for (outcome, want_class, want_reason) in cases {
            let exit = outcome.render().1;
            assert_eq!(
                prescribed(exit),
                format!("`{want_class}` / `{want_reason}`"),
                "handback exit {exit} ({outcome:?})"
            );
            let line = format!(
                "LOOM_STEP_OUTCOME role=doctor target=4242 class={want_class} reason={want_reason}"
            );
            assert!(
                parse_outcome_line(&line, StepRole::Doctor, 4242).is_some(),
                "{line} must parse"
            );
        }
        assert_eq!(
            (
                Outcome::HandedBack.render().1,
                Outcome::AlreadyAdvanced(Vec::new()).render().1,
                Outcome::HeadMoved(String::new()).render().1,
                handback::EXIT_ALREADY_ADVANCED,
                handback::EXIT_HEAD_MOVED,
            ),
            (0, 10, 12, 10, 12),
            "the contract names the verb's real exit codes"
        );

        // The PR lease is released after the handback, on every path, before the
        // outcome line.
        let handback_at = text.find("forge doctor-handback <PR>").unwrap();
        let release_at = text
            .find("loom-daemon lease pr release <PR> --role doctor")
            .unwrap();
        let outcome_at = text.find("LOOM_STEP_OUTCOME role=doctor").unwrap();
        assert!(
            handback_at < release_at && release_at < outcome_at,
            "doctor.md must release the PR lease before reporting the outcome (#17352)"
        );
        assert!(
            text.contains("Release PR lease on every path before the outcome line"),
            "doctor.md must release the PR lease on every handback path (#17352)"
        );

        // The fully expanded prompt, invocation and time-budget headers included,
        // for a five-digit target and both timestamps.
        let expanded = expand_adapter_role_prompt(
            repo_root,
            "/loom:doctor 17346",
            "minimal",
            Some("2026-12-10T10:00:00Z"),
            Some("1800"),
            Some("2026-12-10T10:30:00Z"),
        );
        assert!(
            expanded.starts_with(concat!(
                "This session was invoked as `/loom:doctor 17346`, with the argument `17346`.\n",
                "Time budget: 1800s hard timeout (started 2026-12-10T10:00:00Z, ",
                "deadline 2026-12-10T10:30:00Z)."
            )),
            "the measured prompt must be the fully expanded one, headers included"
        );
        assert!(
            expanded.len() < 3_500,
            "the expanded minimal Doctor prompt is {} bytes; the budget, headers included, \
             is 3,500 (#17352)",
            expanded.len()
        );
    }
}
