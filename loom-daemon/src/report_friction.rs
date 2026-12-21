//! Non-blocking unattended harness/environment friction reporting (#17334).
//!
//! Unattended workers frequently encounter harness friction (a missing CLI tool,
//! a guard false-positive, a stale prompt flag, or a degraded credential/cache)
//! that is worth capturing for operator / `harness-audit` inspection without
//! parking the entire issue or PR under `loom:operator`.
//!
//! `loom-daemon report-friction record` appends one secret-redacted JSONL record
//! to `<workspace>/.loom/state/harness-feedback.jsonl` (owner-only `0600` on Unix,
//! gitignored via `.loom/state/*`) and exits `0` by default even if logging fails
//! (unless `--strict` is requested), so a worker reporting friction never crashes
//! its in-flight build or review step.

use anyhow::{bail, Context, Result};
use chrono::Utc;
use clap::{Args, Subcommand};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Relative path under the primary workspace root where friction records are stored.
/// Covered by `.loom/state/*` in `EPHEMERAL_PATTERNS` (#9592).
pub const FEEDBACK_REL_PATH: &str = ".loom/state/harness-feedback.jsonl";

#[derive(Debug, Args)]
pub struct ReportFrictionArgs {
    /// Workspace root directory (defaults to `LOOM_WORKSPACE`, else primary git root of cwd).
    #[arg(long, global = true)]
    pub workspace: Option<PathBuf>,

    #[command(subcommand)]
    pub action: ReportFrictionAction,
}

#[derive(Debug, Subcommand)]
pub enum ReportFrictionAction {
    /// Append one secret-redacted harness/environment friction record.
    ///
    /// Non-blocking by default: warns to stderr and exits 0 on I/O errors unless
    /// `--strict` is passed, so unattended agent steps cannot fail by reporting.
    Record(RecordArgs),

    /// Read and filter recorded harness/environment friction entries.
    List(ListArgs),
}

#[derive(Debug, Clone, Args)]
pub struct RecordArgs {
    /// Friction category (`missing-tool`, `guard-false-positive`, `prompt-gap`,
    /// `auth`, `timeout`, `forge`, `other`).
    #[arg(long, default_value = "other")]
    pub category: String,

    /// Concise description of the harness or environment problem observed.
    #[arg(long)]
    pub summary: String,

    /// Optional command or tool invocation that surfaced the problem (secrets redacted).
    #[arg(long)]
    pub command: Option<String>,

    /// Optional description of the workaround used to proceed without blocking.
    #[arg(long)]
    pub workaround: Option<String>,

    /// Agent role encountering the problem (defaults to `LOOM_ROLE`).
    #[arg(long)]
    pub role: Option<String>,

    /// Issue or PR number/identifier being worked (defaults to `LOOM_DAEMON_ITEM_ID`).
    #[arg(long, visible_alias = "issue", alias = "pr", alias = "target")]
    pub item: Option<String>,

    /// Fail non-zero on write errors instead of degrading non-blockingly.
    #[arg(long)]
    pub strict: bool,
}

#[derive(Debug, Clone, Args)]
pub struct ListArgs {
    /// Emit a JSON array instead of a human-readable summary.
    #[arg(long)]
    pub json: bool,

    /// Filter by exact category.
    #[arg(long)]
    pub category: Option<String>,

    /// Filter by exact role.
    #[arg(long)]
    pub role: Option<String>,

    /// Maximum number of most-recent matching records to return.
    #[arg(long)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FrictionRecord {
    pub timestamp: String,
    pub category: String,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workaround: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sweep_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_profile: Option<String>,
}

/// Resolve the primary workspace root so calls from subdirectories (`cd loom-daemon`)
/// or linked worktrees (`.loom/worktrees/issue-N`) always route to the primary
/// repo root `<repo>/.loom/state/harness-feedback.jsonl` (gitignored by root
/// `.loom/state/*` and durable across worktree cleanup).
#[must_use]
pub fn resolve_workspace_root_with(
    explicit: Option<&Path>,
    env_workspace: Option<&OsStr>,
    cwd: &Path,
) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    if let Some(env_ws) = env_workspace.filter(|v| !v.is_empty()) {
        return PathBuf::from(env_ws);
    }
    if let Some(common_git_dir) = crate::git_utils::git_common_dir(cwd) {
        if common_git_dir.file_name() == Some(OsStr::new(".git")) {
            if let Some(primary_root) = common_git_dir.parent() {
                return primary_root.to_path_buf();
            }
        }
    }
    cwd.to_path_buf()
}

