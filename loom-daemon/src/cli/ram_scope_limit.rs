//! `loom-daemon ram-scope-limit` — the per-agent-scope `MemoryMax` that
//! `spawn-claude.sh` puts on its systemd `--user` scope (#11094, slice 2).
//!
//! The work finder records every agent scope's `memory.peak` into a per-repo
//! rolling history ([`crate::ram_peaks`], `~/.loom/ram-peaks.json`). This is
//! the containment half: a scope gets a `MemoryMax`, so an over-budget build
//! is OOM-killed inside its own cgroup. With `OOMPolicy=kill` the user
//! manager sets `memory.oom.group=1` for the whole scope (#17367).
//!
//! `MemoryMax`, not `MemoryHigh`: `MemoryHigh` only throttles/reclaims and
//! never kills, so on a no-swap host a runaway build would stall instead of
//! failing.
//!
//! Native rather than inline in `spawn-claude.sh` because that script is a
//! `contract`-category file and new logic behind its name belongs here
//! (`.loom/docs/shell-language-policy.md`); the script keeps only the call.
//!
//! # Policy
//!
//! `off` and an explicit MiB value are honoured as asked. The other two modes:
//!
//! - `auto` sizes the limit from the repo's history:
//!   `max(floor, high_water * pct / 100)`. With NO history for the repo (a
//!   fresh or rolled host, a missing / corrupt store) it falls to the fixed
//!   backstop (#16271).
//! - `backstop` is always the fixed backstop,
//!   [`policy::backstop_mb`] of host RAM. It never reads history, so no
//!   observed peak can lower it.
//!
//! Before #16271 no history meant no limit at all, so a fresh host never got a
//! ceiling. The backstop is a share of host RAM rather than host RAM split
//! across the agent seats: its target is a 17–26 GiB runaway, not a 9 GiB
//! `rustc`, so it must leave a real compile room (#16270).
//!
//! | Env (wins) | Config key (any tier, #12246) | Meaning | Default |
//! |---|---|---|---|
//! | `LOOM_SWEEP_MEMORY_MAX` | `autonomous.agentMemoryMax` | `off` (or `0`/`false`/`no`) disables; `auto` derives from history, else the fixed backstop; `backstop` is always the fixed backstop; a positive integer is an explicit MiB limit (no history needed) | `auto` |
//! | `LOOM_SWEEP_MEMORY_MAX_PCT` | `autonomous.agentMemoryMaxPct` | multiple of the observed peak (values under 100 are ignored) | `200` |
//! | `LOOM_SWEEP_MEMORY_MAX_MIN_MB` | `autonomous.agentMemoryMaxMinMb` | floor for a derived limit, MiB | `4096` |
//! | `LOOM_RAM_PEAKS_PATH` | — | history file (same override as the daemon) | `~/.loom/ram-peaks.json` |
//!
//! Env > config tiers > default, per key; the config tiers include the
//! daemon workspace's host-local file, where the fleet sets host overrides.
//! [`crate::ram_scope_limit`] owns that resolution. Config is read on
//! every call, so a change applies to the next spawn. One stderr line names
//! the source that decided the limit.
//!
//! A limit at or above host RAM is pointless and is not applied.
//!
//! # Exit-code contract
//!
//! | Exit | stdout | Meaning |
//! |---|---|---|
//! | `0` | limit in MiB | apply `-p MemoryMax=<n>M` |
//! | `1` | — | no limit applies (disabled / host RAM unknown / >= host RAM) — an answer, not an error |
//! | `3` | limit in MiB | `--probe` was given and systemd rejected the property (memory controller not delegated?) — run without a limit |
//!
//! Any other exit (including an older binary that lacks this subcommand) must
//! be treated as `1`: the caller degrades to no limit.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::Result;

use crate::ram_peaks;
use crate::ram_scope_limit::{self as policy, MaxMode, Resolved};

/// No limit applies. Not an error.
const EX_NO_LIMIT: i32 = 1;
/// The probe scope rejected the requested property.
const EX_PROBE_REJECTED: i32 = 3;

const MIB: u64 = 1024 * 1024;

#[derive(clap::Args)]
pub(crate) struct RamScopeLimitArgs {
    /// Workspace the agent runs in; linked worktrees use their owning
    /// checkout's configuration and history key. Defaults to `$WORKSPACE`,
    /// then the current directory.
    #[arg(long, value_name = "PATH")]
    pub workspace: Option<PathBuf>,

    /// Before answering, check that systemd accepts the property by running a
    /// throwaway `systemd-run --user --scope -p MemoryMax=… -- true`. Exit 3
    /// when it does not.
    #[arg(long)]
    pub probe: bool,
}

