//! `loom-daemon guards status` — show what the `PreToolUse` guard layer is
//! *actually* configured to do, and warn when that is not what the operator
//! probably thinks (Issue #10434).
//!
//! The guard hook runs as a separate process and reads **Claude Code's**
//! environment (the `env` block of a `settings.json`), never the environment of
//! the command it is judging. An inline `LOOM_GUARD_CLOUD=0 aws ...` prefix and a
//! `LOOM_GUARD_*` export in a shell rc therefore do nothing, and nothing used to
//! say so. This module is pure (all I/O inputs are injected through [`Inputs`])
//! so the fixtures in the tests cover precedence, wiring, log summaries and every
//! warning.
//!
//! Resolution order mirrors the hook: env (Claude Code settings `env`) beats
//! config `guards.*`, which beats the default. "Config" is read exactly the way
//! each hook reads it ([`Tiers`]): most categories go through the shared
//! four-tier resolver ([`crate::config_resolver`], last wins: private defaults,
//! `.loom/config.json`, `.loom-project/project.json`, `.loom-local/local.json`),
//! and the tier file that supplied the value is reported. Accepted values are
//! the hook's `case` arms verbatim (case-sensitive, per category and per tier);
//! anything else is ignored and falls through, as in the hook. Keep
//! [`CATEGORIES`] in sync with `toggle_hint_for_tag()` in
//! `defaults/hooks/guard-destructive-generic.sh` and the toggle readers in
//! `guard-worktree-paths.sh` / `guard-background-subagents.sh`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, NaiveDateTime, Utc};
use serde::Serialize;
use serde_json::Value;

use crate::config_resolver;
use crate::session_scratch::{self, RootSource};

/// Default number of asks in the window before the "set the toggle" warning.
pub const DEFAULT_ASK_THRESHOLD: usize = 3;
/// Window for the log-based warnings.
pub const WINDOW_DAYS: i64 = 7;
/// Share of in-window decisions that are `*-unresolved-var` denies above which
/// the scratch-dir warning fires...
pub const UNRESOLVED_VAR_SHARE: f64 = 0.25;
/// ...provided at least this many decisions were logged in the window.
pub const UNRESOLVED_VAR_MIN_SAMPLE: usize = 10;

/// How a category's value is shaped, and which values each tier accepts.
#[derive(Clone, Copy)]
enum Kind {
    /// Env: `0|false|no` / `1|true|yes` (plus `off`/`on` when `env_on_off`).
    /// Config: a JSON boolean; when `config_str` the hook reads the key via
    /// `jq -r`, so the strings `"true"`/`"false"` are equivalent.
    Bool {
        default: bool,
        env_on_off: bool,
        config_str: bool,
    },
    /// `rm_scope_repo_enabled()`. Env: `repo` / `off|0|no|permissive`.
    /// Config: `off|permissive` => off, anything else => repo.
    RmScope,
    /// `force_scope_mode()`. Env: `all|protected|off`.
    /// Config: `protected|off`, anything else => all.
    ForceScope,
}

const fn tiered_bool(default: bool) -> Kind {
    Kind::Bool {
        default,
        env_on_off: false,
        config_str: true,
    }
}

/// Which config files the category's hook reader consults.
#[derive(Clone, Copy)]
enum Tiers {
    /// `loom_config_get` / `loom_resolve_config`: all four tiers merged.
    All,
    /// `_fastpath_tiered_get`: `.loom-project/project.json`, else `.loom/config.json`.
    ProjectThenLegacy,
    /// `guard-background-subagents.sh`: `.loom/config.json` only.
    LegacyOnly,
}

struct Category {
    /// `guards.<key>` in config.
    key: &'static str,
    // The primary name comes first. Later aliases take precedence.
    env: &'static [&'static str],
    kind: Kind,
    tiers: Tiers,
    /// Decision-log rule-tag prefixes that belong to this category.
    tags: &'static [&'static str],
}

const CATEGORIES: &[Category] = &[
    Category {
        key: "sqlDdl",
        env: &["LOOM_GUARD_SQL"],
        kind: tiered_bool(true),
        tiers: Tiers::All,
        tags: &["sql-ddl", "sql-delete-no-where"],
    },
    Category {
        key: "cloudCli",
        env: &["LOOM_GUARD_CLOUD"],
        kind: tiered_bool(true),
        tiers: Tiers::All,
        tags: &["cloud-cli:"],
    },
    Category {
        key: "cargoCleanScope",
        env: &["LOOM_GUARD_CARGO_CLEAN"],
        kind: tiered_bool(true),
        tiers: Tiers::All,
        tags: &["cargo-clean-scope"],
    },
    Category {
        key: "tmpfsScratch",
        env: &["LOOM_GUARD_TMPFS_SCRATCH", "REPO_GUARD_TMPFS_SCRATCH"],
        kind: tiered_bool(true),
        tiers: Tiers::All,
        tags: &["tmpfs-scratch-dir:"],
    },
    Category {
        key: "reversibleGh",
        env: &["LOOM_GUARD_REVERSIBLE_GH"],
        kind: tiered_bool(false),
        tiers: Tiers::All,
        tags: &["reversible-gh:"],
    },
    Category {
        key: "decisionLog",
        env: &["LOOM_GUARD_DECISION_LOG"],
        kind: Kind::Bool {
            default: false,
            env_on_off: true,
            config_str: true,
        },
        tiers: Tiers::All,
        tags: &[],
    },
    Category {
        key: "readOnlyFastPath",
        env: &["LOOM_GUARD_READONLY_FASTPATH"],
        kind: tiered_bool(true),
        tiers: Tiers::ProjectThenLegacy,
        tags: &[],
    },
    Category {
        // The Rust guard's shadow run beside the bash guard (epic #17177):
        // the hook checks the env var, `loom-daemon guard bash --shadow`
        // reads the config (project tier, else legacy). Records only.
        key: "rustShadow",
        env: &["LOOM_GUARD_RUST_SHADOW"],
        kind: Kind::Bool {
            default: true,
            env_on_off: true,
            config_str: true,
        },
        tiers: Tiers::ProjectThenLegacy,
        tags: &[],
    },
    Category {
        key: "worktreeIsolation",
        env: &["LOOM_GUARD_WORKTREE_ISOLATION"],
        // Two readers: the Bash path (loom_config_get, string "false" counts)
        // and the Edit/Write path (`== false`, JSON boolean only). Report the
        // strict reading both agree on.
        kind: Kind::Bool {
            default: true,
            env_on_off: false,
            config_str: false,
        },
        tiers: Tiers::All,
        tags: &["worktree-write-confinement"],
    },
    Category {
        key: "stashScope",
        env: &["LOOM_GUARD_STASH_SCOPE"],
        kind: tiered_bool(true),
        tiers: Tiers::All,
        tags: &["stash-scope:"],
    },
    Category {
        key: "primaryCheckoutMutation",
        env: &["LOOM_GUARD_PRIMARY_CHECKOUT_MUTATION"],
        kind: tiered_bool(true),
        tiers: Tiers::All,
        tags: &["primary-checkout-mutation:"],
    },
    Category {
        key: "backgroundSubagents",
        env: &["LOOM_GUARD_BACKGROUND_SUBAGENTS"],
        kind: Kind::Bool {
            default: true,
            env_on_off: false,
            config_str: false,
        },
        tiers: Tiers::LegacyOnly,
        tags: &[],
    },
    Category {
        key: "installedFileWrites",
        env: &["LOOM_GUARD_INSTALLED_FILE_WRITES"],
        kind: Kind::Bool {
            default: true,
            env_on_off: false,
            config_str: false,
        },
        tiers: Tiers::All,
        tags: &[],
    },
    Category {
        // Read by `loom-daemon cargo-target-dir guard` (#11582) through the
        // shared resolver, only once a deny is about to fire.
        key: "cargoTargetDir",
        env: &["LOOM_GUARD_CARGO_TARGET_DIR"],
        kind: tiered_bool(true),
        tiers: Tiers::All,
        tags: &["loom:cargo-target-dir"],
    },
    Category {
        // Read by `loom-daemon guards remote-exec` (#11568) through the shared
        // resolver, only once a fleet-host finding matched.
        key: "remoteFleetExec",
        env: &["LOOM_GUARD_REMOTE_FLEET_EXEC"],
        kind: tiered_bool(true),
        tiers: Tiers::All,
        tags: &["loom:remote-fleet-exec"],
    },
    Category {
        // Read by the same verb (#10646), only once a shared-target deny is
        // about to fire.
        key: "cargoSharedTarget",
        env: &["LOOM_GUARD_CARGO_SHARED_TARGET"],
        kind: tiered_bool(true),
        tiers: Tiers::All,
        tags: &["loom:cargo-shared-target"],
    },
    Category {
        key: "rmScope",
        env: &["LOOM_RM_SCOPE"],
        kind: Kind::RmScope,
        tiers: Tiers::All,
        tags: &["rm-scope-"],
    },
    Category {
        key: "forceScope",
        env: &["LOOM_FORCE_SCOPE"],
        kind: Kind::ForceScope,
        tiers: Tiers::All,
        tags: &["force-op:"],
    },
];