fn resolve_workspace_root(explicit: Option<&Path>) -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let env_ws = std::env::var_os("LOOM_WORKSPACE");
    resolve_workspace_root_with(explicit, env_ws.as_deref(), &cwd)
}

#[must_use]
pub fn feedback_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(FEEDBACK_REL_PATH)
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Verify none of `.loom`, `.loom/state`, or `.loom/state/harness-feedback.jsonl`
/// under `workspace_root` is a symlink before touching permissions or opening.
fn reject_symlink_chain(workspace_root: &Path) -> Result<PathBuf> {
    let loom_dir = workspace_root.join(".loom");
    let state_dir = loom_dir.join("state");
    let target = state_dir.join("harness-feedback.jsonl");
    for candidate in [&loom_dir, &state_dir, &target] {
        if let Ok(meta) = fs::symlink_metadata(candidate) {
            if meta.file_type().is_symlink() {
                bail!("refusing symlink in harness-feedback path: {}", candidate.display());
            }
        }
    }
    Ok(target)
}

/// Scrub credential-shaped tokens, headers, URLs, CLI flags, PEM blocks, and
/// `KEY=`/`TOKEN=`/`SECRET=`/`PASSWORD=` assignments so no secret is ever
/// persisted into `.loom/state/harness-feedback.jsonl`.
///
/// Layers `session.output`'s producer redactor (`redact::scrub`, covering AWS
/// `AKIA`/`ASIA`, AWS secret keys, GitHub PATs, Anthropic keys, JWTs, Azure SAS,
/// signed URLs, SSM paths, emails, and multi-line/clipped PEM private keys)
/// with fleet/CLI credential shapes (Tailscale `tskey-*`, Z.ai keys, OpenAI
/// `sk-*`, Slack `xox*`, URL `user:pass@host`, `--token`/`--api-key`/`-u` CLI
/// flags, and arbitrary `*_TOKEN=`/`*_SECRET=`/`*_VK=` env assignments).
#[must_use]
pub fn redact_secrets(input: &str) -> String {
    static EXTRA_PATTERNS: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    let patterns = EXTRA_PATTERNS.get_or_init(|| {
        vec![
            (
                Regex::new(
                    r"(?is)-----BEGIN[\t ]+(?:[A-Z0-9]+[\t ]+)*PRIVATE KEY-----.*?(?:-----END[\t ]+(?:[A-Z0-9]+[\t ]+)*PRIVATE KEY-----|\z)",
                )
                .expect("valid pem block regex"),
                "[REDACTED:private-key]",
            ),
            (
                Regex::new(
                    r"tskey-(?:auth|api|client|scim|webhook)-[A-Za-z0-9]+-[A-Za-z0-9_-]{8,}",
                )
                .expect("valid tailscale key regex"),
                "[REDACTED]",
            ),
            (
                Regex::new(r"\b[0-9a-f]{32}\.[A-Za-z0-9]{16}\b").expect("valid zai key regex"),
                "[REDACTED]",
            ),
            (
                Regex::new(
                    r"\b(?:gh[pousr]_[A-Za-z0-9_]{12,}|github_pat_[A-Za-z0-9_]{12,}|sk-ant-[A-Za-z0-9_-]{10,}|sk-[A-Za-z0-9_-]{16,}|xox[abposr]-[A-Za-z0-9-]{10,}|(?:AKIA|ASIA)[0-9A-Z]{16})\b",
                )
                .expect("valid token prefix regex"),
                "[REDACTED]",
            ),
            (
                Regex::new(r"(https?://)([^/\s:@\[]+:[^/\s@\[]+)@")
                    .expect("valid url basic-auth regex"),
                "${1}[REDACTED]@",
            ),
            (
                Regex::new(r"(?i)\b(Bearer|Basic)\s+[A-Za-z0-9._~+/-]{8,}=*")
                    .expect("valid auth scheme regex"),
                "$1 [REDACTED]",
            ),
            (
                Regex::new(
                    r#"(?i)(--(?:[a-z0-9]+-)*(?:token|api-key|apikey|password|passwd|secret|pat|bearer)(?:\s+|=))("[^"]*"|'[^']*'|[^\s"';&|\[]+)"#,
                )
                .expect("valid cli secret flag regex"),
                "${1}[REDACTED]",
            ),
            (
                Regex::new(
                    r#"(?i)((?:^|\s)(?:-u|--user)(?:\s+|=))("[^":\s]+:[^"]*"|'[^':\s]+:[^']*'|[^\s"':\[]+:[^\s"';&|\[]+)"#,
                )
                .expect("valid cli basic-auth flag regex"),
                "${1}[REDACTED]",
            ),
            (
                Regex::new(
                    r#"(?i)\b([A-Za-z0-9_]*(?:TOKEN|SECRET|PASSWORD|PASSWD|API_KEY|APIKEY|PRIVATE_KEY|ACCESS_KEY|AUTH_KEY|CLIENT_KEY|VK)[A-Za-z0-9_]*)\s*=\s*("[^"]*"|'[^']*'|[^\s"';&|\[]+)"#,
                )
                .expect("valid env assignment regex"),
                "$1=[REDACTED]",
            ),
        ]
    });

    // Apply URL basic-auth BEFORE `session_output::redact::scrub` so `user:pass@host.tld`
    // is not mis-parsed as an email address leaving the username half intact.
    let mut out = input.to_string();
    for (re, rep) in patterns {
        out = re.replace_all(&out, *rep).into_owned();
    }
    out = crate::telemetry::kinds::session_output::redact::scrub(&out);
    for (re, rep) in patterns {
        out = re.replace_all(&out, *rep).into_owned();
    }
    out
}