/// The scope limit in MiB, or `None` when no limit should be applied.
/// `peak_bytes` is the repo's observed high-water mark; `total_mb` is host
/// RAM (`0` = unknown, no ceiling check).
pub(crate) fn scope_limit_mb(s: &Resolved, peak_bytes: Option<u64>, total_mb: u64) -> Option<u64> {
    let limit = match s.max.value {
        MaxMode::Off => return None,
        MaxMode::Mib(explicit) => explicit,
        // The fixed backstop (#16271): host RAM only, never history.
        MaxMode::Backstop => policy::backstop_mb(total_mb)?,
        MaxMode::Auto => match peak_bytes.filter(|&b| b > 0) {
            Some(peak) => (u128::from(peak) * u128::from(s.pct.value) / 100 / u128::from(MIB))
                .try_into()
                .unwrap_or(u64::MAX)
                .max(s.floor_mb.value),
            // No history (#16271): the fixed backstop, so a fresh host has a
            // ceiling too.
            None => policy::backstop_mb(total_mb)?,
        },
    };
    (total_mb == 0 || limit < total_mb).then_some(limit)
}

/// The repo's observed high-water mark from the peaks store.
fn observed_peak(workspace: &Path) -> Option<u64> {
    let store = ram_peaks::load(&ram_peaks::store_path()?);
    let key = ram_peaks::repo_key(workspace);
    ram_peaks::high_water_bytes(store.repos.get(&key)?)
}

