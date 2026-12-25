//! Expand Loom's role invocation without relying on a Claude slash-command parser.
use super::LaunchError;
use std::path::{Path, PathBuf};

pub fn role_invocation(prompt: &str) -> Option<(&str, &str)> {
    let rest = prompt.strip_prefix("/loom:")?;
    let (role, arguments) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    Some((role, arguments.trim()))
}

/// Conservative ceiling on the fully expanded prompt (issue #8506, fix step
/// 2). This is **not** a reflection of Linux's `MAX_ARG_STRLEN` (128 KiB) —
/// that limit only ever applied because the prompt used to ride on `argv`.
/// Now that both native harnesses read it off `stdin` (`harness::command`),
/// there is no OS-level argument-length ceiling left to respect, and a
/// synthetic 300 KiB `CLAUDE.md` is expected to launch successfully (see the
/// issue's acceptance criteria). This is a belt-and-suspenders sanity bound
/// against a genuinely pathological expansion (a corrupted or runaway
/// `CLAUDE.md`/`AGENTS.md`) that could otherwise buffer an unbounded amount
/// of memory before `exec`, reported as a clear, classified failure instead
/// of a downstream OOM or a cryptic harness error.
pub const MAX_PROMPT_BYTES: usize = 8 * 1024 * 1024;

/// One contribution to the expanded prompt, tracked so a size failure can
/// name the specific source that pushed the total over the limit (issue
/// #8506 fix step 2) instead of just reporting an opaque total.
struct Contribution {
    label: &'static str,
    path: Option<PathBuf>,
    bytes: usize,
}

#[cfg(test)]
pub fn expand(root: &Path, prompt: &str) -> Result<String, LaunchError> {
    let profile = std::env::var("LOOM_PROMPT_PROFILE").ok();
    expand_with_profile(root, prompt, profile.as_deref())
}

/// Format a truthful 1-line wall-clock time-budget header when `timeout_secs`
/// is a positive integer (#17334).
#[must_use]
pub fn format_time_budget_header(
    started_utc: Option<&str>,
    timeout_secs: Option<&str>,
    deadline_utc: Option<&str>,
) -> Option<String> {
    let secs: u64 = timeout_secs?.trim().parse().ok()?;
    if secs == 0 {
        return None;
    }
    match (
        started_utc.map(str::trim).filter(|s| !s.is_empty()),
        deadline_utc.map(str::trim).filter(|s| !s.is_empty()),
    ) {
        (Some(started), Some(deadline)) => Some(format!(
            "Time budget: {secs}s hard timeout (started {started}, deadline {deadline}). Pace exploration and verification to finish cleanly before the deadline."
        )),
        (_, Some(deadline)) => Some(format!(
            "Time budget: {secs}s hard timeout (deadline {deadline}). Pace exploration and verification to finish cleanly before the deadline."
        )),
        _ => Some(format!(
            "Time budget: {secs}s hard timeout. Pace exploration and verification to finish cleanly before the deadline."
        )),
    }
}

/// The profile an unset `LOOM_PROMPT_PROFILE` and config resolve to (#17713).
/// It only changes a launch that has a minimal contract to run; see
/// [`has_minimal_contract`] for where `auto` applies.
pub const DEFAULT_PROMPT_PROFILE: &str = "auto";

/// Resolve the requested prompt profile (`"stock"`, `"minimal"`, `"freehand"`, or `"auto"`)
/// with precedence: `env_override` (`LOOM_PROMPT_PROFILE`) > `runtimes.rolePromptProfiles.<role>`
/// > `runtimes.promptProfile` > [`DEFAULT_PROMPT_PROFILE`] (issues #17331, #17713).
#[must_use]
pub fn resolve_prompt_profile(
    config: &serde_json::Value,
    raw_role: Option<&str>,
    env_override: Option<&str>,
) -> String {
    configured_prompt_profile(config, raw_role, env_override)
        .unwrap_or_else(|| DEFAULT_PROMPT_PROFILE.to_string())
}