fn scrub_opt(val: Option<String>) -> Option<String> {
    val.map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| redact_secrets(&s))
}

#[must_use]
pub fn build_record(args: &RecordArgs) -> FrictionRecord {
    let role = scrub_opt(
        args.role
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| non_empty_env("LOOM_ROLE")),
    );
    let item = scrub_opt(
        args.item
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| non_empty_env("LOOM_DAEMON_ITEM_ID"))
            .or_else(|| non_empty_env("LOOM_SWEEP_CLAIM_OWNED")),
    );

    FrictionRecord {
        timestamp: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        category: redact_secrets(&args.category.trim().to_ascii_lowercase()),
        summary: redact_secrets(args.summary.trim()),
        command: scrub_opt(args.command.clone()),
        workaround: scrub_opt(args.workaround.clone()),
        role,
        item,
        sweep_id: scrub_opt(non_empty_env("LOOM_SWEEP_ID")),
        runtime: scrub_opt(non_empty_env("LOOM_RUNTIME")),
        model: scrub_opt(non_empty_env("LOOM_MODEL")),
        prompt_profile: scrub_opt(non_empty_env("LOOM_PROMPT_PROFILE")),
    }
}

pub fn append_record(workspace_root: &Path, record: &FrictionRecord) -> Result<PathBuf> {
    let path = reject_symlink_chain(workspace_root)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    // Re-check after directory creation to close any symlink race before open.
    let path = reject_symlink_chain(workspace_root)?;
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = opts
        .open(&path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    }
    let mut line = serde_json::to_string(record).context("failed to serialize friction record")?;
    line.push('\n');
    file.write_all(line.as_bytes())
        .with_context(|| format!("failed to write {}", path.display()))?;
    Ok(path)
}

