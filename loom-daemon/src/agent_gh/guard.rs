//! Safety wrapper (`lake`-style) for the agent `gh` front (#18048).
//!
//! Inside an agent session (`LOOM_ROLE` or `LOOM_SWEEP_ID` non-empty, or
//! explicit `LOOM_GH_GUARD=1`), raw `gh` calls that extract credentials or
//! bypass Loom's Cloudflare Workers (`github-proxy` / `github-write`) and
//! sanctioned `.loom/scripts/*.sh` wrappers are refused before any request is
//! sent or any ledger row is booked:
//!
//! 1. `gh auth token` and `gh auth status --show-token` (`-t`)
//! 2. `gh issue create` (`gh issue new`) -> `./.loom/scripts/create-issue.sh`
//! 3. `gh pr create` (`gh pr new`) -> `./.loom/scripts/create-pr.sh`
//! 4. `gh pr merge` -> `./.loom/scripts/merge-pr.sh`
//! 5. `gh pr view --json …statusCheckRollup…` ->
//!    `loom-daemon forge wait-checks <N>` or `gh pr checks <N>`
//!
//! `gh issue comment` and `gh pr comment` are deliberately **not** blocked
//! here: [`super::worker_comment`] (#17593) runs ahead of passthrough when
//! `forge.writeWorker.enabled` is on (routing ordinary prose comments to the
//! `github-write` Worker and returning `EX_TEMPFAIL` when paced, never falling
//! back to direct), while declining (`Outcome::Direct`) for comments carrying
//! `<!-- loom:… -->` / `<!-- champion:… -->` control markers that Judge and
//! Champion role prompts and scripts must author as the trusted dispatch App.
//!
//! Exemptions:
//! - `LOOM_GH_UNSAFE=1`: explicit operator break-glass escape hatch.
//! - `LOOM_GH_BOOKED=1`: [`crate::gh_invocation::GhInvocation`] internal child.
//! - `LOOM_GH_SANCTIONED_SCRIPT=1`: internal `gh` call inside Loom's own
//!   `defaults/scripts/*.sh` wrappers.

use std::borrow::Cow;
use std::ffi::OsString;
use std::io::{IsTerminal, Write};

/// Operator break-glass escape hatch (modelled after `LAKE_UNSAFE=1`).
pub const UNSAFE_ENV: &str = "LOOM_GH_UNSAFE";

/// Explicit opt-in for shells that do not carry `LOOM_ROLE` or `LOOM_SWEEP_ID`.
pub const GUARD_ENV: &str = "LOOM_GH_GUARD";

/// Marker exported by Loom's own `defaults/scripts/*.sh` wrappers so their
/// internal `gh` calls pass through without tripping the agent guard.
pub const SANCTIONED_SCRIPT_ENV: &str = "LOOM_GH_SANCTIONED_SCRIPT";

/// Whether the guard is active in the current process environment.
#[must_use]
pub fn is_active() -> bool {
    is_active_with(|k| std::env::var(k).ok())
}

/// Pure form of [`is_active`] for unit tests.
#[must_use]
pub fn is_active_with(var: impl Fn(&str) -> Option<String>) -> bool {
    let on = |k: &str| var(k).is_some_and(|v| v == "1");
    if on(UNSAFE_ENV) || on(crate::gh_invocation::BOOKED_ENV) || on(SANCTIONED_SCRIPT_ENV) {
        return false;
    }
    let non_empty = |k: &str| var(k).is_some_and(|v| !v.trim().is_empty());
    on(GUARD_ENV) || non_empty("LOOM_ROLE") || non_empty("LOOM_SWEEP_ID")
}

/// A command shape blocked by the agent `gh` safety wrapper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Blocked {
    /// `gh auth token`
    AuthToken,
    /// `gh auth status --show-token` / `-t`
    AuthStatusShowToken,
    /// `gh issue create` / `gh issue new`
    IssueCreate,
    /// `gh pr create` / `gh pr new`
    PrCreate,
    /// `gh pr merge [selector]`
    PrMerge { selector: Option<String> },
    /// `gh pr view [selector] --json …statusCheckRollup…`
    PrViewStatusCheckRollup {
        selector: Option<String>,
        other_fields: Vec<String>,
    },
}

