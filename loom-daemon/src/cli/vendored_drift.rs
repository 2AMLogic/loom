//! `loom-daemon vendored-drift` — the CLI surface of the vendored-copy drift
//! check (issue #16457). The contract, the exit codes and the fail-closed
//! rules live in [`crate::vendored_drift`]; this file is the argument surface.
//!
//! CI runs `check` from the `Lint` job, beside
//! `scripts/check-hooks-defaults-parity.sh` — the other drift gate on the same
//! file (installed copy vs `defaults/`), which is a different drift.

use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::vendored_drift::{
    allowlist_path_for, check, fetch_pinned, write_allowlist, Outcome, Pin, SourceSpec, Target,
    DEFAULT_VENDORED_PATH,
};

#[derive(clap::Args)]
pub(crate) struct VendoredDriftArgs {
    #[command(subcommand)]
    command: VendoredDriftCommand,
}

#[derive(clap::Subcommand)]
pub(crate) enum VendoredDriftCommand {
    /// Compare the vendored copy with its pinned source (issue #16457).
    ///
    /// Exit 0 when every difference is a reviewed allowlist entry; 1 on any
    /// other difference, a stale entry, or an allowlist written against
    /// another pin; 2 when the check could not run (unreadable or unparsable
    /// file, malformed pin, unreachable pin, sha256 mismatch) — never 0.
    Check(DriftArgs),

    /// Rewrite the allowlist from the differences as they are now.
    ///
    /// For a deliberate change to the vendored copy, or a pin bump: run this,
    /// then review the resulting diff line by line. Needs the pinned source
    /// exactly like `check` does, and writes nothing without it.
    WriteAllowlist(DriftArgs),
}

#[derive(clap::Args, Clone)]
pub(crate) struct DriftArgs {
    /// Repository root that a relative `--file`, `--allowlist` and `--source`
    /// are resolved against. Defaults to the current directory.
    #[arg(long, value_name = "PATH")]
    repo_root: Option<PathBuf>,

    /// The vendored file. Its leading comment block carries the
    /// `loom-vendor-pin` line.
    #[arg(long, value_name = "PATH", default_value = DEFAULT_VENDORED_PATH)]
    file: PathBuf,

    /// The allowlist for `--file`. Defaults to `<file>.allowlist`.
    #[arg(long, value_name = "PATH")]
    allowlist: Option<PathBuf>,

    /// Read the pinned source from this file instead of fetching it. Its
    /// sha256 must still be the pinned digest, so this changes the transport
    /// only — an offline or cached copy of the pin, never a way around it.
    #[arg(long, value_name = "PATH")]
    source: Option<PathBuf>,
}

impl VendoredDriftArgs {
    /// Never returns: prints the outcome and exits with its code.
    pub(crate) fn run(self) -> Result<()> {
        let (code, stdout, stderr) = self.evaluate(&mut fetch_pinned);
        print!("{stdout}");
        eprint!("{stderr}");
        std::process::exit(code);
    }

    fn evaluate(self, fetch: &mut dyn FnMut(&Pin) -> Result<Vec<u8>>) -> (i32, String, String) {
        let (write, args) = match self.command {
            VendoredDriftCommand::Check(args) => (false, args),
            VendoredDriftCommand::WriteAllowlist(args) => (true, args),
        };
        // A bare `.` adds a `./` prefix to every path in messages and in the
        // allowlist header; resolve it away rather than joining onto it.
        let root = args
            .repo_root
            .filter(|root| root.as_path() != Path::new("."))
            .unwrap_or_default();
        let label = args.file.to_string_lossy().to_string();
        let vendored_path = root.join(&args.file);
        let allowlist_path = args
            .allowlist
            .map(|p| root.join(p))
            .unwrap_or_else(|| allowlist_path_for(&vendored_path));
        let target = Target {
            vendored_path: &vendored_path,
            vendored_label: &label,
            allowlist_path: &allowlist_path,
        };
        let outcome = match &args.source {
            Some(path) => dispatch(write, &target, SourceSpec::File(&root.join(path)), fetch),
            None => dispatch(write, &target, SourceSpec::Fetch, fetch),
        };
        (outcome.exit_code(), outcome.stdout(), outcome.stderr())
    }
}

fn dispatch(
    write: bool,
    target: &Target<'_>,
    source: SourceSpec<'_>,
    fetch: &mut dyn FnMut(&Pin) -> Result<Vec<u8>>,
) -> Outcome {
    if write {
        write_allowlist(target, source, fetch)
    } else {
        check(target, source, fetch)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::expect_used)]

    use super::*;
    use crate::vendored_drift::{sha256_hex, EXIT_COULD_NOT_RUN, EXIT_DRIFT, EXIT_OK, PIN_MARKER};

    const SOURCE: &str = "# upstream\nfn() {\n    echo upstream\n}\n";

    fn vendored() -> String {
        format!(
            "# {PIN_MARKER} repo=example/source tag=v1 commit={} path=lib/g.sh sha256={}\nfn() {{\n    echo vendored\n}}\n",
            "a".repeat(40),
            sha256_hex(SOURCE.as_bytes())
        )
    }

    fn unreachable(_: &Pin) -> Result<Vec<u8>> {
        anyhow::bail!("no network in this test")
    }

    fn args(dir: &std::path::Path) -> DriftArgs {
        DriftArgs {
            repo_root: Some(dir.to_path_buf()),
            file: PathBuf::from("guard.sh"),
            allowlist: None,
            source: Some(PathBuf::from("source.sh")),
        }
    }

    #[test]
    fn check_resolves_paths_under_repo_root_and_maps_exit_codes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("source.sh"), SOURCE).unwrap();
        std::fs::write(dir.path().join("guard.sh"), vendored()).unwrap();
        let command = |write: bool| {
            if write {
                VendoredDriftCommand::WriteAllowlist(args(dir.path()))
            } else {
                VendoredDriftCommand::Check(args(dir.path()))
            }
        };

        let (code, _, stderr) = VendoredDriftArgs {
            command: command(false),
        }
        .evaluate(&mut unreachable);
        assert_eq!(code, EXIT_COULD_NOT_RUN);
        assert!(stderr.contains("allowlist"), "{stderr}");

        let (code, stdout, _) = VendoredDriftArgs {
            command: command(true),
        }
        .evaluate(&mut unreachable);
        assert_eq!(code, EXIT_OK, "{stdout}");
        assert!(dir.path().join("guard.sh.allowlist").exists());

        let (code, stdout, stderr) = VendoredDriftArgs {
            command: command(false),
        }
        .evaluate(&mut unreachable);
        assert_eq!(code, EXIT_OK, "{stderr}");
        assert!(
            stdout.starts_with(
                "vendored-drift: OK — guard.sh is within its allowlist against example/source@"
            ),
            "{stdout}"
        );
        assert!(stdout.contains("0 of 1 shared functions identical; allowlisted 1 modified"));

        std::fs::write(
            dir.path().join("guard.sh"),
            vendored().replace("echo vendored", "echo vendored twice"),
        )
        .unwrap();
        let (code, stdout, stderr) = VendoredDriftArgs {
            command: command(false),
        }
        .evaluate(&mut unreachable);
        assert_eq!(code, EXIT_DRIFT);
        assert_eq!(stdout, "");
        assert!(
            stderr.starts_with(
                "DRIFT: function \"fn\" (guard.sh:2) changed since it was allowlisted"
            ),
            "{stderr}"
        );
    }
}