/// The profile the environment or config names, or `None` when neither does.
/// A caller that hands a profile to another component forwards only these:
/// the default is applied where the launch is, by whoever holds its prompt.
#[must_use]
pub fn configured_prompt_profile(
    config: &serde_json::Value,
    raw_role: Option<&str>,
    env_override: Option<&str>,
) -> Option<String> {
    if let Some(env_val) = env_override.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(normalize_profile_token(env_val));
    }
    let canonical = raw_role.and_then(crate::runtime_admission::canonical_role);
    if let Some(role) = canonical {
        if let Some(role_val) = config
            .get("runtimes")
            .and_then(|r| r.get("rolePromptProfiles"))
            .and_then(|rp| rp.get(role))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(normalize_profile_token(role_val));
        }
    }
    config
        .get("runtimes")
        .and_then(|r| r.get("promptProfile"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(normalize_profile_token)
}

/// The `LOOM_PROMPT_PROFILE` a launch is handed on its way to a shell adapter
/// (#17713): what the host configured, if it is not `stock`. The built-in
/// default is not forwarded, so the adapter that holds the prompt applies it.
#[must_use]
pub fn forwarded_prompt_profile(
    config: &serde_json::Value,
    raw_role: Option<&str>,
) -> Option<String> {
    configured_prompt_profile(config, raw_role, None).filter(|profile| profile != "stock")
}

/// Where a role's minimal contract is looked up, most specific first. Every
/// profile consumer shares this list so they agree on whether a role has one.
#[must_use]
pub fn minimal_role_candidates(root: &Path, file: &str) -> [PathBuf; 6] {
    [
        root.join(".loom-project/roles/minimal").join(file),
        root.join(".loom-project/roles-minimal").join(file),
        root.join(".loom/roles/minimal").join(file),
        root.join(".loom/roles-minimal").join(file),
        root.join("defaults/roles/minimal").join(file),
        root.join("defaults/roles-minimal").join(file),
    ]
}

/// Whether `prompt` is a `/loom:<role>` launch whose role has a minimal
/// contract to run (#17713). `auto` is the default profile on evidence about
/// short role prompts, so it applies only here: no prompt, a free-form prompt,
/// `/loom:sweep*` and a role without a contract all keep `stock`.
#[must_use]
pub fn has_minimal_contract(root: &Path, prompt: Option<&str>) -> bool {
    let Some((role, _)) = prompt.and_then(role_invocation) else {
        return false;
    };
    let canonical = crate::runtime_admission::canonical_role(role)
        .map(str::to_string)
        .unwrap_or_else(|| role.trim().to_ascii_lowercase().replace('_', "-"));
    canonical != "sweep-lifecycle"
        && !canonical.starts_with("sweep")
        && minimal_role_candidates(root, &format!("{canonical}.md"))
            .into_iter()
            .any(|path| path.is_file())
}

fn is_known_profile_token(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().replace('_', "-").as_str(),
        "stock" | "default" | "slim-tools" | "slim-tools-only" | "minimal" | "freehand" | "auto"
    )
}

fn normalize_profile_token(raw: &str) -> String {
    match raw.to_ascii_lowercase().replace('_', "-").as_str() {
        "slim-tools" | "slim-tools-only" => "slim-tools".to_string(),
        "minimal" => "minimal".to_string(),
        "freehand" => "freehand".to_string(),
        "auto" => "auto".to_string(),
        _ => "stock".to_string(),
    }
}