/// Whether systemd accepts a single property on a throwaway `--user` scope.
/// Try a probe unit the daemon's scope discovery skips. If the manager
/// rejects explicit unit names, the unnamed scope can still enforce the property.
fn systemd_accepts(property: &str) -> bool {
    let unit_arg = format!(
        "--unit=loom-agent-probe-{}-{}.scope",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos())
    );
    let accepts = |unit: Option<&str>| {
        Command::new("systemd-run")
            .args(["--user", "--scope", "--quiet"])
            .args(unit)
            .args(["-p", property, "--", "true"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    accepts(Some(&unit_arg)) || accepts(None)
}

/// The one-line account of the decision and the source that made it.
fn describe(s: &Resolved, limit: Option<u64>, total_mb: u64, peak: Option<u64>) -> String {
    let what = match (s.max.value, limit) {
        (MaxMode::Off, _) => "no MemoryMax (off)".to_string(),
        (_, None) if total_mb > 0 => "no MemoryMax (not below host RAM)".to_string(),
        (_, None) => "no MemoryMax (host RAM unknown)".to_string(),
        (MaxMode::Mib(_), Some(mb)) => format!("MemoryMax={mb}M (explicit)"),
        (MaxMode::Backstop, Some(mb)) => format!(
            "MemoryMax={mb}M (backstop: {}% of {total_mb}M host)",
            policy::DEFAULT_BACKSTOP_PCT
        ),
        (MaxMode::Auto, Some(mb)) if peak.is_some_and(|p| p > 0) => format!(
            "MemoryMax={mb}M (auto: pct={} from {}, floor={}M from {})",
            s.pct.value, s.pct.source, s.floor_mb.value, s.floor_mb.source
        ),
        (MaxMode::Auto, Some(mb)) => format!(
            "MemoryMax={mb}M (auto: no history, backstop {}% of {total_mb}M host)",
            policy::DEFAULT_BACKSTOP_PCT
        ),
    };
    format!("{what}; agentMemoryMax from {}", s.max.source)
}

/// What `ram-scope-limit` answers for `workspace`, independent of how the
/// caller receives it: the CLI below turns it into the exit-code contract in
/// the module docs, and an in-process caller
/// (`worker_spawn::agent_scope`, #16272) reads the fields directly rather
/// than paying a self-exec for the same answer.
pub(crate) struct Decision {
    /// The limit in MiB — printed on exit 0 and exit 3 alike.
    pub limit_mb: Option<u64>,
    /// systemd rejected the property on the throwaway probe scope (exit 3).
    pub probe_rejected: bool,
    /// The one-line account of the decision and the source that made it,
    /// exactly as the CLI writes it to stderr.
    pub description: String,
}

/// Resolve the scope limit for `workspace`; `probe` asks whether systemd
/// accepts it on this host (see [`Decision::probe_rejected`]).
pub(crate) fn decide(workspace: &Path, probe: bool) -> Decision {
    // Policy and history are repository-wide, including the gitignored host-local
    // override in the primary checkout. Keep manifest/CLI resolution worktree
    // local, and normalize the workspace here for every launcher.
    let common =
        crate::git_utils::git_common_dir_bounded(workspace, crate::cmd_out::DEFAULT_TIMEOUT);
    let workspace = common
        .as_deref()
        .filter(|dir| dir.file_name().is_some_and(|name| name == ".git"))
        .and_then(Path::parent)
        .unwrap_or(workspace);
    let settings = policy::resolve_process(workspace);
    // Only `auto` reads history; `backstop` does not even look at it.
    let peak = matches!(settings.max.value, MaxMode::Auto)
        .then(|| observed_peak(workspace))
        .flatten();
    let total_mb = policy::host_total_mb();
    let limit = scope_limit_mb(&settings, peak, total_mb);
    let probe_rejected =
        probe && limit.is_some_and(|mb| !systemd_accepts(&format!("MemoryMax={mb}M")));
    Decision {
        limit_mb: limit,
        probe_rejected,
        description: describe(&settings, limit, total_mb, peak),
    }
}

impl RamScopeLimitArgs {
    pub(crate) fn run(self) -> Result<()> {
        let workspace = self
            .workspace
            .or_else(|| {
                std::env::var_os("WORKSPACE")
                    .filter(|w| !w.is_empty())
                    .map(PathBuf::from)
            })
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_default();
        let Decision {
            limit_mb: limit,
            probe_rejected,
            description,
        } = decide(&workspace, self.probe);
        eprintln!("ram-scope-limit: {description}");
        let Some(mb) = limit else {
            std::process::exit(EX_NO_LIMIT);
        };
        println!("{mb}");
        if probe_rejected {
            std::process::exit(EX_PROBE_REJECTED);
        }
        Ok(())
    }
}

const DEFAULT_TASKS_MAX: u64 = 4096;

fn tasks_limit(raw: &str) -> Option<u64> {
    match raw.to_ascii_lowercase().as_str() {
        "" => Some(DEFAULT_TASKS_MAX),
        "off" | "0" | "false" | "no" => None,
        // Keep the launcher's positive decimal syntax: [1-9][0-9]*.
        value => {
            if matches!(value.as_bytes().first(), Some(b'1'..=b'9')) {
                if let Ok(limit) = value.parse() {
                    return Some(limit);
                }
            }
            eprintln!("tasks-scope-limit: invalid LOOM_SWEEP_TASKS_MAX, using {DEFAULT_TASKS_MAX}");
            Some(DEFAULT_TASKS_MAX)
        }
    }
}

pub(crate) fn run_tasks(probe: bool) -> Result<()> {
    let raw = std::env::var("LOOM_SWEEP_TASKS_MAX").unwrap_or_default();
    let Some(limit) = tasks_limit(&raw) else {
        eprintln!("tasks-scope-limit: TasksMax disabled");
        std::process::exit(EX_NO_LIMIT);
    };
    if probe && !systemd_accepts(&format!("TasksMax={limit}")) {
        eprintln!("tasks-scope-limit: systemd rejected TasksMax={limit}");
        std::process::exit(EX_PROBE_REJECTED);
    }
    println!("{limit}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * MIB;
    /// A 61 GiB fleet host; its backstop is 24 985 MiB (40%).
    const HOST_MB: u64 = 62_464;
    const BACKSTOP_MB: u64 = 24_985;

    #[test]
    fn tasks_max_defaults_overrides_and_disables() {
        for raw in ["", "invalid", "-1", "+1", "0001", "18446744073709551616"] {
            assert_eq!(tasks_limit(raw), Some(4096), "{raw:?}");
        }
        for raw in ["off", "OfF", "0", "FALSE", "nO"] {
            assert_eq!(tasks_limit(raw), None, "{raw:?}");
        }
        assert_eq!(tasks_limit("8192"), Some(8192));
        assert_eq!(tasks_limit("1"), Some(1));
    }

    fn s(max: Option<MaxMode>, pct: Option<u64>, floor: Option<u64>) -> Resolved {
        let mut r = Resolved::default();
        if let Some(v) = max {
            r.max.value = v;
        }
        if let Some(v) = pct {
            r.pct.value = v;
        }
        if let Some(v) = floor {
            r.floor_mb.value = v;
        }
        r
    }

    #[test]
    fn no_history_derives_the_fixed_backstop() {
        // #16271: `auto` on a fresh host gets the backstop, not "no limit".
        assert_eq!(scope_limit_mb(&Resolved::default(), None, HOST_MB), Some(BACKSTOP_MB));
        // A zero peak is no history.
        assert_eq!(scope_limit_mb(&Resolved::default(), Some(0), HOST_MB), Some(BACKSTOP_MB));
        // The derived limit's floor does not raise the backstop: it has to
        // stay below host RAM.
        assert_eq!(scope_limit_mb(&s(None, None, Some(50_000)), None, HOST_MB), Some(BACKSTOP_MB));
    }

    #[test]
    fn backstop_mode_never_reads_history() {
        let backstop = s(Some(MaxMode::Backstop), None, None);
        assert_eq!(scope_limit_mb(&backstop, None, HOST_MB), Some(BACKSTOP_MB));
        // A peak, high or low, moves it neither way.
        assert_eq!(scope_limit_mb(&backstop, Some(40 * GIB), HOST_MB), Some(BACKSTOP_MB));
        assert_eq!(scope_limit_mb(&backstop, Some(GIB), HOST_MB), Some(BACKSTOP_MB));
        let floored = s(Some(MaxMode::Backstop), None, Some(50_000));
        assert_eq!(scope_limit_mb(&floored, Some(GIB), HOST_MB), Some(BACKSTOP_MB));
    }

    #[test]
    fn the_limit_is_never_at_or_above_host_ram() {
        // A derived limit at or above host RAM is not applied.
        assert_eq!(scope_limit_mb(&Resolved::default(), Some(13 * GIB), 20_000), None);
        assert_eq!(scope_limit_mb(&Resolved::default(), Some(13 * GIB), 26_624), None);
        // The backstop scales down with the host instead of being dropped.
        assert_eq!(scope_limit_mb(&Resolved::default(), None, 2_000), Some(800));
        assert_eq!(scope_limit_mb(&Resolved::default(), None, 4096), Some(1_638));
        // Unknown host RAM: nothing to derive a backstop from, but a limit
        // that did not need host RAM gets no ceiling check.
        assert_eq!(scope_limit_mb(&Resolved::default(), None, 0), None);
        assert_eq!(scope_limit_mb(&Resolved::default(), Some(13 * GIB), 0), Some(26_624));
    }

    #[test]
    fn off_still_disables() {
        let off = s(Some(MaxMode::Off), None, None);
        assert_eq!(scope_limit_mb(&off, None, HOST_MB), None);
        assert_eq!(scope_limit_mb(&off, Some(13 * GIB), HOST_MB), None);
        assert_eq!(scope_limit_mb(&off, None, 0), None);
    }

    #[test]
    fn explicit_values_are_unchanged() {
        let explicit = s(Some(MaxMode::Mib(8000)), None, None);
        assert_eq!(scope_limit_mb(&explicit, None, 30_000), Some(8000));
        assert_eq!(scope_limit_mb(&explicit, Some(13 * GIB), 30_000), Some(8000));
        assert_eq!(scope_limit_mb(&explicit, None, 6000), None);
    }

    #[test]
    fn history_still_sizes_auto() {
        assert_eq!(scope_limit_mb(&Resolved::default(), Some(13 * GIB), HOST_MB), Some(26_624));
        assert_eq!(
            scope_limit_mb(&s(None, Some(150), None), Some(13 * GIB), HOST_MB),
            Some(19_968)
        );
        assert_eq!(scope_limit_mb(&Resolved::default(), Some(GIB), 30_000), Some(4096));
        assert_eq!(scope_limit_mb(&s(None, None, Some(8000)), Some(GIB), 30_000), Some(8000));
    }

    #[test]
    fn describe_names_the_source() {
        let mut r = s(Some(MaxMode::Off), None, None);
        r.max.source = policy::Source::Env("LOOM_SWEEP_MEMORY_MAX");
        assert_eq!(
            describe(&r, None, HOST_MB, None),
            "no MemoryMax (off); agentMemoryMax from env LOOM_SWEEP_MEMORY_MAX"
        );
        let line = describe(&Resolved::default(), Some(26_624), HOST_MB, Some(13 * GIB));
        assert!(line.starts_with("MemoryMax=26624M (auto: pct=200 from default"), "{line}");
        assert!(line.ends_with("agentMemoryMax from default"), "{line}");
    }

    #[test]
    fn describe_names_the_backstop() {
        assert_eq!(
            describe(&Resolved::default(), Some(BACKSTOP_MB), HOST_MB, None),
            "MemoryMax=24985M (auto: no history, backstop 40% of 62464M host); \
             agentMemoryMax from default"
        );
        let backstop = s(Some(MaxMode::Backstop), None, None);
        assert!(describe(&backstop, Some(BACKSTOP_MB), HOST_MB, Some(GIB))
            .starts_with("MemoryMax=24985M (backstop: 40% of 62464M host)"),);
        assert_eq!(
            describe(&Resolved::default(), None, 0, None),
            "no MemoryMax (host RAM unknown); agentMemoryMax from default"
        );
        let explicit = s(Some(MaxMode::Mib(8000)), None, None);
        assert_eq!(
            describe(&explicit, None, 6000, None),
            "no MemoryMax (not below host RAM); agentMemoryMax from default"
        );
    }
}