struct ParsedFlag<'a> {
    name: Cow<'a, str>,
    value: Option<&'a str>,
}

/// Split `args` into positional words and flags according to one `gh`
/// subcommand's option arities (`valued` flags take an argument; `bools` may
/// cluster before another short flag, e.g. `-at` -> `-a`, `-t`).
fn split_args<'a>(
    args: &'a [String],
    valued: &[&str],
    bools: &[&str],
) -> (Vec<&'a str>, Vec<ParsedFlag<'a>>) {
    let mut pos = Vec::new();
    let mut flags = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let tok = args[i].as_str();
        i += 1;
        if tok == "--" {
            pos.extend(args[i..].iter().map(String::as_str));
            break;
        }
        if tok.len() < 2 || !tok.starts_with('-') {
            pos.push(tok);
            continue;
        }
        if tok.starts_with("--") {
            let (name, mut value) = tok
                .split_once('=')
                .map_or((tok, None), |(n, v)| (n, Some(v)));
            if value.is_none() && valued.contains(&name) && i < args.len() {
                value = Some(args[i].as_str());
                i += 1;
            }
            flags.push(ParsedFlag {
                name: Cow::Borrowed(name),
                value,
            });
            continue;
        }
        let mut at = 1;
        while at < tok.len() {
            let c = tok.as_bytes()[at];
            if !c.is_ascii() {
                flags.push(ParsedFlag {
                    name: Cow::Owned(format!("-{}", &tok[at..])),
                    value: None,
                });
                break;
            }
            let name: Cow<'_, str> = if at == 1 {
                Cow::Borrowed(&tok[..2])
            } else {
                Cow::Owned(format!("-{}", c as char))
            };
            let tail = &tok[at + 1..];
            if valued.contains(&name.as_ref()) {
                let value = if !tail.is_empty() {
                    Some(tail.strip_prefix('=').unwrap_or(tail))
                } else if i < args.len() {
                    let v = args[i].as_str();
                    i += 1;
                    Some(v)
                } else {
                    None
                };
                flags.push(ParsedFlag { name, value });
                break;
            }
            if let Some(v) = tail.strip_prefix('=') {
                flags.push(ParsedFlag {
                    name,
                    value: Some(v),
                });
                break;
            }
            let is_known_bool = bools.contains(&name.as_ref());
            flags.push(ParsedFlag { name, value: None });
            if !is_known_bool || tail.is_empty() {
                break;
            }
            at += 1;
        }
    }
    (pos, flags)
}

/// Informational flags (`--help`, `--version`) never make network calls or
/// print credentials. Note: `-h` is deliberately excluded because `gh auth`
/// defines `-h` as `--hostname`.
fn is_informational(args: &[String]) -> bool {
    for arg in args {
        if arg == "--" {
            break;
        }
        if matches!(arg.as_str(), "--help" | "--help=true" | "--version") {
            return true;
        }
    }
    false
}

/// Extract a clean PR number from a numeric, `#N`, or `…/pull/N` selector;
/// otherwise preserve the raw selector (e.g. a branch name).
fn normalize_pr_selector(raw: &str) -> String {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if !stripped.is_empty() && stripped.bytes().all(|b| b.is_ascii_digit()) {
        return stripped.to_string();
    }
    if let Some((_, tail)) = trimmed.rsplit_once("/pull/") {
        let digits = tail.split(['/', '?', '#']).next().unwrap_or("");
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            return digits.to_string();
        }
    }
    trimmed.to_string()
}

fn bool_flag_enabled(value: Option<&str>) -> bool {
    match value {
        None => true,
        Some(v) => !matches!(v.trim().to_ascii_lowercase().as_str(), "false" | "0" | "no" | "off"),
    }
}

