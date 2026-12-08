//! Antigravity (`agy`) session-PID and conversation-scoped sweep-ID helpers.
//!
//! Inside Antigravity CLI (`agy`), `run_command` executes each command in a
//! short-lived `zsh -c` child of the persistent `agy` process while exporting
//! `ANTIGRAVITY_AGENT=1` and `ANTIGRAVITY_CONVERSATION_ID=<uuid>` (with
//! `LOOM_AGENT_SESSION_PID` and `CLAUDE_PID` unset). Direct invocations pass
//! `$PPID == <agy_pid>`, whereas child scripts (`worktree.sh`, `post-verdict.sh`)
//! pass `$PPID == <zsh_pid>`. Walking upward from the candidate watch PID to
//! the nearest `agy` ancestor normalizes both paths to the persistent session
//! PID, and folding a compact conversation tag into `session_sweep_id`
//! isolates parallel `invoke_subagent` conversations sharing one `agy` PID.

use std::process::Command;

/// Maximum parent hops walked when looking for a persistent `agy` ancestor.
pub(crate) const MAX_AGY_ANCESTOR_HOPS: usize = 8;

/// Minimal process metadata needed to walk parent PIDs toward `agy`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProcInfo {
    pub(crate) ppid: u32,
    pub(crate) comm: String,
}

/// Whether an executable name/path refers to the Antigravity CLI host process.
pub(crate) fn is_agy_comm(comm: &str) -> bool {
    let base = comm
        .trim()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(comm)
        .trim_start_matches('-');
    matches!(base.to_ascii_lowercase().as_str(), "agy" | "antigravity" | "antigravity-cli")
}

/// Whether `comm` is a shell/script runtime whose first non-flag argv token
/// (when not `-c`/`-e`/`--eval`) names the executed script path (e.g. a
/// `#!/usr/bin/env bash` or `#!/usr/bin/env node` `agy` launcher on Linux,
/// where `/proc/<pid>/stat` records the interpreter name instead of `agy`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn is_interpreter_comm(comm: &str) -> bool {
    let base = comm
        .trim()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(comm)
        .trim_start_matches('-');
    matches!(
        base.to_ascii_lowercase().as_str(),
        "sh" | "bash" | "zsh" | "dash" | "node" | "nodejs" | "python" | "python3"
    )
}

/// Inspect a Linux `/proc/<pid>/cmdline` NUL-delimited byte slice and return
/// `Some("agy")` when `argv[0]` names `agy` (e.g. `exec -a agy ...`) or when
/// `argv[0]` is a script interpreter executing an `agy` script path (stopping
/// before `-c`/`-e`/`--eval` so command strings are never mistaken for scripts).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_proc_cmdline_agy(cmdline: &[u8]) -> Option<String> {
    let tokens: Vec<String> = cmdline
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    let first = tokens.first()?;
    if is_agy_comm(first) {
        return Some("agy".to_string());
    }
    if !is_interpreter_comm(first) {
        return None;
    }
    for arg in &tokens[1..] {
        if matches!(arg.as_str(), "-c" | "-e" | "--eval" | "--") {
            return None;
        }
        if arg.starts_with('-') {
            continue;
        }
        return is_agy_comm(arg).then(|| "agy".to_string());
    }
    None
}

/// Parse `ps -o ppid=,comm= -p <pid>` stdout into [`ProcInfo`]. Pure.
pub(crate) fn parse_ps_ppid_comm(raw: &str) -> Option<ProcInfo> {
    let line = raw.lines().find(|l| !l.trim().is_empty())?.trim();
    let (ppid_str, comm_raw) = line.split_once(char::is_whitespace)?;
    let ppid = ppid_str.trim().parse().ok()?;
    let comm = comm_raw.trim().to_string();
    (!comm.is_empty()).then_some(ProcInfo { ppid, comm })
}

/// Parse Linux `/proc/<pid>/stat` contents into [`ProcInfo`]. Pure.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_proc_stat_ppid_comm(stat: &str) -> Option<ProcInfo> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    if close <= open {
        return None;
    }
    let comm = stat[open + 1..close].trim().to_string();
    if comm.is_empty() {
        return None;
    }
    let rest = &stat[close + 1..];
    let mut fields = rest.split_whitespace();
    let _state = fields.next()?;
    let ppid = fields.next()?.parse().ok()?;
    Some(ProcInfo { ppid, comm })
}

#[cfg(target_os = "linux")]
fn proc_linux_info(pid: u32) -> Option<ProcInfo> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut info = parse_proc_stat_ppid_comm(&stat)?;
    if !is_agy_comm(&info.comm) {
        if let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe")) {
            if let Some(name) = exe.file_name().map(|n| n.to_string_lossy().into_owned()) {
                if is_agy_comm(&name) {
                    info.comm = name;
                }
            }
        }
    }
    if !is_agy_comm(&info.comm) {
        if let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) {
            if let Some(agy) = parse_proc_cmdline_agy(&cmdline) {
                info.comm = agy;
            }
        }
    }
    Some(info)
}