/// Validate `runtimes.promptProfile` and `runtimes.rolePromptProfiles` in
/// `.loom/config.json` so `loom-daemon validate` catches unknown role keys or
/// misspelled profile names up front (#17334).
#[must_use]
pub fn check_prompt_profiles_config(config: &serde_json::Value) -> Vec<String> {
    let mut errors = Vec::new();
    let Some(runtimes) = config.get("runtimes") else {
        return errors;
    };
    if let Some(global) = runtimes.get("promptProfile") {
        match global.as_str() {
            Some(s) if is_known_profile_token(s) => {}
            Some(s) => errors.push(format!(
                "runtimes.promptProfile: unknown profile {s:?} (expected one of: stock, slim-tools, minimal, freehand, auto)"
            )),
            None => errors.push("runtimes.promptProfile: expected a string".to_string()),
        }
    }
    if let Some(per_role) = runtimes.get("rolePromptProfiles") {
        match per_role.as_object() {
            Some(map) => {
                for (role_key, val) in map {
                    if crate::runtime_admission::canonical_role(role_key).is_none() {
                        errors.push(format!(
                            "runtimes.rolePromptProfiles.{role_key}: unknown role {role_key:?}"
                        ));
                    }
                    match val.as_str() {
                        Some(s) if is_known_profile_token(s) => {}
                        Some(s) => errors.push(format!(
                            "runtimes.rolePromptProfiles.{role_key}: unknown profile {s:?} (expected one of: stock, slim-tools, minimal, freehand, auto)"
                        )),
                        None => errors.push(format!(
                            "runtimes.rolePromptProfiles.{role_key}: expected a string"
                        )),
                    }
                }
            }
            None => errors.push("runtimes.rolePromptProfiles: expected an object".to_string()),
        }
    }
    errors
}

pub fn expand_with_profile(
    root: &Path,
    prompt: &str,
    profile: Option<&str>,
) -> Result<String, LaunchError> {
    let started = std::env::var(crate::launch_env::STEP_STARTED_UTC_ENV).ok();
    let timeout = std::env::var(crate::launch_env::STEP_TIMEOUT_SECS_ENV).ok();
    let deadline = std::env::var(crate::launch_env::STEP_DEADLINE_UTC_ENV).ok();
    expand_with_profile_and_budget(
        root,
        prompt,
        profile,
        started.as_deref(),
        timeout.as_deref(),
        deadline.as_deref(),
    )
}