/// Classify `args` (a `gh` argv without the `gh` binary name) against the
/// guarded shapes. Pure: checks argv only, never the environment.
#[must_use]
pub fn check(args: &[String]) -> Option<Blocked> {
    if args.is_empty() || is_informational(args) {
        return None;
    }

    // 1. `gh auth token` and `gh auth status --show-token` (`-t`).
    {
        const AUTH_VALUED: &[&str] = &[
            "-h",
            "--hostname",
            "-u",
            "--user",
            "-q",
            "--jq",
            "--json",
            "--template",
            "-R",
            "--repo",
        ];
        const AUTH_BOOLS: &[&str] = &["-a", "--active", "--no-refresh", "-t", "--show-token"];
        let (pos, flags) = split_args(args, AUTH_VALUED, AUTH_BOOLS);
        if pos.first().copied() == Some("auth") {
            match pos.get(1).copied() {
                Some("token") => return Some(Blocked::AuthToken),
                Some("status") => {
                    let show_token = flags.iter().any(|f| {
                        matches!(f.name.as_ref(), "-t" | "--show-token")
                            && bool_flag_enabled(f.value)
                    });
                    if show_token {
                        return Some(Blocked::AuthStatusShowToken);
                    }
                }
                _ => {}
            }
        }
    }

    // 2. `gh issue create` (and `gh` alias `gh issue new`).
    {
        const ISSUE_CREATE_VALUED: &[&str] = &[
            "-R",
            "--repo",
            "-t",
            "--title",
            "-b",
            "--body",
            "-F",
            "--body-file",
            "-l",
            "--label",
            "-a",
            "--assignee",
            "-m",
            "--milestone",
            "-p",
            "--project",
            "-T",
            "--template",
        ];
        const ISSUE_CREATE_BOOLS: &[&str] = &["-e", "--editor", "-w", "--web"];
        let (pos, _) = split_args(args, ISSUE_CREATE_VALUED, ISSUE_CREATE_BOOLS);
        if pos.first().copied() == Some("issue")
            && matches!(pos.get(1).copied(), Some("create" | "new"))
        {
            return Some(Blocked::IssueCreate);
        }
    }

    // 3. `gh pr create` (and `gh` alias `gh pr new`).
    {
        const PR_CREATE_VALUED: &[&str] = &[
            "-R",
            "--repo",
            "-t",
            "--title",
            "-b",
            "--body",
            "-F",
            "--body-file",
            "-l",
            "--label",
            "-a",
            "--assignee",
            "-m",
            "--milestone",
            "-p",
            "--project",
            "-T",
            "--template",
            "-B",
            "--base",
            "-H",
            "--head",
            "-r",
            "--reviewer",
        ];
        const PR_CREATE_BOOLS: &[&str] = &[
            "-d",
            "--draft",
            "-e",
            "--editor",
            "-f",
            "--fill",
            "--fill-first",
            "--fill-verbose",
            "--no-maintainer-edit",
            "-w",
            "--web",
            "--dry-run",
        ];
        let (pos, _) = split_args(args, PR_CREATE_VALUED, PR_CREATE_BOOLS);
        if pos.first().copied() == Some("pr")
            && matches!(pos.get(1).copied(), Some("create" | "new"))
        {
            return Some(Blocked::PrCreate);
        }
    }

    // 4. `gh pr merge`.
    {
        const PR_MERGE_VALUED: &[&str] = &[
            "-R",
            "--repo",
            "-b",
            "--body",
            "-F",
            "--body-file",
            "-t",
            "--subject",
            "-A",
            "--author-email",
            "--match-head-commit",
        ];
        const PR_MERGE_BOOLS: &[&str] = &[
            "-d",
            "--delete-branch",
            "-m",
            "--merge",
            "-r",
            "--rebase",
            "-s",
            "--squash",
            "--admin",
            "--auto",
            "--disable-auto",
        ];
        let (pos, _) = split_args(args, PR_MERGE_VALUED, PR_MERGE_BOOLS);
        if pos.first().copied() == Some("pr") && pos.get(1).copied() == Some("merge") {
            let selector = pos.get(2).map(|s| normalize_pr_selector(s));
            return Some(Blocked::PrMerge { selector });
        }
    }

    // 5. `gh pr view` with `--json` including `statusCheckRollup`.
    {
        const PR_VIEW_VALUED: &[&str] =
            &["-R", "--repo", "--json", "-q", "--jq", "-t", "--template"];
        const PR_VIEW_BOOLS: &[&str] = &["-c", "--comments", "-w", "--web"];
        let (pos, flags) = split_args(args, PR_VIEW_VALUED, PR_VIEW_BOOLS);
        if pos.first().copied() == Some("pr") && pos.get(1).copied() == Some("view") {
            let mut has_rollup = false;
            let mut other_fields = Vec::new();
            for flag in &flags {
                if flag.name == "--json" {
                    if let Some(val) = flag.value {
                        for field in val.split(',').map(str::trim).filter(|f| !f.is_empty()) {
                            if field.eq_ignore_ascii_case("statusCheckRollup") {
                                has_rollup = true;
                            } else if !other_fields.iter().any(|x| x == field) {
                                other_fields.push(field.to_string());
                            }
                        }
                    }
                }
            }
            if has_rollup {
                let selector = pos.get(2).map(|s| normalize_pr_selector(s));
                return Some(Blocked::PrViewStatusCheckRollup {
                    selector,
                    other_fields,
                });
            }
        }
    }

    None
}