/// Read `(ppid, comm)` for `pid` from `/proc` (Linux) or `ps` (macOS/fallback).
pub(crate) fn process_proc_info(pid: u32) -> Option<ProcInfo> {
    #[cfg(target_os = "linux")]
    if let Some(info) = proc_linux_info(pid) {
        return Some(info);
    }
    let out = Command::new("ps")
        .args(["-o", "ppid=,comm=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_ps_ppid_comm(&String::from_utf8_lossy(&out.stdout))
}

/// Walk upward from `start_pid` up to [`MAX_AGY_ANCESTOR_HOPS`] hops looking for
/// the nearest ancestor whose executable basename is `agy`, `antigravity`, or
/// `antigravity-cli`. Pure: `proc_lookup` supplies `(ppid, comm)`.
pub(crate) fn find_agy_ancestor_with(
    start_pid: u32,
    mut proc_lookup: impl FnMut(u32) -> Option<ProcInfo>,
) -> Option<u32> {
    if start_pid <= 1 {
        return None;
    }
    let mut pid = start_pid;
    for _ in 0..=MAX_AGY_ANCESTOR_HOPS {
        let info = proc_lookup(pid)?;
        if is_agy_comm(&info.comm) {
            return Some(pid);
        }
        if info.ppid <= 1 || info.ppid == pid {
            return None;
        }
        pid = info.ppid;
    }
    None
}

pub(crate) fn non_empty_env(env: &impl Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    env(key)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Whether `ANTIGRAVITY_AGENT` or `ANTIGRAVITY_CONVERSATION_ID` is active AND
/// neither `LOOM_AGENT_SESSION_PID` nor `CLAUDE_PID` overrides it.
pub(crate) fn should_resolve_agy_ancestor(env: &impl Fn(&str) -> Option<String>) -> bool {
    let antigravity = non_empty_env(env, "ANTIGRAVITY_AGENT").is_some()
        || non_empty_env(env, "ANTIGRAVITY_CONVERSATION_ID").is_some();
    let explicit_pid = non_empty_env(env, "LOOM_AGENT_SESSION_PID").is_some()
        || non_empty_env(env, "CLAUDE_PID").is_some();
    antigravity && !explicit_pid
}

/// Normalize a candidate `watch_pid` to the persistent `agy` ancestor when in
/// an Antigravity session without explicit `LOOM_AGENT_SESSION_PID`/`CLAUDE_PID`.
/// Preserves `watch_pid` unchanged if no `agy` ancestor is found.
pub(crate) fn normalize_watch_pid_with(
    watch_pid: u32,
    env: impl Fn(&str) -> Option<String>,
    proc_lookup: impl FnMut(u32) -> Option<ProcInfo>,
) -> u32 {
    if !should_resolve_agy_ancestor(&env) {
        return watch_pid;
    }
    find_agy_ancestor_with(watch_pid, proc_lookup).unwrap_or(watch_pid)
}

/// Resolve an optional `--watch-pid`, normalizing via `agy` ancestor walk when
/// appropriate and optionally falling back to `LOOM_AGENT_SESSION_PID`,
/// `CLAUDE_PID`, or an `agy` ancestor of `current_pid` when omitted.
pub(crate) fn resolve_optional_watch_pid_with(
    explicit_pid: Option<u32>,
    current_pid: u32,
    allow_self_fallback: bool,
    env: impl Fn(&str) -> Option<String>,
    proc_lookup: impl FnMut(u32) -> Option<ProcInfo>,
) -> Option<u32> {
    if let Some(pid) = explicit_pid {
        return Some(normalize_watch_pid_with(pid, &env, proc_lookup));
    }
    if !allow_self_fallback {
        return None;
    }
    if let Some(pid) = ["LOOM_AGENT_SESSION_PID", "CLAUDE_PID"]
        .into_iter()
        .filter_map(|key| non_empty_env(&env, key))
        .find_map(|pid| pid.parse::<u32>().ok())
    {
        return Some(pid);
    }
    if should_resolve_agy_ancestor(&env) {
        return find_agy_ancestor_with(current_pid, proc_lookup);
    }
    None
}

/// Derive a deterministic 8-hex-char conversation tag from
/// `ANTIGRAVITY_CONVERSATION_ID`.
///
/// UUID-like inputs (at least 8 hex characters after stripping `-`) keep their
/// first 8 lowercase hex characters; arbitrary non-empty strings fall back to
/// an 8-hex-char SHA-256 prefix so distinct non-hex IDs sharing a prefix never
/// collide.
pub(crate) fn conversation_tag(conv_id: &str) -> Option<String> {
    let trimmed = conv_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    let stripped: String = trimmed.chars().filter(|c| *c != '-').collect();
    if stripped.len() >= 8 && stripped.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(stripped[..8].to_ascii_lowercase())
    } else {
        use sha2::{Digest, Sha256};
        Some(hex::encode(Sha256::digest(trimmed.as_bytes()))[..8].to_string())
    }
}

/// Build an in-session sweep ID from `(watch_pid, start_identity)` and an
/// optional `ANTIGRAVITY_CONVERSATION_ID`.
pub(crate) fn format_session_sweep_id(
    watch_pid: u32,
    ident: &str,
    conversation_id: Option<&str>,
) -> Option<String> {
    let token: String = ident
        .split_once(':')
        .map_or(ident, |(_, v)| v)
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    if token.is_empty() {
        return None;
    }
    match conversation_id.and_then(conversation_tag) {
        Some(tag) => Some(format!("sweep-insession-s{watch_pid}-{token}-c{tag}")),
        None => Some(format!("sweep-insession-s{watch_pid}-{token}")),
    }
}