pub fn read_records(
    workspace_root: &Path,
    category: Option<&str>,
    role: Option<&str>,
    limit: Option<usize>,
) -> Result<Vec<FrictionRecord>> {
    let path = reject_symlink_chain(workspace_root)?;
    if !path.exists() {
        return Ok(Vec::new());
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts
        .open(&path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    let reader = BufReader::new(file);
    let want_cat = category.map(|s| s.trim().to_ascii_lowercase());
    let want_role = role.map(|s| s.trim().to_ascii_lowercase());

    let mut rows = Vec::new();
    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(rec) = serde_json::from_str::<FrictionRecord>(trimmed) else {
            continue;
        };
        if let Some(ref c) = want_cat {
            if &rec.category.to_ascii_lowercase() != c {
                continue;
            }
        }
        if let Some(ref r) = want_role {
            let rec_role = rec.role.as_deref().unwrap_or("").to_ascii_lowercase();
            if &rec_role != r {
                continue;
            }
        }
        rows.push(rec);
    }
    if let Some(n) = limit {
        if rows.len() > n {
            rows.drain(0..(rows.len() - n));
        }
    }
    Ok(rows)
}

pub fn dispatch(args: ReportFrictionArgs) -> Result<()> {
    let root = resolve_workspace_root(args.workspace.as_deref());
    match args.action {
        ReportFrictionAction::Record(rec_args) => {
            let record = build_record(&rec_args);
            match append_record(&root, &record) {
                Ok(path) => {
                    eprintln!(
                        "report-friction: recorded category={} at {}",
                        record.category,
                        path.display()
                    );
                    Ok(())
                }
                Err(err) if rec_args.strict => Err(err),
                Err(err) => {
                    eprintln!("report-friction: warning (non-blocking): {err:#}");
                    Ok(())
                }
            }
        }
        ReportFrictionAction::List(list_args) => {
            let rows = read_records(
                &root,
                list_args.category.as_deref(),
                list_args.role.as_deref(),
                list_args.limit,
            )?;
            if list_args.json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else if rows.is_empty() {
                println!("No harness friction records found.");
            } else {
                for r in &rows {
                    let role = r.role.as_deref().unwrap_or("-");
                    let item = r.item.as_deref().unwrap_or("-");
                    println!(
                        "{} [{}] role={} item={} :: {}",
                        r.timestamp, r.category, role, item, r.summary
                    );
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::process::Command;
    use tempfile::tempdir;

    #[test]
    fn redact_secrets_scrubs_all_fleet_and_cli_credential_classes() {
        let asia = concat!("ASIA", "IOSFODNN7EXAMPLE");
        let zai = concat!("0123456789abcdef", "0123456789abcdef", ".", "AbCdEf0123456789");
        let tskey = concat!("tskey-auth-", "k123456CNTRL-", "abcdefghijklmnopqrstuvwx");
        let jwt = concat!(
            "eyJhbGciOiJIUzI1NiJ9.",
            "eyJzdWIiOiIxMjM0NTY3ODkwIn0.",
            "dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U"
        );
        let pem = concat!(
            "-----BEGIN OPENSSH ",
            "PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAABG5vbmU=\n-----END OPENSSH ",
            "PRIVATE KEY-----"
        );
        let raw = format!(
            "GH_TOKEN=ghp_1234567890abcdef123456 \
             Authorization: Bearer sk-ant-api03-abcdef123456789 \
             OPENAI_API_KEY='sk-proj-12345678901234567890' \
             FOO_SECRET=mysecret \
             aws={asia} zai={zai} ts={tskey} jwt={jwt} \
             url=https://gituser:supersecretpass@github.com/org/repo.git \
             cli1=--token my_cli_tok_999 cli2=--api-key=apikey_val_888 \
             cli3=-u admin: hunter2_no_space -u admin:hunter2pass \
             pem={pem}"
        );
        let clean = redact_secrets(&raw);
        for forbidden in [
            "ghp_1234567890",
            "sk-ant-",
            "sk-proj-",
            "mysecret",
            asia,
            zai,
            tskey,
            "eyJhbGciOiJIUzI1NiJ9",
            "b3BlbnNzaC1rZXktdjE",
            "supersecretpass",
            "gituser:supersecretpass",
            "my_cli_tok_999",
            "apikey_val_888",
            "admin:hunter2pass",
        ] {
            assert!(!clean.contains(forbidden), "leaked {forbidden:?} in {clean}");
        }
        assert!(clean.contains("[REDACTED"), "{clean}");
    }

    #[test]
    fn append_and_read_round_trip_with_filters_limit_and_field_redaction() {
        let dir = tempdir().unwrap();
        let r1 = build_record(&RecordArgs {
            category: "prompt-gap".to_string(),
            summary: "post-verdict needed Judge lease claim".to_string(),
            command: Some("GH_TOKEN=ghp_abcdefghijklmnop1234 post-verdict.sh".to_string()),
            workaround: Some("claimed lease with --token secret_tok_abc".to_string()),
            role: Some("judge".to_string()),
            item: Some("17332 --password leakme".to_string()),
            strict: true,
        });
        let r2 = build_record(&RecordArgs {
            category: "missing-tool".to_string(),
            summary: "ripgrep missing in container".to_string(),
            command: None,
            workaround: None,
            role: Some("builder".to_string()),
            item: Some("17334".to_string()),
            strict: true,
        });
        let path = append_record(dir.path(), &r1).unwrap();
        append_record(dir.path(), &r2).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let all = read_records(dir.path(), None, None, None).unwrap();
        assert_eq!(all.len(), 2);
        assert!(!all[0].command.as_deref().unwrap().contains("ghp_abcdef"));
        assert!(!all[0]
            .workaround
            .as_deref()
            .unwrap()
            .contains("secret_tok_abc"));
        assert!(!all[0].item.as_deref().unwrap().contains("leakme"));

        let judge_only = read_records(dir.path(), None, Some("judge"), None).unwrap();
        assert_eq!(judge_only.len(), 1);
        assert_eq!(judge_only[0].category, "prompt-gap");

        let last_one = read_records(dir.path(), None, None, Some(1)).unwrap();
        assert_eq!(last_one.len(), 1);
        assert_eq!(last_one[0].category, "missing-tool");
    }

    #[test]
    fn resolve_workspace_root_anchors_subdirectories_and_linked_worktrees_to_primary_repo() {
        let tmp = tempdir().unwrap();
        let primary = fs::canonicalize(tmp.path()).unwrap();
        let status = Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .arg(&primary)
            .status()
            .unwrap();
        assert!(status.success());
        Command::new("git")
            .arg("-C")
            .arg(&primary)
            .args(["config", "user.email", "test@example.com"])
            .status()
            .unwrap();
        Command::new("git")
            .arg("-C")
            .arg(&primary)
            .args(["config", "user.name", "Test"])
            .status()
            .unwrap();
        Command::new("git")
            .arg("-C")
            .arg(&primary)
            .args(["commit", "-q", "--allow-empty", "-m", "init"])
            .status()
            .unwrap();

        let subdir = primary.join("crates/sub");
        fs::create_dir_all(&subdir).unwrap();
        assert_eq!(resolve_workspace_root_with(None, None, &subdir), primary);

        let wt = primary.join(".loom/worktrees/issue-99");
        let wt_status = Command::new("git")
            .arg("-C")
            .arg(&primary)
            .args(["worktree", "add", "-q", "-b", "feature/issue-99"])
            .arg(&wt)
            .status()
            .unwrap();
        assert!(wt_status.success());
        let wt_sub = wt.join("nested");
        fs::create_dir_all(&wt_sub).unwrap();
        assert_eq!(resolve_workspace_root_with(None, None, &wt), primary);
        assert_eq!(resolve_workspace_root_with(None, None, &wt_sub), primary);
    }

    #[cfg(unix)]
    #[test]
    fn append_and_read_refuse_symlinked_feedback_file_or_state_dir() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside.jsonl");
        fs::write(&outside, "{}\n").unwrap();

        let ws = dir.path().join("ws");
        fs::create_dir_all(ws.join(".loom/state")).unwrap();
        symlink(&outside, ws.join(FEEDBACK_REL_PATH)).unwrap();

        let rec = build_record(&RecordArgs {
            category: "other".to_string(),
            summary: "test".to_string(),
            command: None,
            workaround: None,
            role: None,
            item: None,
            strict: true,
        });
        assert!(append_record(&ws, &rec).is_err());
        assert!(read_records(&ws, None, None, None).is_err());

        // Also refuse a symlinked `.loom/state` directory
        let ws2 = dir.path().join("ws2");
        let outside_dir = dir.path().join("outside_dir");
        fs::create_dir_all(&outside_dir).unwrap();
        fs::create_dir_all(ws2.join(".loom")).unwrap();
        symlink(&outside_dir, ws2.join(".loom/state")).unwrap();
        assert!(append_record(&ws2, &rec).is_err());
    }
}