impl Blocked {
    /// Format the `lake`-style `BLOCKED` banner, safe alternative command(s),
    /// and `LOOM_GH_UNSAFE=1` break-glass escape hatch.
    #[must_use]
    pub fn render(&self, raw_args: &[String], color: bool) -> String {
        let (red_bold, yellow_bold, yellow, green, nc) = if color {
            ("\x1b[0;31m\x1b[1m", "\x1b[1;33m", "\x1b[1;33m", "\x1b[0;32m", "\x1b[0m")
        } else {
            ("", "", "", "", "")
        };

        let (headline, why_lines, alternatives): (&str, &[&str], Vec<String>) = match self {
            Self::AuthToken => (
                "BLOCKED: Direct 'gh auth token' extracts raw credentials",
                &[
                    "Extracting tokens for direct curl/urllib calls bypasses Loom's",
                    "Cloudflare Workers (github-proxy / github-write) and drains shared",
                    "writer App quota. On EX_TEMPFAIL (exit 75), defer and retry later.",
                ],
                vec![
                    "./.loom/scripts/create-issue.sh --title \"...\" --body-file <path>"
                        .to_string(),
                    "./.loom/scripts/create-pr.sh --title \"...\" --body-file <path>".to_string(),
                    "./.loom/scripts/post-comment.sh <NUMBER> --body-file <path> [--pr]"
                        .to_string(),
                    "./.loom/scripts/merge-pr.sh <PR_NUMBER>".to_string(),
                    "loom-daemon forge wait-checks <PR_NUMBER>".to_string(),
                    "gh api repos/{owner}/{repo}/...   # routed through github-proxy".to_string(),
                ],
            ),
            Self::AuthStatusShowToken => (
                "BLOCKED: 'gh auth status --show-token' extracts raw credentials",
                &[
                    "Extracting tokens for direct curl/urllib calls bypasses Loom's",
                    "Cloudflare Workers (github-proxy / github-write) and drains shared",
                    "writer App quota. Run 'gh auth status' without --show-token / -t.",
                ],
                vec![
                    "gh auth status".to_string(),
                    "loom-daemon forge wait-checks <PR_NUMBER>".to_string(),
                    "./.loom/scripts/create-issue.sh --title \"...\" --body-file <path>"
                        .to_string(),
                ],
            ),
            Self::IssueCreate => (
                "BLOCKED: Direct 'gh issue create' bypasses Loom's filing wrapper",
                &[
                    "Raw 'gh issue create' skips Loom's github-write Cloudflare Worker,",
                    "duplicate backstop, machine-wide filing lock, and REST fallback,",
                    "burning shared GraphQL writer quota (#18048).",
                ],
                vec![
                    "./.loom/scripts/create-issue.sh --title \"<title>\" --body-file <path> [--label loom:triage]"
                        .to_string(),
                ],
            ),
            Self::PrCreate => (
                "BLOCKED: Direct 'gh pr create' bypasses Loom's PR wrapper",
                &[
                    "Raw 'gh pr create' skips adopt-first deduplication, preflight gate",
                    "receipt checks, 1:1 review-gate collision checks, and REST fallback,",
                    "burning shared GraphQL writer quota (#18048).",
                ],
                vec![
                    "./.loom/scripts/create-pr.sh --title \"<title>\" --body-file <path> --label \"loom:review-requested\""
                        .to_string(),
                ],
            ),
            Self::PrMerge { selector } => {
                let pr = selector.as_deref().unwrap_or("<PR_NUMBER>");
                (
                    "BLOCKED: Direct 'gh pr merge' bypasses Loom's merge wrapper",
                    &[
                        "Raw 'gh pr merge' skips merge-commit-only policy enforcement,",
                        "verdict/hold preconditions, worktree-safe API merge, and cleanup",
                        "(#18048).",
                    ],
                    vec![format!("./.loom/scripts/merge-pr.sh {pr}")],
                )
            }
            Self::PrViewStatusCheckRollup {
                selector,
                other_fields,
            } => {
                let pr = selector.as_deref().unwrap_or("<PR_NUMBER>");
                let mut alts = vec![
                    format!(
                        "loom-daemon forge wait-checks {pr}   # wait for CI checks (REST + ETag)"
                    ),
                    format!(
                        "gh pr checks {pr}                    # inspect check status (REST + ETag)"
                    ),
                ];
                if !other_fields.is_empty() {
                    alts.push(format!(
                        "gh pr view {pr} --json {}   # ETag-cached metadata",
                        other_fields.join(",")
                    ));
                }
                (
                    "BLOCKED: 'gh pr view --json statusCheckRollup' bypasses ETag cache",
                    &[
                        "'statusCheckRollup' forces an uncached GraphQL call onto shared",
                        "quota (#10629). Loom's check commands serve the same CI state from",
                        "ETag-revalidated REST reads through github-proxy (#18048).",
                    ],
                    alts,
                )
            }
        };

        const INNER_WIDTH: usize = 70;
        let border = format!("{red_bold}+{}+{}", "=".repeat(INNER_WIDTH), nc);
        let box_line = |text: &str| -> String {
            let content = format!("  {text}");
            let pad = INNER_WIDTH.saturating_sub(content.chars().count());
            format!("{red_bold}|{}{}|{nc}", content, " ".repeat(pad))
        };

        let mut out = String::new();
        out.push('\n');
        out.push_str(&border);
        out.push('\n');
        out.push_str(&box_line(headline));
        out.push('\n');
        out.push_str(&box_line(""));
        out.push('\n');
        for line in why_lines {
            out.push_str(&box_line(line));
            out.push('\n');
        }
        out.push_str(&border);
        out.push_str("\n\n");
        out.push_str(&format!("{yellow_bold}Safe alternative:{nc}\n\n"));
        for alt in &alternatives {
            out.push_str(&format!("  {green}{alt}{nc}\n"));
        }
        out.push('\n');
        let bypass_cmd = if raw_args.is_empty() {
            "gh".to_string()
        } else {
            format!("gh {}", raw_args.join(" "))
        };
        out.push_str(&format!(
            "{yellow}To bypass this safety check (operator break-glass only):{nc}\n  \
             {UNSAFE_ENV}=1 {bypass_cmd}\n\n"
        ));
        out
    }
}

/// Enforce the agent `gh` safety wrapper at `depth == 0`. Returns `Some(1)`
/// after printing the `lake`-style `BLOCKED` banner on stderr when the guard
/// is active and `raw` matches a blocked shape; `None` otherwise.
#[must_use]
pub fn enforce(raw: &[OsString]) -> Option<i32> {
    if !is_active() {
        return None;
    }
    let args: Vec<String> = raw
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let blocked = check(&args)?;
    let color = std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    let msg = blocked.render(&args, color);
    let _ = std::io::stderr().lock().write_all(msg.as_bytes());
    Some(1)
}

#[cfg(test)]
#[path = "guard_tests.rs"]
mod tests;