/// The category (config key) a decision-log rule tag belongs to, if toggleable.
#[must_use]
pub fn category_for_tag(tag: &str) -> Option<&'static str> {
    CATEGORIES
        .iter()
        .find(|c| c.tags.iter().any(|p| tag.starts_with(p)))
        .map(|c| c.key)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Env,
    Config,
    Default,
}

impl Source {
    fn label(self) -> &'static str {
        match self {
            Source::Env => "env (Claude Code settings.json env)",
            Source::Config => "config",
            Source::Default => "default",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CategoryStatus {
    pub key: String,
    pub env_var: String,
    pub value: String,
    pub source: Source,
    /// Which file supplied the value: the Claude Code settings file when
    /// `source == Env`, the config tier file when `source == Config`.
    pub origin: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Wiring {
    pub path: String,
    pub exists: bool,
    pub wired: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct RuleCounts {
    pub ask: usize,
    pub deny: usize,
    pub ask_7d: usize,
    pub deny_7d: usize,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct LogSummary {
    pub path: String,
    pub exists: bool,
    pub total: usize,
    pub malformed: usize,
    pub by_rule: BTreeMap<String, RuleCounts>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Warning {
    /// Stable all-caps headline; tests and scripts match on it.
    pub headline: String,
    pub detail: String,
}

/// The session-scratch root (#16718): what `loom-daemon scratch dir` creates
/// under and the rm-scope carve-out (#8460) admits, resolved exactly as those
/// two resolve it, plus the free space on its volume.
#[derive(Debug, Clone, Serialize)]
pub struct ScratchStatus {
    pub source: Source,
    /// The config tier or settings file that supplied the root, if any.
    pub origin: Option<String>,
    /// The supplied value, when it can be represented as a JSON string.
    pub value: Option<String>,
    /// The root after the sanity screen; `None` when the screen refused it.
    pub root: Option<String>,
    /// Why the screen refused it; `None` when it did not.
    pub rejected: Option<String>,
    /// Whole GB free on the scratch volume; `None` when the probe could not
    /// measure it (unknown, never a stand-in for `0`).
    pub free_gb: Option<u64>,
    /// The floor (`diskWarnFreeGb`) below which the low-disk warning fires.
    pub warn_free_gb: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub categories: Vec<CategoryStatus>,
    pub scratch: ScratchStatus,
    pub repo_wiring: Wiring,
    pub repo_local_wiring: Wiring,
    pub global_wiring: Wiring,
    pub log: LogSummary,
    pub warnings: Vec<Warning>,
}

/// Everything the report depends on, injected so tests control it.
pub struct Inputs {
    /// Directory selected for the report, also used for settings outside Git.
    pub directory: PathBuf,
    /// Physical Git toplevel, when the selected directory is in a worktree.
    pub git_root: Option<PathBuf>,
    /// `$HOME`; `None` skips global settings and shell rc checks.
    pub home: Option<PathBuf>,
    pub now: DateTime<Utc>,
    pub ask_threshold: usize,
    /// Overrides the decision log path (`LOOM_GUARD_DECISION_LOG_FILE`).
    pub log_path: Option<PathBuf>,
    /// The launcher's scratch root when no Claude settings layer sets it.
    pub inherited_scratch_root: Option<std::ffi::OsString>,
    /// Pins the scratch volume's free GB (tests must not read the live host
    /// disk); `None` probes it with `disk_headroom::path_free_gb`.
    pub scratch_free_gb: Option<u64>,
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

/// `env` block of a settings file as name -> string value.
fn settings_env(path: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(Value::Object(m)) = read_json(path).as_ref().and_then(|v| v.get("env")) {
        for (k, v) in m {
            match v {
                Value::String(s) => out.insert(k.clone(), s.clone()),
                Value::Bool(b) => out.insert(k.clone(), b.to_string()),
                Value::Number(n) => out.insert(k.clone(), n.to_string()),
                _ => None,
            };
        }
    }
    out
}

/// Repo-scope wiring must name Loom's own path: Repo Skills' guard lives at
/// `.claude/skills/repo/hooks/guard-destructive.sh` and must not count (#13787).
const REPO_NEEDLE: &str = ".loom/hooks/guard-destructive";

fn wiring(path: &Path, needle: &str) -> Wiring {
    let json = read_json(path);
    let wired = json
        .as_ref()
        .and_then(|v| v.get("hooks"))
        .is_some_and(|h| h.to_string().contains(needle));
    Wiring {
        path: path.display().to_string(),
        exists: path.exists(),
        wired,
    }
}

/// The value the hook takes from an env var, or `None` when the hook's `case`
/// statement does not match it (the hook ignores it and falls through).
/// Case-sensitive and untrimmed, exactly like the shell `case` arms.
fn env_value(kind: Kind, raw: &str) -> Option<String> {
    let v = match kind {
        Kind::Bool { env_on_off, .. } => match raw {
            "0" | "false" | "no" => "false",
            "1" | "true" | "yes" => "true",
            "off" if env_on_off => "false",
            "on" if env_on_off => "true",
            _ => return None,
        },
        Kind::RmScope => match raw {
            "repo" => "repo",
            "off" | "0" | "no" | "permissive" => "off",
            _ => return None,
        },
        Kind::ForceScope => match raw {
            "all" | "protected" | "off" => raw,
            _ => return None,
        },
    };
    Some(v.to_string())
}

/// The value the hook takes from a config key, or `None` when the hook treats
/// it as unset (it then behaves exactly as the default).
fn config_value(kind: Kind, v: &Value) -> Option<String> {
    let v = match (kind, v) {
        (Kind::Bool { .. }, Value::Bool(b)) => {
            if *b {
                "true"
            } else {
                "false"
            }
        }
        (
            Kind::Bool {
                config_str: true, ..
            },
            Value::String(s),
        ) if s == "true" || s == "false" => s.as_str(),
        (Kind::RmScope, Value::String(s)) if s == "off" || s == "permissive" => "off",
        (Kind::ForceScope, Value::String(s)) if s == "protected" || s == "off" => s.as_str(),
        _ => return None,
    };
    Some(v.to_string())
}

/// `guards.<key>` as the category's hook reads it, with the file it came from.
fn config_lookup(repo_root: &Path, cat: &Category) -> Option<(Value, PathBuf)> {
    let dotted = format!("guards.{}", cat.key);
    let first_of = |rels: &[&str]| {
        rels.iter().find_map(|rel| {
            let path = repo_root.join(rel);
            let v = config_resolver::get_path(&read_json(&path)?, &dotted)?.clone();
            (!v.is_null()).then_some((v, path))
        })
    };
    match cat.tiers {
        Tiers::All => {
            let effective = config_resolver::resolve_effective_config(repo_root);
            let v = config_resolver::get_path(&effective, &dotted)?.clone();
            if v.is_null() {
                return None;
            }
            Some((v, config_resolver::source_of(repo_root, &dotted)?))
        }
        Tiers::ProjectThenLegacy => first_of(&[".loom-project/project.json", ".loom/config.json"]),
        Tiers::LegacyOnly => first_of(&[".loom/config.json"]),
    }
}

/// Display a tier path relative to the repo when it lives inside it.
fn display_path(repo_root: &Path, p: &Path) -> String {
    p.strip_prefix(repo_root)
        .map_or_else(|_| p.display().to_string(), |r| r.display().to_string())
}

fn default_of(kind: Kind) -> String {
    match kind {
        Kind::Bool { default, .. } => default.to_string(),
        Kind::RmScope => "repo".into(),
        Kind::ForceScope => "all".into(),
    }
}

fn resolve_categories(
    repo_root: &Path,
    env_layers: &[(String, BTreeMap<String, String>)],
) -> Vec<CategoryStatus> {
    CATEGORIES
        .iter()
        .map(|c| {
            let status = |value: String, env_var: &str, source: Source, origin: Option<String>| {
                CategoryStatus {
                    key: c.key.into(),
                    env_var: env_var.into(),
                    value,
                    source,
                    origin,
                }
            };
            // Claude Code merges the settings files, so only the
            // highest-precedence layer that sets each name reaches the hook.
            // A valid alias wins even when it was supplied by a lower layer.
            for &name in c.env.iter().rev() {
                if let Some((origin, raw)) = env_layers
                    .iter()
                    .find_map(|(origin, layer)| layer.get(name).map(|raw| (origin, raw)))
                {
                    if let Some(v) = env_value(c.kind, raw) {
                        return status(v, name, Source::Env, Some(origin.clone()));
                    }
                }
            }
            if let Some((raw, path)) = config_lookup(repo_root, c) {
                if let Some(v) = config_value(c.kind, &raw) {
                    return status(
                        v,
                        c.env[0],
                        Source::Config,
                        Some(display_path(repo_root, &path)),
                    );
                }
            }
            status(default_of(c.kind), c.env[0], Source::Default, None)
        })
        .collect()
}

fn parse_ts(s: &str) -> Option<DateTime<Utc>> {
    NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%SZ")
        .ok()
        .map(|n| n.and_utc())
        .or_else(|| {
            DateTime::parse_from_rfc3339(s)
                .ok()
                .map(|d| d.with_timezone(&Utc))
        })
}

/// Summarise JSONL decision-log text. Malformed lines are counted, never fatal.
#[must_use]
pub fn summarise_log(
    text: &str,
    now: DateTime<Utc>,
) -> (BTreeMap<String, RuleCounts>, usize, usize) {
    let cutoff = now - Duration::days(WINDOW_DAYS);
    let mut by_rule: BTreeMap<String, RuleCounts> = BTreeMap::new();
    let (mut total, mut malformed) = (0, 0);
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let rec = serde_json::from_str::<Value>(line).ok();
        let fields = rec.as_ref().and_then(|v| {
            Some((
                v.get("decision")?.as_str()?.to_string(),
                v.get("pattern")?.as_str()?.to_string(),
                v.get("ts").and_then(Value::as_str).and_then(parse_ts),
            ))
        });
        let Some((decision, pattern, ts)) = fields else {
            malformed += 1;
            continue;
        };
        if decision != "ask" && decision != "deny" {
            malformed += 1;
            continue;
        }
        total += 1;
        let e = by_rule.entry(pattern).or_default();
        let recent = ts.is_some_and(|t| t >= cutoff);
        if decision == "ask" {
            e.ask += 1;
            e.ask_7d += usize::from(recent);
        } else {
            e.deny += 1;
            e.deny_7d += usize::from(recent);
        }
    }
    (by_rule, total, malformed)
}

/// `LOOM_GUARD_*` / `LOOM_RM_SCOPE` / `LOOM_FORCE_SCOPE` assignments in a shell rc.
fn rc_guard_vars(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let l = line.trim_start();
        if l.starts_with('#') {
            continue;
        }
        let l = l.strip_prefix("export ").unwrap_or(l).trim_start();
        if let Some((name, _)) = l.split_once('=') {
            let n = name.trim();
            let ours =
                CATEGORIES.iter().any(|c| c.env.contains(&n)) || n == "LOOM_GUARD_SCRATCH_ROOT";
            if ours && !out.iter().any(|o| o == n) {
                out.push(n.to_string());
            }
        }
    }
    out
}

/// How a resolved root is named in a warning: its value and where it came
/// from. `None` when there is nothing to name (no `$HOME` and no root set).
fn describe_root(repo_root: &Path, resolved: &session_scratch::ResolvedRoot) -> Option<String> {
    let origin = resolved
        .origin
        .as_deref()
        .map(|o| format!(" from {}", display_path(repo_root, o)))
        .unwrap_or_default();
    let set_by = match resolved.source {
        RootSource::Env => format!("${}", session_scratch::ROOT_ENV),
        RootSource::Config => session_scratch::ROOT_CONFIG_KEY.to_string(),
        RootSource::Default => return None,
    };
    Some(match &resolved.value {
        Some(v) => format!(" {v:?} (set by {set_by}{origin})"),
        None => format!(" set by {set_by}{origin}"),
    })
}

/// The session-scratch section and its warnings, from a resolved root and a
/// free-space reading. Pure, so each reading — below the floor, enough, and
/// unmeasurable — is pinnable; an unmeasurable one (`None`) is reported as
/// unknown and never warns, because a failed probe must not read as a full
/// disk.
fn scratch_section(
    repo_root: &Path,
    resolved: &session_scratch::ResolvedRoot,
    free_gb: Option<u64>,
    warn_free_gb: u64,
) -> (ScratchStatus, Vec<Warning>) {
    let source = match resolved.source {
        RootSource::Env => Source::Env,
        RootSource::Config => Source::Config,
        RootSource::Default => Source::Default,
    };
    let mut warnings = Vec::new();
    let (root, rejected) = match &resolved.root {
        Ok(root) => {
            if free_gb.is_some_and(|g| g < warn_free_gb) {
                warnings.push(Warning {
                    headline: "SCRATCH-ROOT-LOW-DISK".into(),
                    detail: format!(
                        "The session-scratch root ({}) is on a volume with {} GB free, below the \
                         diskWarnFreeGb floor ({warn_free_gb} GB). A build that `loom-daemon scratch \
                         dir` routes there can fail or stall on a full disk. Free space on that \
                         volume, or point {} or ${} at a roomier one.",
                        root.display(),
                        free_gb.unwrap_or_default(),
                        session_scratch::ROOT_CONFIG_KEY,
                        session_scratch::ROOT_ENV
                    ),
                });
            }
            (Some(root.display().to_string()), None)
        }
        Err(why) => {
            warnings.push(Warning {
                headline: "SCRATCH-ROOT-REJECTED".into(),
                detail: format!(
                    "The session-scratch root{} is refused: {why}. `loom-daemon scratch dir` cannot \
                     allocate a directory there. Set {} or \
                     ${} to an absolute directory at least two levels deep that is not $HOME and \
                     does not contain the repo.",
                    describe_root(repo_root, resolved).unwrap_or_default(),
                    session_scratch::ROOT_CONFIG_KEY,
                    session_scratch::ROOT_ENV
                ),
            });
            (None, Some(why.to_string()))
        }
    };
    (
        ScratchStatus {
            source,
            origin: resolved.origin.as_ref().map(|p| display_path(repo_root, p)),
            value: resolved
                .value
                .as_deref()
                .and_then(Path::to_str)
                .map(str::to_owned),
            root,
            rejected,
            free_gb,
            warn_free_gb,
        },
        warnings,
    )
}

/// Build the full report.
#[must_use]
pub fn collect(inputs: &Inputs) -> Report {
    let repo = inputs.git_root.as_deref().unwrap_or(&inputs.directory);
    let repo_settings = repo.join(".claude/settings.json");
    let repo_local = repo.join(".claude/settings.local.json");
    let global_settings = inputs
        .home
        .as_ref()
        .map(|h| h.join(".claude/settings.json"));

    // Highest precedence first, as Claude Code merges them.
    let mut layers = vec![
        ("repo .claude/settings.local.json".to_string(), settings_env(&repo_local)),
        ("repo .claude/settings.json".to_string(), settings_env(&repo_settings)),
    ];
    if let Some(g) = &global_settings {
        layers.push(("~/.claude/settings.json".to_string(), settings_env(g)));
    }

    let categories = resolve_categories(repo, &layers);
    let repo_wiring = wiring(&repo_settings, REPO_NEEDLE);
    let repo_local_wiring = wiring(&repo_local, REPO_NEEDLE);
    let global_wiring = global_settings.as_deref().map_or(
        Wiring {
            path: "(no HOME)".into(),
            exists: false,
            wired: false,
        },
        |p| wiring(p, "guard-destructive"),
    );

    let log_path = inputs
        .log_path
        .clone()
        .unwrap_or_else(|| repo.join(".loom/logs/guard-decisions.log"));
    let text = std::fs::read_to_string(&log_path).ok();
    let (by_rule, total, malformed) = text
        .as_deref()
        .map_or_else(Default::default, |t| summarise_log(t, inputs.now));
    let log = LogSummary {
        path: log_path.display().to_string(),
        exists: text.is_some(),
        total,
        malformed,
        by_rule,
    };

    // Session-scratch root (#16718), resolved exactly as `loom-daemon scratch
    // dir` and the rm-scope carve-out resolve it. The hook reads
    // `LOOM_GUARD_SCRATCH_ROOT` from Claude Code's environment, so the settings
    // entry, even an empty one, overrides the launcher's environment.
    let setting = layers
        .iter()
        .find_map(|(origin, m)| m.get(session_scratch::ROOT_ENV).map(|v| (origin, v)));
    let env_root = setting
        .map(|(_, v)| std::ffi::OsStr::new(v))
        .or(inputs.inherited_scratch_root.as_deref());
    let resolved =
        session_scratch::resolve_root(inputs.git_root.as_deref(), inputs.home.as_deref(), env_root);
    let warn_free_gb = crate::worktree_reaper::resolve_disk_warn_free_gb(
        &crate::worktree_reaper::read_worktree_reaper_config(repo),
    );
    let free_gb = inputs.scratch_free_gb.or_else(|| {
        resolved
            .root
            .as_ref()
            .ok()
            .and_then(|r| crate::disk_headroom::path_free_gb(r))
    });
    let (mut scratch, scratch_warnings) = scratch_section(repo, &resolved, free_gb, warn_free_gb);
    if scratch.source == Source::Env {
        scratch.origin = setting.map(|(origin, _)| origin.clone());
    }

    let mut warnings = Vec::new();

    // (a) rc-only env.
    if let Some(home) = &inputs.home {
        for rc in [".bashrc", ".zshrc", ".profile"] {
            let Ok(t) = std::fs::read_to_string(home.join(rc)) else {
                continue;
            };
            for var in rc_guard_vars(&t) {
                if layers.iter().any(|(_, m)| m.contains_key(&var)) {
                    continue;
                }
                warnings.push(Warning {
                    headline: "SHELL-RC-ONLY-ENV".into(),
                    detail: format!(
                        "{var} is set in ~/{rc} but not in the Claude Code settings \"env\" block. The guard hook reads Claude Code's environment, so this may have no effect: it applies only if Claude Code is launched from a shell that sources ~/{rc}. Set it under \"env\" in ~/.claude/settings.json (or .claude/settings.json) to make it reliable, or use the guards config key."
                    ),
                });
            }
        }
    }

    // (b) repeated asks on a category that is still at its default.
    let mut asks_by_cat: BTreeMap<&'static str, usize> = BTreeMap::new();
    for (tag, c) in &log.by_rule {
        if let Some(cat) = category_for_tag(tag) {
            *asks_by_cat.entry(cat).or_default() += c.ask_7d;
        }
    }
    for (cat, n) in asks_by_cat {
        let st = categories.iter().find(|c| c.key == cat);
        if n >= inputs.ask_threshold && st.is_some_and(|s| s.source == Source::Default) {
            let env = st.map_or("", |s| s.env_var.as_str());
            warnings.push(Warning {
                headline: "REPEATED-ASKS-UNCONFIGURED".into(),
                detail: format!(
                    "{n} asks for guards.{cat} in the last {WINDOW_DAYS} days and the toggle is unset. The decision log records no approval outcome, so ask count is used as the proxy for \"all approved\". If you approve these every time, set guards.{cat} in .loom/config.json (or .loom-local/local.json for this host only) or {env} in Claude Code settings \"env\" (an inline env prefix on the command does not work)."
                ),
            });
        }
    }

    // (c) double wiring.
    let repo_wired = repo_wiring.wired || repo_local_wiring.wired;
    if repo_wired && global_wiring.wired {
        warnings.push(Warning {
            headline: "DOUBLE-WIRED-HOOK".into(),
            detail: "guard-destructive is wired in both ~/.claude/settings.json and the repo's .claude settings, so every Bash call is evaluated twice (and each ask may prompt twice). Keep one.".into(),
        });
    }

    // (d) unresolved-var deny share.
    let (mut recent_total, mut recent_unres) = (0usize, 0usize);
    for (tag, c) in &log.by_rule {
        recent_total += c.ask_7d + c.deny_7d;
        if tag.ends_with("-unresolved-var") {
            recent_unres += c.deny_7d;
        }
    }
    if recent_total >= UNRESOLVED_VAR_MIN_SAMPLE
        && (recent_unres as f64) / (recent_total as f64) >= UNRESOLVED_VAR_SHARE
    {
        warnings.push(Warning {
            headline: "HIGH-UNRESOLVED-VAR-DENY-RATE".into(),
            detail: format!(
                "{recent_unres} of {recent_total} guard decisions in the last {WINDOW_DAYS} days were *-unresolved-var denies (rm/redirect to a $VAR the guard cannot resolve). Write to a literal scratch dir (LOOM_GUARD_SCRATCH_ROOT / guards.scratchRoot, see defaults/docs/guard-hooks.md) instead of a shell variable path."
            ),
        });
    }

    warnings.extend(scratch_warnings);
    Report {
        categories,
        scratch,
        repo_wiring,
        repo_local_wiring,
        global_wiring,
        log,
        warnings,
    }
}

/// Human-readable rendering.
#[must_use]
pub fn render(r: &Report) -> String {
    let mut s = String::from("Guard categories (env beats config beats default):\n");
    for c in &r.categories {
        let origin = c
            .origin
            .as_deref()
            .map(|o| format!(" [{o}]"))
            .unwrap_or_default();
        let _ = writeln!(
            s,
            "  guards.{:<20} {:<10} source: {}{}  ({})",
            c.key,
            c.value,
            c.source.label(),
            origin,
            c.env_var
        );
    }
    let sc = &r.scratch;
    s.push_str("Session-owned scratch (loom-daemon scratch dir <name>):\n");
    let origin = sc
        .origin
        .as_deref()
        .map(|o| format!(" [{o}]"))
        .unwrap_or_default();
    let shown = sc
        .root
        .clone()
        .or_else(|| sc.value.as_ref().map(|v| v.escape_debug().to_string()))
        .unwrap_or_else(|| "(none)".into());
    let rejected = sc
        .rejected
        .as_deref()
        .map(|w| format!("  REJECTED: {w}"))
        .unwrap_or_default();
    let source = match sc.source {
        Source::Env if sc.origin.is_none() => "env (inherited)",
        Source::Env => "env",
        source => source.label(),
    };
    let _ = writeln!(s, "  root: {shown}  source: {source}{origin}{rejected}");
    let free = match sc.free_gb {
        Some(g) => format!("{g} GB free on that volume"),
        None => "unknown (the volume could not be measured; not treated as 0)".to_string(),
    };
    let _ = writeln!(s, "  free: {free}  (warns below {} GB)", sc.warn_free_gb);
    s.push_str("\nHook wiring (guard-destructive on PreToolUse):\n");
    for w in [&r.repo_wiring, &r.repo_local_wiring, &r.global_wiring] {
        let state = if w.wired {
            "wired"
        } else if w.exists {
            "not wired"
        } else {
            "no file"
        };
        let _ = writeln!(s, "  {:<9} {}", state, w.path);
    }
    let _ = writeln!(s, "\nDecision log: {}", r.log.path);
    if !r.log.exists {
        s.push_str(
            "  (no log; enable guards.decisionLog / LOOM_GUARD_DECISION_LOG to record decisions)\n",
        );
    } else {
        let _ = writeln!(
            s,
            "  {} decisions, {} malformed line(s) skipped",
            r.log.total, r.log.malformed
        );
        let _ = writeln!(
            s,
            "  {:<44} {:>5} {:>5} {:>7} {:>7}",
            "rule", "ask", "deny", "ask-7d", "deny-7d"
        );
        for (rule, c) in &r.log.by_rule {
            let _ = writeln!(
                s,
                "  {:<44} {:>5} {:>5} {:>7} {:>7}",
                rule, c.ask, c.deny, c.ask_7d, c.deny_7d
            );
        }
    }
    s.push('\n');
    if r.warnings.is_empty() {
        s.push_str("No misconfiguration warnings.\n");
    }
    for w in &r.warnings {
        let _ = writeln!(s, "WARNING {}: {}", w.headline, w.detail);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn now() -> DateTime<Utc> {
        parse_ts("2026-10-05T12:00:00Z").unwrap()
    }

    fn put(root: &Path, rel: &str, body: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }

    fn inputs(repo: &Path, home: &Path) -> Inputs {
        Inputs {
            directory: repo.into(),
            git_root: Some(repo.into()),
            home: Some(home.into()),
            now: now(),
            ask_threshold: DEFAULT_ASK_THRESHOLD,
            log_path: None,
            inherited_scratch_root: None,
            // The live host disk must not decide a warning assertion.
            scratch_free_gb: Some(1000),
        }
    }

    fn ask_line(tag: &str, ts: &str) -> String {
        format!("{{\"ts\":\"{ts}\",\"decision\":\"ask\",\"pattern\":\"{tag}\",\"tier\":\"ask\",\"command\":\"x\"}}\n")
    }

    fn deny_line(tag: &str, ts: &str) -> String {
        format!("{{\"ts\":\"{ts}\",\"decision\":\"deny\",\"pattern\":\"{tag}\",\"tier\":\"catastrophic\",\"command\":\"x\"}}\n")
    }

    fn find<'a>(r: &'a Report, key: &str) -> &'a CategoryStatus {
        r.categories.iter().find(|c| c.key == key).unwrap()
    }

    #[test]
    fn precedence_env_beats_config_beats_default() {
        let (repo, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        put(
            repo.path(),
            ".loom/config.json",
            r#"{"guards":{"cloudCli":false,"sqlDdl":false,"stashScope":false}}"#,
        );
        put(
            home.path(),
            ".claude/settings.json",
            r#"{"env":{"LOOM_GUARD_CLOUD":"1","LOOM_RM_SCOPE":"off"}}"#,
        );
        put(
            repo.path(),
            ".claude/settings.local.json",
            r#"{"env":{"LOOM_GUARD_CLOUD":"0"}}"#,
        );
        let r = collect(&inputs(repo.path(), home.path()));
        let cloud = find(&r, "cloudCli");
        assert_eq!((cloud.value.as_str(), cloud.source), ("false", Source::Env));
        assert!(cloud
            .origin
            .as_deref()
            .unwrap()
            .contains("settings.local.json"));
        let sql = find(&r, "sqlDdl");
        assert_eq!((sql.value.as_str(), sql.source), ("false", Source::Config));
        let rm = find(&r, "rmScope");
        assert_eq!((rm.value.as_str(), rm.source), ("off", Source::Env));
        let wt = find(&r, "worktreeIsolation");
        assert_eq!((wt.value.as_str(), wt.source), ("true", Source::Default));
    }

    #[test]
    fn tmpfs_status_uses_the_same_env_alias_precedence_as_the_hook() {
        let (repo, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        put(
            home.path(),
            ".claude/settings.json",
            r#"{"env":{"REPO_GUARD_TMPFS_SCRATCH":"0"}}"#,
        );
        put(
            repo.path(),
            ".claude/settings.local.json",
            r#"{"env":{"LOOM_GUARD_TMPFS_SCRATCH":"1"}}"#,
        );
        let r = collect(&inputs(repo.path(), home.path()));
        let tmpfs = find(&r, "tmpfsScratch");
        assert_eq!((tmpfs.value.as_str(), tmpfs.source), ("false", Source::Env));
        assert_eq!(tmpfs.env_var, "REPO_GUARD_TMPFS_SCRATCH");
        assert_eq!(tmpfs.origin.as_deref(), Some("~/.claude/settings.json"));

        put(
            repo.path(),
            ".claude/settings.local.json",
            r#"{"env":{"LOOM_GUARD_TMPFS_SCRATCH":"1","REPO_GUARD_TMPFS_SCRATCH":"ignored"}}"#,
        );
        let r = collect(&inputs(repo.path(), home.path()));
        let tmpfs = find(&r, "tmpfsScratch");
        assert_eq!((tmpfs.value.as_str(), tmpfs.source), ("true", Source::Env));
        assert_eq!(tmpfs.env_var, "LOOM_GUARD_TMPFS_SCRATCH");
        assert_eq!(tmpfs.origin.as_deref(), Some("repo .claude/settings.local.json"));
    }

    #[test]
    fn invalid_env_value_falls_through() {
        let (repo, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        put(repo.path(), ".loom/config.json", r#"{"guards":{"cloudCli":false}}"#);
        put(repo.path(), ".claude/settings.json", r#"{"env":{"LOOM_GUARD_CLOUD":"maybe"}}"#);
        let r = collect(&inputs(repo.path(), home.path()));
        assert_eq!(find(&r, "cloudCli").source, Source::Config);
    }

    #[test]
    fn local_tier_wins_and_is_reported_as_source() {
        // Judge repro on PR #10436: a toggle set only in the gitignored
        // per-host tier must be seen, and must silence the "set the toggle" nag.
        let (repo, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        put(
            repo.path(),
            ".loom/config.json",
            r#"{"guards":{"cloudCli":true,"sqlDdl":false}}"#,
        );
        put(repo.path(), ".loom-project/project.json", r#"{"guards":{"stashScope":false}}"#);
        put(repo.path(), ".loom-local/local.json", r#"{"guards":{"cloudCli":false}}"#);
        let log: String = (0..3)
            .map(|_| ask_line("cloud-cli:aws", "2026-10-04T00:00:00Z"))
            .collect();
        put(repo.path(), ".loom/logs/guard-decisions.log", &log);
        let r = collect(&inputs(repo.path(), home.path()));
        let cloud = find(&r, "cloudCli");
        assert_eq!((cloud.value.as_str(), cloud.source), ("false", Source::Config));
        assert_eq!(cloud.origin.as_deref(), Some(".loom-local/local.json"));
        let stash = find(&r, "stashScope");
        assert_eq!(stash.origin.as_deref(), Some(".loom-project/project.json"));
        let sql = find(&r, "sqlDdl");
        assert_eq!(sql.origin.as_deref(), Some(".loom/config.json"));
        assert!(r
            .warnings
            .iter()
            .all(|w| w.headline != "REPEATED-ASKS-UNCONFIGURED"));
        assert!(render(&r).contains(".loom-local/local.json"));
    }

    #[test]
    fn narrower_hook_readers_ignore_tiers_they_do_not_read() {
        let (repo, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        put(
            repo.path(),
            ".loom-local/local.json",
            r#"{"guards":{"backgroundSubagents":false,"readOnlyFastPath":false}}"#,
        );
        let r = collect(&inputs(repo.path(), home.path()));
        assert_eq!(find(&r, "backgroundSubagents").source, Source::Default);
        assert_eq!(find(&r, "readOnlyFastPath").source, Source::Default);
        put(
            repo.path(),
            ".loom-project/project.json",
            r#"{"guards":{"readOnlyFastPath":false}}"#,
        );
        let r = collect(&inputs(repo.path(), home.path()));
        assert_eq!(find(&r, "readOnlyFastPath").value, "false");
    }

    #[test]
    fn values_the_hook_ignores_fall_through() {
        let (repo, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        put(
            repo.path(),
            ".loom/config.json",
            r#"{"guards":{"rmScope":"0","forceScope":"no","worktreeIsolation":"false","sqlDdl":"false"}}"#,
        );
        put(
            repo.path(),
            ".claude/settings.json",
            r#"{"env":{"LOOM_GUARD_CLOUD":"FALSE","LOOM_FORCE_SCOPE":"0","LOOM_GUARD_STASH_SCOPE":" 0","LOOM_GUARD_DECISION_LOG":"on","LOOM_GUARD_REVERSIBLE_GH":"on"}}"#,
        );
        let r = collect(&inputs(repo.path(), home.path()));
        let v = |k: &str| {
            let c = find(&r, k);
            (c.value.clone(), c.source)
        };
        // Case-sensitive bool env: FALSE is ignored, guard stays ON.
        assert_eq!(v("cloudCli"), ("true".into(), Source::Default));
        // Untrimmed: " 0" is not "0".
        assert_eq!(v("stashScope"), ("true".into(), Source::Default));
        // LOOM_FORCE_SCOPE takes only all|protected|off; config forceScope has no 0/no alias.
        assert_eq!(v("forceScope"), ("all".into(), Source::Default));
        // Config rmScope has no 0/no alias.
        assert_eq!(v("rmScope"), ("repo".into(), Source::Default));
        // on/off is a decisionLog-only env alias.
        assert_eq!(v("decisionLog"), ("true".into(), Source::Env));
        assert_eq!(v("reversibleGh"), ("false".into(), Source::Default));
        // String "false" counts for loom_config_get readers, not for `== false` ones.
        assert_eq!(v("sqlDdl"), ("false".into(), Source::Config));
        assert_eq!(v("worktreeIsolation"), ("true".into(), Source::Default));

        // LOOM_RM_SCOPE env is the one place 0/no means off.
        put(repo.path(), ".claude/settings.json", r#"{"env":{"LOOM_RM_SCOPE":"no"}}"#);
        let r = collect(&inputs(repo.path(), home.path()));
        let rm = find(&r, "rmScope");
        assert_eq!((rm.value.as_str(), rm.source), ("off", Source::Env));
    }

    #[test]
    fn higher_settings_layer_masks_lower_even_when_ignored() {
        // Claude Code merges settings files, so the hook only ever sees the
        // highest layer's value; an ignored value there does not reveal a
        // valid one in a lower layer.
        let (repo, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        put(home.path(), ".claude/settings.json", r#"{"env":{"LOOM_GUARD_CLOUD":"0"}}"#);
        put(
            repo.path(),
            ".claude/settings.local.json",
            r#"{"env":{"LOOM_GUARD_CLOUD":"maybe"}}"#,
        );
        let r = collect(&inputs(repo.path(), home.path()));
        assert_eq!(find(&r, "cloudCli").source, Source::Default);
    }

    #[test]
    fn wiring_detection_and_double_wiring_warning() {
        let (repo, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let wired = r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":".loom/hooks/guard-destructive.sh"}]}]}}"#;
        put(repo.path(), ".claude/settings.json", wired);
        let r = collect(&inputs(repo.path(), home.path()));
        assert!(r.repo_wiring.wired && !r.global_wiring.wired);
        assert!(r.warnings.iter().all(|w| w.headline != "DOUBLE-WIRED-HOOK"));
        put(home.path(), ".claude/settings.json", wired);
        let r = collect(&inputs(repo.path(), home.path()));
        assert!(r.global_wiring.wired);
        assert!(r.warnings.iter().any(|w| w.headline == "DOUBLE-WIRED-HOOK"));
    }

    #[test]
    fn repo_skills_guard_does_not_count_as_loom_wiring() {
        let (repo, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let skills = r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"${CLAUDE_PROJECT_DIR}/.claude/skills/repo/hooks/guard-destructive.sh"}]}]}}"#;
        put(repo.path(), ".claude/settings.json", skills);
        let r = collect(&inputs(repo.path(), home.path()));
        assert!(r.repo_wiring.exists && !r.repo_wiring.wired);
    }

    #[test]
    fn log_summary_counts_by_rule_and_skips_malformed() {
        let mut log = String::new();
        log += &ask_line("cloud-cli:aws", "2026-10-04T00:00:00Z");
        log += &ask_line("cloud-cli:aws", "2026-08-01T00:00:00Z");
        log += &deny_line("rm-scope-unresolved-var", "2026-10-04T00:00:00Z");
        log += "not json\n{\"decision\":\"ask\"}\n";
        let (by, total, bad) = summarise_log(&log, now());
        assert_eq!((total, bad), (3, 2));
        let c = &by["cloud-cli:aws"];
        assert_eq!((c.ask, c.ask_7d, c.deny), (2, 1, 0));
        assert_eq!(by["rm-scope-unresolved-var"].deny_7d, 1);
    }

    #[test]
    fn repeated_asks_warning_names_the_config_key() {
        let (repo, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let log: String = (0..3)
            .map(|_| ask_line("cloud-cli:aws", "2026-10-04T00:00:00Z"))
            .collect();
        put(repo.path(), ".loom/logs/guard-decisions.log", &log);
        let r = collect(&inputs(repo.path(), home.path()));
        let w = r
            .warnings
            .iter()
            .find(|w| w.headline == "REPEATED-ASKS-UNCONFIGURED")
            .expect("warning");
        assert!(w.detail.contains("guards.cloudCli"));
        assert!(render(&r).contains("guards.cloudCli"));

        // Below threshold, or once configured: silent.
        let fewer: String = (0..2)
            .map(|_| ask_line("cloud-cli:aws", "2026-10-04T00:00:00Z"))
            .collect();
        put(repo.path(), ".loom/logs/guard-decisions.log", &fewer);
        assert!(collect(&inputs(repo.path(), home.path()))
            .warnings
            .is_empty());
        put(repo.path(), ".loom/logs/guard-decisions.log", &log);
        put(repo.path(), ".loom/config.json", r#"{"guards":{"cloudCli":false}}"#);
        assert!(collect(&inputs(repo.path(), home.path()))
            .warnings
            .is_empty());
    }

    #[test]
    fn shell_rc_only_env_warns_unless_in_settings_env() {
        let (repo, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        put(
            home.path(),
            ".bashrc",
            "# LOOM_GUARD_SQL=0\nexport LOOM_GUARD_CLOUD=0\nexport PATH=/x\n",
        );
        let r = collect(&inputs(repo.path(), home.path()));
        let ws: Vec<_> = r
            .warnings
            .iter()
            .filter(|w| w.headline == "SHELL-RC-ONLY-ENV")
            .collect();
        assert_eq!(ws.len(), 1);
        assert!(ws[0].detail.contains("LOOM_GUARD_CLOUD"));
        put(home.path(), ".claude/settings.json", r#"{"env":{"LOOM_GUARD_CLOUD":"0"}}"#);
        assert!(collect(&inputs(repo.path(), home.path()))
            .warnings
            .is_empty());
    }

    #[test]
    fn high_unresolved_var_deny_rate_warns() {
        let (repo, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut log = String::new();
        for _ in 0..8 {
            log += &deny_line("rm-scope-unresolved-var", "2026-10-04T00:00:00Z");
        }
        for _ in 0..4 {
            log += &deny_line("rm-protected-path", "2026-10-04T00:00:00Z");
        }
        put(repo.path(), ".loom/logs/guard-decisions.log", &log);
        let r = collect(&inputs(repo.path(), home.path()));
        let w = r
            .warnings
            .iter()
            .find(|w| w.headline == "HIGH-UNRESOLVED-VAR-DENY-RATE")
            .expect("warning");
        assert!(w.detail.contains("LOOM_GUARD_SCRATCH_ROOT"));

        // Too small a sample: silent.
        put(
            repo.path(),
            ".loom/logs/guard-decisions.log",
            &deny_line("rm-scope-unresolved-var", "2026-10-04T00:00:00Z"),
        );
        assert!(collect(&inputs(repo.path(), home.path()))
            .warnings
            .is_empty());
    }

    #[test]
    fn tag_mapping_matches_hook_categories() {
        assert_eq!(category_for_tag("cloud-cli:aws"), Some("cloudCli"));
        assert_eq!(category_for_tag("force-op:detached"), Some("forceScope"));
        assert_eq!(category_for_tag("stash-scope:main-checkout"), Some("stashScope"));
        assert_eq!(category_for_tag("tmpfs-scratch-dir:CARGO_TARGET_DIR"), Some("tmpfsScratch"));
        assert_eq!(category_for_tag("rm-protected-path"), None);
        assert_eq!(category_for_tag("catastrophic:x"), None);
    }

    // ---- session-scratch root (#16718) ----------------------------------------

    fn scratch(r: &Report) -> &ScratchStatus {
        &r.scratch
    }

    fn headline<'a>(r: &'a Report, h: &str) -> Option<&'a str> {
        r.warnings
            .iter()
            .find(|w| w.headline == h)
            .map(|w| w.detail.as_str())
    }

    #[test]
    fn scratch_root_reports_the_source_the_helper_and_hook_use() {
        let (repo, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        // Nothing set: the default under $HOME, the same one `scratch dir` creates under.
        let r = collect(&inputs(repo.path(), home.path()));
        let s = scratch(&r);
        assert_eq!(
            (s.source, s.root.clone()),
            (
                Source::Default,
                Some(
                    session_scratch::default_root(home.path())
                        .display()
                        .to_string()
                )
            )
        );
        assert_eq!((s.origin.as_deref(), s.rejected.as_deref()), (None, None));

        // guards.scratchRoot in the committed tier.
        put(
            repo.path(),
            ".loom/config.json",
            r#"{"guards":{"scratchRoot":"/mnt/nvme/loom-scratch"}}"#,
        );
        let r = collect(&inputs(repo.path(), home.path()));
        let s = scratch(&r);
        assert_eq!(s.source, Source::Config);
        assert_eq!(s.root.as_deref(), Some("/mnt/nvme/loom-scratch"));
        assert_eq!(s.origin.as_deref(), Some(".loom/config.json"));

        // The Claude Code settings env beats it.
        put(
            home.path(),
            ".claude/settings.json",
            r#"{"env":{"LOOM_GUARD_SCRATCH_ROOT":"/mnt/env/scratch"}}"#,
        );
        let r = collect(&inputs(repo.path(), home.path()));
        assert_eq!(
            (scratch(&r).source, scratch(&r).root.as_deref()),
            (Source::Env, Some("/mnt/env/scratch"))
        );
        // A higher layer that sets it to "" masks the lower one, and an empty
        // value is unset for the hook — so the config tier applies.
        put(
            repo.path(),
            ".claude/settings.local.json",
            r#"{"env":{"LOOM_GUARD_SCRATCH_ROOT":""}}"#,
        );
        let r = collect(&inputs(repo.path(), home.path()));
        assert_eq!(
            (scratch(&r).source, scratch(&r).root.as_deref()),
            (Source::Config, Some("/mnt/nvme/loom-scratch"))
        );
    }

    #[test]
    fn scratch_root_rejected_warns_and_names_the_fix() {
        let (repo, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        put(repo.path(), ".loom/config.json", r#"{"guards":{"scratchRoot":"/tmp"}}"#);
        let r = collect(&inputs(repo.path(), home.path()));
        let s = scratch(&r);
        assert_eq!((s.source, s.root.as_deref()), (Source::Config, None));
        assert!(
            s.rejected
                .as_deref()
                .is_some_and(|w| w.contains("single-segment")),
            "{s:?}"
        );
        let detail = headline(&r, "SCRATCH-ROOT-REJECTED").expect("warning");
        assert!(
            detail.contains("The session-scratch root \"/tmp\" (set by guards.scratchRoot from .loom/config.json) is refused"),
            "{detail}"
        );
        assert!(
            detail.contains("LOOM_GUARD_SCRATCH_ROOT")
                && detail.contains("loom-daemon scratch dir"),
            "{detail}"
        );
        // The rendered report still shows the value and the refusal.
        let text = render(&r);
        assert!(
            text.contains("root: /tmp  source: config [.loom/config.json]  REJECTED:"),
            "{text}"
        );
        assert!(!text.contains("SCRATCH-ROOT-LOW-DISK"));
    }

    #[test]
    fn no_home_is_a_rejected_default_root_with_nothing_to_name() {
        let repo = tempfile::tempdir().unwrap();
        let mut i = inputs(repo.path(), repo.path());
        i.home = None;
        let r = collect(&i);
        let s = scratch(&r);
        assert_eq!(
            (s.source, s.root.as_deref(), s.value.as_deref()),
            (Source::Default, None, None)
        );
        let detail = headline(&r, "SCRATCH-ROOT-REJECTED").expect("warning");
        assert!(detail.contains("The session-scratch root is refused: no $HOME"), "{detail}");
        let text = render(&r);
        assert!(text.contains("root: (none)  source: default  REJECTED:"), "{text}");
    }

    #[test]
    fn scratch_free_space_warns_below_the_floor_only() {
        let (repo, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let resolved = session_scratch::resolve_root(Some(repo.path()), Some(home.path()), None);

        // Below the floor: one warning, with both numbers.
        let (s, w) = scratch_section(repo.path(), &resolved, Some(3), 20);
        assert_eq!((s.free_gb, s.warn_free_gb), (Some(3), 20));
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].headline, "SCRATCH-ROOT-LOW-DISK");
        assert!(
            w[0].detail.contains("3 GB free") && w[0].detail.contains("(20 GB)"),
            "{}",
            w[0].detail
        );

        // Enough: silent, floor included.
        for g in [20, 21, 1000] {
            let (s, w) = scratch_section(repo.path(), &resolved, Some(g), 20);
            assert!(w.is_empty(), "{g}");
            assert_eq!(s.free_gb, Some(g));
        }

        // Unmeasurable: unknown, and NOT a warning — a failed probe must not
        // read as a full disk.
        let (s, w) = scratch_section(repo.path(), &resolved, None, 0);
        assert!(w.is_empty());
        assert_eq!(s.free_gb, None);
        let r = Report {
            categories: Vec::new(),
            scratch: s,
            repo_wiring: Wiring {
                path: String::new(),
                exists: false,
                wired: false,
            },
            repo_local_wiring: Wiring {
                path: String::new(),
                exists: false,
                wired: false,
            },
            global_wiring: Wiring {
                path: String::new(),
                exists: false,
                wired: false,
            },
            log: LogSummary::default(),
            warnings: Vec::new(),
        };
        let text = render(&r);
        assert!(
            text.contains("free: unknown (the volume could not be measured; not treated as 0)"),
            "{text}"
        );
    }

    #[test]
    fn scratch_free_space_flows_from_the_pinned_probe_into_the_warning() {
        let (repo, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut i = inputs(repo.path(), home.path());
        i.scratch_free_gb = Some(1);
        let r = collect(&i);
        assert!(headline(&r, "SCRATCH-ROOT-LOW-DISK").is_some());
        assert!(render(&r).contains("1 GB free on that volume"));
        // The floor is the reaper's own `diskWarnFreeGb`, read from the same tiers.
        put(
            repo.path(),
            ".loom/config.json",
            r#"{"autonomous":{"worktreeReaper":{"diskWarnFreeGb":40}}}"#,
        );
        let r = collect(&inputs(repo.path(), home.path()));
        assert_eq!(scratch(&r).warn_free_gb, 40);
        assert!(headline(&r, "SCRATCH-ROOT-LOW-DISK").is_none());
    }

    #[test]
    fn rendered_report_leads_each_scratch_line_with_its_root() {
        let (repo, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let text = render(&collect(&inputs(repo.path(), home.path())));
        let start = text
            .find("Session-owned scratch (loom-daemon scratch dir <name>):")
            .unwrap();
        let section = &text[start..text[start..].find("\n\n").map(|o| start + o).unwrap()];
        assert!(
            section.contains(&format!(
                "root: {}  source: default",
                session_scratch::default_root(home.path()).display()
            )),
            "{section}"
        );
        assert!(section.contains("1000 GB free on that volume"), "{section}");
    }
}