pub fn expand_with_profile_and_budget(
    root: &Path,
    prompt: &str,
    profile: Option<&str>,
    started_utc: Option<&str>,
    timeout_secs: Option<&str>,
    deadline_utc: Option<&str>,
) -> Result<String, LaunchError> {
    let Some((role, arguments)) = role_invocation(prompt) else {
        return enforce_size_limit(
            prompt.to_string(),
            &[Contribution {
                label: "prompt",
                path: None,
                bytes: prompt.len(),
            }],
        );
    };
    let canonical = crate::runtime_admission::canonical_role(role)
        .ok_or_else(|| LaunchError::config("unknown Loom role in prompt"))?;
    let normalized_profile = profile.map(normalize_profile_token);
    let minimal_mode = canonical != "sweep-lifecycle"
        && !role.starts_with("sweep")
        && matches!(normalized_profile.as_deref(), Some("minimal" | "freehand" | "auto"));
    let file = format!("{canonical}.md");
    let minimal_candidate = minimal_mode
        .then(|| {
            minimal_role_candidates(root, &file)
                .into_iter()
                .find(|p| p.is_file())
        })
        .flatten();
    // `auto` only swaps in a contract the role has. Without one it is `stock`,
    // time-budget header included (#17713).
    let auto_without_contract =
        normalized_profile.as_deref() == Some("auto") && minimal_candidate.is_none();
    let normalized_profile = if auto_without_contract {
        Some("stock".to_string())
    } else {
        normalized_profile
    };
    let (path, role_text) = if canonical == "sweep-lifecycle" {
        (
            std::path::PathBuf::from("bundled native-sweep.md"),
            include_str!("../../../defaults/docs/native-sweep.md").to_string(),
        )
    } else {
        let path = minimal_candidate.unwrap_or_else(|| {
            crate::runtime_admission::role_file_candidates(root, &file)
                .into_iter()
                .find(|path| path.is_file())
                .unwrap_or_else(|| root.join("defaults/roles").join(file))
        });
        let text = std::fs::read_to_string(&path).map_err(|e| {
            LaunchError::config(format!("cannot read role instructions {}: {e}", path.display()))
        })?;
        (path, text)
    };
    let role_text = role_text.replace("$ARGUMENTS", arguments);
    let mut contributions = vec![Contribution {
        label: "role instructions",
        path: Some(path.clone()),
        bytes: role_text.len(),
    }];
    let invocation = invocation_statement(role, arguments);
    let budget_line = if normalized_profile.as_deref().is_some_and(|p| p != "stock") {
        format_time_budget_header(started_utc, timeout_secs, deadline_utc)
    } else {
        None
    };
    let mut expanded = if let Some(budget) = budget_line {
        format!(
            "{invocation}\n{budget}\n\nLoom role instructions (source: {}), expanded for that invocation:\n{role_text}",
            path.display()
        )
    } else {
        format!(
            "{invocation}\n\nLoom role instructions (source: {}), expanded for that invocation:\n{role_text}",
            path.display()
        )
    };
    // Both harnesses discover repository rules, and explicit inclusion covers
    // launches from worktrees whose primary checkout owns the installed role files.
    // Deduplicate identical/symlinked AGENTS.md + CLAUDE.md in all profiles (#17331).
    // Differing guides are both injected: a short `AGENTS.md` pointer must not
    // displace the `CLAUDE.md` operating guide it points at.
    let mut seen_repo_canon: Vec<PathBuf> = Vec::new();
    let mut seen_repo_texts: Vec<String> = Vec::new();
    for file in ["AGENTS.md", "CLAUDE.md"] {
        let path = root.join(file);
        if path.is_file() {
            if let Ok(canon) = std::fs::canonicalize(&path) {
                if seen_repo_canon.contains(&canon) {
                    continue;
                }
                seen_repo_canon.push(canon);
            }
            let text = std::fs::read_to_string(&path)
                .map_err(|e| LaunchError::config(format!("cannot read {}: {e}", path.display())))?;
            if seen_repo_texts.iter().any(|prev| prev == &text) {
                continue;
            }
            contributions.push(Contribution {
                label: file,
                path: Some(path.clone()),
                bytes: text.len(),
            });
            expanded
                .push_str(&format!("\n\nRepository instructions ({}):\n{text}", path.display()));
            seen_repo_texts.push(text);
        }
    }
    expanded.push_str("\n\nNative runtime: use loom_read/loom_edit/loom_write/loom_bash and Loom's CLI helpers. Do not invoke model workers or unavailable MCP/Task tools. Execute this role in the current session. Guard denials are failures, not approval prompts.\n");
    expanded.push_str(&format!("\n{invocation}\n"));
    enforce_size_limit(expanded, &contributions)
}

fn invocation_statement(role: &str, arguments: &str) -> String {
    if arguments.is_empty() {
        format!("This session was invoked as `/loom:{role}`, with no argument.")
    } else {
        format!("This session was invoked as `/loom:{role} {arguments}`, with the argument `{arguments}`.")
    }
}

/// Fail closed with a classified, actionable error — naming the total size,
/// the limit, and the single largest contributing source — rather than let
/// an oversized prompt reach `exec` and surface as a bare OS error (issue
/// #8506 fix step 2). The returned error's exit code is `126`, matching what
/// `worker_spawn::exec` itself reports for a genuine launch failure, so a
/// caller cannot tell this pre-exec check apart from the OS-level failure it
/// is standing in for.
fn enforce_size_limit(
    expanded: String,
    contributions: &[Contribution],
) -> Result<String, LaunchError> {
    let total = expanded.len();
    if total <= MAX_PROMPT_BYTES {
        return Ok(expanded);
    }
    let offender = contributions
        .iter()
        .max_by_key(|c| c.bytes)
        .map(|c| match &c.path {
            Some(path) => format!("{} ({}, {} bytes)", c.label, path.display(), c.bytes),
            None => format!("{} ({} bytes)", c.label, c.bytes),
        })
        .unwrap_or_else(|| "unknown source".to_string());
    Err(LaunchError::launch_failure(format!(
        "expanded prompt is {total} bytes, exceeding the {MAX_PROMPT_BYTES}-byte limit; largest contributor: {offender}"
    )))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn role_invocation_parses_role_and_arguments() {
        assert_eq!(
            role_invocation("/loom:builder do the thing"),
            Some(("builder", "do the thing"))
        );
        assert_eq!(role_invocation("/loom:builder"), Some(("builder", "")));
        assert_eq!(role_invocation("plain text prompt"), None);
    }

    #[test]
    fn native_prompt_prefers_project_role_with_or_without_a_managed_copy() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        let expand_builder = || expand(root, "/loom:builder 42").unwrap();
        for (dir, text) in [
            ("defaults/roles", "defaults"),
            (".loom/roles", "managed"),
            (".loom-project/roles", "project"),
        ] {
            let dir = root.join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("builder.md");
            std::fs::write(&path, format!("{text} prompt $ARGUMENTS")).unwrap();
            assert!(expand_builder().contains(&format!("\n{text} prompt 42\n")));
        }
        std::fs::remove_file(root.join(".loom/roles/builder.md")).unwrap();
        assert!(expand_builder().contains("\nproject prompt 42\n"));
    }

    fn first_and_last_line(expanded: &str) -> (&str, &str) {
        (expanded.lines().next().unwrap(), expanded.lines().next_back().unwrap())
    }

    fn repo_with_role_instructions(role: &str) -> tempfile::TempDir {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        std::fs::create_dir_all(root.join("defaults/roles")).unwrap();
        std::fs::write(root.join("defaults/roles").join(format!("{role}.md")), "ROLE $ARGUMENTS")
            .unwrap();
        std::fs::write(root.join("AGENTS.md"), "AGENTS").unwrap();
        std::fs::write(root.join("CLAUDE.md"), "CLAUDE").unwrap();
        repo
    }

    #[test]
    fn a_targeted_invocation_is_stated_in_the_first_and_last_line() {
        let repo = repo_with_role_instructions("builder");
        let expanded = expand(repo.path(), "/loom:builder 42").unwrap();
        let (first, last) = first_and_last_line(&expanded);
        assert!(first.contains("`/loom:builder 42`"), "{first}");
        assert!(first.contains("`42`"), "{first}");
        assert_eq!(first, last);
        assert!(expanded.contains("):\nAGENTS\n"));
        assert!(expanded.contains("):\nCLAUDE\n"));
        assert!(expanded.contains("\nROLE 42\n"));
    }

    #[test]
    fn an_unnumbered_invocation_says_so_at_both_ends() {
        let repo = repo_with_role_instructions("champion");
        let expanded = expand(repo.path(), "/loom:champion").unwrap();
        let (first, last) = first_and_last_line(&expanded);
        assert!(first.contains("`/loom:champion`"), "{first}");
        assert!(first.contains("no argument"), "{first}");
        assert_eq!(first, last);
        assert!(expanded.contains("\nROLE \n"));
    }

    #[test]
    fn a_flagged_invocation_keeps_its_flags_at_both_ends() {
        let repo = repo_with_role_instructions("champion");
        let expanded = expand(repo.path(), "/loom:champion --pr 7").unwrap();
        let (first, last) = first_and_last_line(&expanded);
        assert!(first.contains("`/loom:champion --pr 7`"), "{first}");
        assert!(first.contains("`--pr 7`"), "{first}");
        assert_eq!(first, last);
        assert!(expanded.contains("\nROLE --pr 7\n"));
    }

    #[test]
    fn a_free_form_prompt_states_no_invocation() {
        let repo = tempfile::tempdir().unwrap();
        assert_eq!(expand(repo.path(), "plain text prompt").unwrap(), "plain text prompt");
    }

    #[test]
    fn the_checked_in_builder_prompt_opens_and_closes_on_its_invocation() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let expanded = expand(root, "/loom:builder 42").unwrap();
        let (first, last) = first_and_last_line(&expanded);
        assert!(first.contains("`/loom:builder 42`"), "{first}");
        assert_eq!(first, last);
        assert!(expanded.contains("Native runtime: use loom_read"));
    }

    #[test]
    fn a_free_form_prompt_under_the_limit_passes_through_unchanged() {
        assert_eq!(
            enforce_size_limit(
                "hello".to_string(),
                &[Contribution {
                    label: "prompt",
                    path: None,
                    bytes: 5
                }]
            )
            .unwrap(),
            "hello"
        );
    }

    #[test]
    fn a_prompt_over_the_limit_is_a_classified_launch_failure_naming_the_offender() {
        let big = "x".repeat(MAX_PROMPT_BYTES + 1);
        let err = enforce_size_limit(
            big.clone(),
            &[
                Contribution {
                    label: "role instructions",
                    path: Some(PathBuf::from("/r/role.md")),
                    bytes: 10,
                },
                Contribution {
                    label: "CLAUDE.md",
                    path: Some(PathBuf::from("/r/CLAUDE.md")),
                    bytes: big.len(),
                },
            ],
        )
        .unwrap_err();
        assert_eq!(err.code, 126);
        assert!(err.message.contains(&(big.len()).to_string()), "{}", err.message);
        assert!(err.message.contains(&MAX_PROMPT_BYTES.to_string()), "{}", err.message);
        assert!(err.message.contains("CLAUDE.md"), "{}", err.message);
        assert!(err.message.contains("/r/CLAUDE.md"), "{}", err.message);
    }

    #[test]
    fn a_prompt_exactly_at_the_limit_is_not_a_failure() {
        let at_limit = "x".repeat(MAX_PROMPT_BYTES);
        assert!(enforce_size_limit(
            at_limit,
            &[Contribution {
                label: "prompt",
                path: None,
                bytes: MAX_PROMPT_BYTES
            }]
        )
        .is_ok());
    }

    #[test]
    fn minimal_profile_prefers_roles_minimal_and_falls_back_cleanly() {
        let repo = repo_with_role_instructions("builder");
        let root = repo.path();
        std::fs::create_dir_all(root.join("defaults/roles/minimal")).unwrap();
        std::fs::write(root.join("defaults/roles/minimal/builder.md"), "MINIMAL $ARGUMENTS")
            .unwrap();
        for prof in ["minimal", "freehand", "auto"] {
            let min_expanded = expand_with_profile(root, "/loom:builder 77", Some(prof)).unwrap();
            assert!(min_expanded.contains("\nMINIMAL 77\n"), "{min_expanded}");
            // Differing repo guides are both injected; minimal never omits repo rules.
            assert!(min_expanded.contains("):\nAGENTS\n"), "{min_expanded}");
            assert!(min_expanded.contains("):\nCLAUDE\n"), "{min_expanded}");
        }
        let stock_expanded = expand_with_profile(root, "/loom:builder 77", Some("stock")).unwrap();
        assert!(stock_expanded.contains("\nROLE 77\n"), "{stock_expanded}");
        assert!(stock_expanded.contains("):\nAGENTS\n"), "{stock_expanded}");
        assert!(stock_expanded.contains("):\nCLAUDE\n"), "{stock_expanded}");
    }

    #[test]
    fn identical_agents_and_claude_md_are_not_double_injected_in_stock() {
        let repo = repo_with_role_instructions("judge");
        let root = repo.path();
        std::fs::write(root.join("AGENTS.md"), "SAME_GUIDE").unwrap();
        std::fs::write(root.join("CLAUDE.md"), "SAME_GUIDE").unwrap();
        let expanded = expand_with_profile(root, "/loom:judge 12", Some("stock")).unwrap();
        assert_eq!(expanded.matches("SAME_GUIDE").count(), 1, "{expanded}");
    }

    #[test]
    fn resolve_prompt_profile_honors_env_then_role_then_global_config() {
        let cfg = serde_json::json!({
            "runtimes": {
                "promptProfile": "minimal",
                "rolePromptProfiles": {
                    "champion": "auto",
                    "judge": "freehand"
                }
            }
        });
        assert_eq!(resolve_prompt_profile(&cfg, Some("builder"), None), "minimal");
        assert_eq!(resolve_prompt_profile(&cfg, Some("champion"), None), "auto");
        assert_eq!(resolve_prompt_profile(&cfg, Some("code-review-specialist"), None), "freehand");
        assert_eq!(resolve_prompt_profile(&cfg, Some("champion"), Some("stock")), "stock");
        assert_eq!(resolve_prompt_profile(&serde_json::json!({}), Some("builder"), None), "auto");
        assert_eq!(resolve_prompt_profile(&serde_json::json!({}), None, None), "auto");
        assert_eq!(
            resolve_prompt_profile(
                &serde_json::json!({"runtimes": {"promptProfile": "stock"}}),
                Some("builder"),
                None
            ),
            "stock"
        );
        assert_eq!(
            resolve_prompt_profile(
                &serde_json::json!({"runtimes": {"rolePromptProfiles": {"builder": "stock"}}}),
                Some("development-worker"),
                None
            ),
            "stock"
        );
        // The default is not a configured value: nothing is handed to an adapter.
        assert_eq!(configured_prompt_profile(&serde_json::json!({}), Some("builder"), None), None);
        assert_eq!(configured_prompt_profile(&serde_json::json!({}), None, None), None);
        assert_eq!(
            configured_prompt_profile(
                &serde_json::json!({"runtimes": {"promptProfile": " "}}),
                None,
                None
            ),
            None
        );
        assert_eq!(forwarded_prompt_profile(&serde_json::json!({}), Some("builder")), None);
        assert_eq!(
            forwarded_prompt_profile(
                &serde_json::json!({"runtimes": {"promptProfile": "stock"}}),
                Some("builder")
            ),
            None
        );
        assert_eq!(
            forwarded_prompt_profile(
                &serde_json::json!({"runtimes": {"promptProfile": "auto"}}),
                None
            )
            .as_deref(),
            Some("auto")
        );
        assert_eq!(
            forwarded_prompt_profile(
                &serde_json::json!({"runtimes": {"rolePromptProfiles": {"judge": "minimal"}}}),
                Some("code-review-specialist")
            )
            .as_deref(),
            Some("minimal")
        );
        assert_eq!(
            configured_prompt_profile(&cfg, Some("champion"), None).as_deref(),
            Some("auto")
        );
        assert_eq!(
            configured_prompt_profile(&cfg, Some("builder"), Some(" Stock ")).as_deref(),
            Some("stock")
        );
    }

    #[test]
    fn has_minimal_contract_requires_a_role_launch_with_a_contract() {
        let repo = repo_with_role_instructions("builder");
        let root = repo.path();
        assert!(!has_minimal_contract(root, Some("/loom:builder 42")));
        std::fs::create_dir_all(root.join("defaults/roles/minimal")).unwrap();
        std::fs::write(root.join("defaults/roles/minimal/builder.md"), "MINIMAL $ARGUMENTS")
            .unwrap();
        for qualifies in [
            "/loom:builder 42",
            "/loom:builder",
            "/loom:development-worker 7",
        ] {
            assert!(has_minimal_contract(root, Some(qualifies)), "{qualifies}");
        }
        for keeps_stock in [
            "fix the typo",
            "/loom:driver 42",
            "/loom:judge 42",
            "/loom:site-local 42",
            "/loom:sweep 42",
            "/loom:Sweep 42",
            "/loom:loom 42",
        ] {
            assert!(!has_minimal_contract(root, Some(keeps_stock)), "{keeps_stock}");
        }
        assert!(!has_minimal_contract(root, None));
        assert!(!has_minimal_contract(root, Some("")));
        // A repository may ship its own contract for a role of its own.
        std::fs::write(root.join("defaults/roles/minimal/site-local.md"), "MINIMAL $ARGUMENTS")
            .unwrap();
        assert!(has_minimal_contract(root, Some("/loom:site-local 42")));
        std::fs::remove_file(root.join("defaults/roles/minimal/builder.md")).unwrap();
        assert!(!has_minimal_contract(root, Some("/loom:builder 42")));
        std::fs::create_dir_all(root.join(".loom/roles/minimal")).unwrap();
        std::fs::write(root.join(".loom/roles/minimal/builder.md"), "MINIMAL $ARGUMENTS").unwrap();
        assert!(has_minimal_contract(root, Some("/loom:builder 42")));
    }

    #[test]
    fn auto_without_a_minimal_contract_is_stock_byte_for_byte() {
        let repo = repo_with_role_instructions("driver");
        let root = repo.path();
        let expand = |profile: &str| {
            expand_with_profile_and_budget(
                root,
                "/loom:driver 5",
                Some(profile),
                Some("2026-12-09T18:00:00Z"),
                Some("1800"),
                Some("2026-12-09T18:30:00Z"),
            )
            .unwrap()
        };
        let stock = expand("stock");
        assert!(stock.contains("\nROLE 5\n"), "{stock}");
        assert!(!stock.contains("Time budget:"), "{stock}");
        assert_eq!(expand("auto"), stock);
        std::fs::create_dir_all(root.join("defaults/roles/minimal")).unwrap();
        std::fs::write(root.join("defaults/roles/minimal/driver.md"), "MINIMAL $ARGUMENTS")
            .unwrap();
        let auto = expand("auto");
        assert!(auto.contains("\nMINIMAL 5\n"), "{auto}");
        assert!(auto.contains("Time budget: 1800s hard timeout"), "{auto}");
        assert_eq!(expand("stock"), stock);
    }

    #[test]
    fn non_stock_profiles_surface_truthful_time_budget_header_while_stock_stays_unchanged() {
        let repo = repo_with_role_instructions("judge");
        let root = repo.path();
        let with_budget = expand_with_profile_and_budget(
            root,
            "/loom:judge 88",
            Some("minimal"),
            Some("2026-12-09T18:00:00Z"),
            Some("1800"),
            Some("2026-12-09T18:30:00Z"),
        )
        .unwrap();
        assert!(
            with_budget.contains(
                "Time budget: 1800s hard timeout (started 2026-12-09T18:00:00Z, deadline 2026-12-09T18:30:00Z)."
            ),
            "{with_budget}"
        );
        let slim = expand_with_profile_and_budget(
            root,
            "/loom:judge 88",
            Some("slim-tools"),
            Some("2026-12-09T18:00:00Z"),
            Some("1800"),
            Some("2026-12-09T18:30:00Z"),
        )
        .unwrap();
        assert!(slim.contains("Time budget: 1800s hard timeout"), "{slim}");
        let stock = expand_with_profile_and_budget(
            root,
            "/loom:judge 88",
            Some("stock"),
            Some("2026-12-09T18:00:00Z"),
            Some("1800"),
            Some("2026-12-09T18:30:00Z"),
        )
        .unwrap();
        assert!(!stock.contains("Time budget:"), "{stock}");
    }

    #[test]
    fn check_prompt_profiles_config_rejects_unknown_roles_and_profiles() {
        let valid = serde_json::json!({
            "runtimes": {
                "promptProfile": "slim-tools",
                "rolePromptProfiles": {
                    "curator": "minimal",
                    "champion": "auto",
                    "code-review-specialist": "freehand"
                }
            }
        });
        assert!(check_prompt_profiles_config(&valid).is_empty());

        let invalid = serde_json::json!({
            "runtimes": {
                "promptProfile": "minmal",
                "rolePromptProfiles": {
                    "not-a-role": "auto",
                    "judge": "bogus"
                }
            }
        });
        let errs = check_prompt_profiles_config(&invalid);
        assert_eq!(errs.len(), 3, "{errs:?}");
    }
}
