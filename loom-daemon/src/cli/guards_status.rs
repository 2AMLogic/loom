//! `loom-daemon guards status` (Issue #10434): effective guard configuration
//! with its source, hook wiring, decision-log summary, and misconfiguration
//! warnings. Argument parsing and rendering only; the logic is
//! [`crate::guards_status`]. Always exits 0 (it is a diagnostic).
//!
//! `guards verdict` (epic #17177) journals one `guard.verdict` span for the
//! generic guard's ask/deny; the logic is [`crate::guard_verdict`].

use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::Result;

use crate::guards_status::{self, Inputs, DEFAULT_ASK_THRESHOLD};

#[derive(clap::Subcommand)]
pub enum GuardsCommand {
    /// Show every guard category's effective value and source (env, config or
    /// default), hook wiring in repo and `~/.claude` settings, a per-rule
    /// ask/deny summary of the decision log, and warnings for known
    /// misconfigurations.
    Status(StatusArgs),
    /// The `loom:remote-fleet-exec` hook classifier (#11568): exit 1 and print
    /// `ASK [remote-fleet-exec]: …` when the command runs a destructive (or
    /// unresolvable) remote payload on, or pushes files onto, a fleet host;
    /// exit 0 otherwise, or when `guards.remoteFleetExec=false`.
    RemoteExec(RemoteExecArgs),
    /// Record one ask or deny from the generic destructive-command guard as a
    /// `guard.verdict` span (epic #17177). Reads the command on stdin (hashed,
    /// never stored) and appends the span to the execution's trace journal
    /// (`LOOM_TRACE_CONTEXT_FILE` + `LOOM_TRACEPARENT`). Silent, and always
    /// exits 0: with no traced execution it records nothing.
    Verdict(VerdictArgs),
    /// Read Cargo TOML and resolve build.target-dir, including config includes.
    /// Used by the vendored guard.
    CargoTargetDir(CargoTargetDirArgs),
}

#[derive(clap::Args)]
pub struct CargoTargetDirArgs {
    /// Read the named config file. Report the resolved target and its source
    /// file, separated by a unit separator.
    #[arg(long, conflicts_with = "cwd")]
    file: Option<PathBuf>,

    /// Resolve an inline --config document on stdin relative to this cwd.
    #[arg(long)]
    cwd: Option<PathBuf>,

    /// Preview a literal replacement using stdin. With --cwd, stdin carries
    /// the inline config, a unit separator, and the replacement document.
    #[arg(long)]
    replacement_path: Option<PathBuf>,
}

#[derive(clap::Args)]
pub struct VerdictArgs {
    /// The guard's decision.
    #[arg(long, value_enum)]
    verdict: crate::guard_verdict::Verdict,

    /// The guard's rule tag (the second argument of its deny/ask helper).
    #[arg(
        long,
        value_name = "TAG",
        default_value = "",
        allow_hyphen_values = true
    )]
    rule: String,
}

#[derive(clap::Args)]
pub struct RemoteExecArgs {
    /// The Bash command to classify (as the hook masked it).
    #[arg(long, value_name = "COMMAND")]
    for_command: String,

    /// The tool call's working directory: relative script paths resolve
    /// here, and config is read from here. Defaults to the current directory.
    #[arg(long, value_name = "PATH")]
    cwd: Option<PathBuf>,
}

#[derive(clap::Args)]
pub struct StatusArgs {
    /// Repository root. Defaults to the Git root of the current directory,
    /// or the current directory outside a worktree.
    #[arg(long, value_name = "PATH")]
    repo: Option<PathBuf>,

    /// Emit the report as JSON.
    #[arg(long)]
    json: bool,

    /// Asks within 7 days before suggesting the toggle.
    #[arg(long, value_name = "N", default_value_t = DEFAULT_ASK_THRESHOLD)]
    ask_threshold: usize,
}

impl GuardsCommand {
    pub fn run(self) -> Result<()> {
        match self {
            GuardsCommand::Status(args) => args.run(),
            GuardsCommand::Verdict(args) => {
                crate::guard_verdict::record_process(args.verdict, &args.rule);
                Ok(())
            }
            GuardsCommand::CargoTargetDir(args) => args.run(),
            GuardsCommand::RemoteExec(args) => {
                let cwd = args
                    .cwd
                    .filter(|p| p.is_dir())
                    .or_else(|| std::env::current_dir().ok())
                    .unwrap_or_else(|| PathBuf::from("."));
                if let Some(reason) =
                    crate::remote_fleet_exec::check_process(&args.for_command, &cwd)
                {
                    println!("{reason}");
                    std::process::exit(1);
                }
                Ok(())
            }
        }
    }
}

fn parse_cargo_toml(config: &str) -> Result<toml::Table> {
    config
        .strip_prefix('\u{feff}')
        .unwrap_or(config)
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid Cargo TOML"))
}

fn cargo_target_dir(config: &toml::Table) -> Result<Option<&str>> {
    let Some(target) = config
        .get("build")
        .and_then(|build| build.get("target-dir"))
    else {
        return Ok(None);
    };
    let target = target
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Cargo build.target-dir must be a string"))?;
    validate_record_field(target)?;
    Ok(Some(if target.is_empty() { "." } else { target }))
}

fn validate_record_field(value: &str) -> Result<()> {
    anyhow::ensure!(
        !value.contains(['\0', '\n', '\r', '\x1f']),
        "Cargo config path cannot be passed to the guard's path scan"
    );
    Ok(())
}

struct CargoTarget {
    path: PathBuf,
    source: Option<PathBuf>,
}

#[derive(Default)]
struct CargoConfigResolver<'a> {
    replacement: Option<(&'a Path, &'a str)>,
    active: HashSet<PathBuf>,
}

// Resolve the destination of a successful creation, including a config
// symlink whose final target does not exist yet. Existing parent directories
// must resolve, and a symlink cycle can never establish a replacement.
fn missing_file_identity(path: &Path) -> Option<PathBuf> {
    let mut path = path.to_path_buf();
    let mut seen = HashSet::new();
    loop {
        let parent = path.parent()?.canonicalize().ok()?;
        let file = parent.join(path.file_name()?);
        if !seen.insert(file.clone()) {
            return None;
        }
        match fs::read_link(&file) {
            Ok(link) => path = parent.join(link),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Some(file),
            Err(_) => return None,
        }
    }
}

impl CargoConfigResolver<'_> {
    fn file_target(&mut self, path: &Path, optional: bool) -> Result<Option<CargoTarget>> {
        let path = crate::session_scratch::lexical_normalize(path);
        // The file may be new when a literal printf creates it. Its parent
        // must exist for that successful write; compare the physical path.
        let identity = match path.canonicalize() {
            Ok(path) => path,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                match self.replacement.and_then(|(replacement, _)| {
                    missing_file_identity(&path).filter(|path| path == replacement)
                }) {
                    Some(path) => path,
                    None if optional => return Ok(None),
                    None => return Err(err.into()),
                }
            }
            Err(err) => return Err(err.into()),
        };
        let contents = match self.replacement {
            Some((replacement, contents)) if identity == replacement => contents.to_owned(),
            _ => {
                anyhow::ensure!(path.is_file(), "Cargo config is not a regular file");
                fs::read_to_string(&path)?
            }
        };
        anyhow::ensure!(self.active.insert(identity.clone()), "Cargo config include cycle");
        let directory = path.parent().unwrap_or(Path::new("/"));
        let base = directory.parent().unwrap_or(directory);
        let result = self.document_target(&contents, Some(&path), directory, base);
        self.active.remove(&identity);
        result
    }

    fn document_target(
        &mut self,
        contents: &str,
        source: Option<&Path>,
        directory: &Path,
        base: &Path,
    ) -> Result<Option<CargoTarget>> {
        let config = parse_cargo_toml(contents)?;
        let mut target = None;
        if let Some(includes) = config.get("include") {
            let includes = includes
                .as_array()
                .ok_or_else(|| anyhow::anyhow!("Cargo config include must be an array"))?;
            // Cargo merges includes in order, then overlays the containing
            // document. Each relative target is anchored to its own file.
            for include in includes {
                let (path, optional) = match include {
                    toml::Value::String(path) => (path.as_str(), false),
                    toml::Value::Table(table) => {
                        let path = table
                            .get("path")
                            .and_then(toml::Value::as_str)
                            .ok_or_else(|| anyhow::anyhow!("invalid Cargo config include path"))?;
                        let optional = match table.get("optional") {
                            None => false,
                            Some(toml::Value::Boolean(value)) => *value,
                            Some(_) => anyhow::bail!("invalid Cargo config include optional value"),
                        };
                        (path, optional)
                    }
                    _ => anyhow::bail!("invalid Cargo config include"),
                };
                validate_record_field(path)?;
                anyhow::ensure!(path.ends_with(".toml"), "Cargo config include must end in .toml");
                if let Some(included) = self.file_target(&directory.join(path), optional)? {
                    target = Some(included);
                }
            }
        }
        if let Some(value) = cargo_target_dir(&config)? {
            target = Some(CargoTarget {
                path: base.join(value),
                source: source.map(Path::to_path_buf),
            });
        }
        Ok(target)
    }
}

impl CargoTargetDirArgs {
    fn run(self) -> Result<()> {
        let contents = if self.file.is_none() || self.replacement_path.is_some() {
            io::read_to_string(io::stdin().lock())?
        } else {
            String::new()
        };
        let (config, replacement_doc) = if self.replacement_path.is_some() && self.cwd.is_some() {
            contents
                .split_once('\x1f')
                .ok_or_else(|| anyhow::anyhow!("missing Cargo replacement document"))?
        } else {
            (contents.as_str(), contents.as_str())
        };
        anyhow::ensure!(
            self.replacement_path.is_none() || self.file.is_some() || self.cwd.is_some(),
            "Cargo replacement requires a config file or cwd"
        );
        let mut resolver = CargoConfigResolver {
            replacement: self
                .replacement_path
                .as_deref()
                .map(|path| (path, replacement_doc)),
            ..Default::default()
        };
        let target = if let Some(file) = self.file {
            resolver.file_target(&std::path::absolute(file)?, false)?
        } else if let Some(cwd) = self.cwd {
            resolver.document_target(config, None, &cwd, &cwd)?
        } else {
            // Preserve the stdin-only verb used by older guard versions.
            if let Some(target) = cargo_target_dir(&parse_cargo_toml(&contents)?)? {
                println!("{target}");
            }
            return Ok(());
        };
        if let Some(target) = target {
            let path = target
                .path
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("invalid Cargo target path"))?;
            let source = target
                .source
                .as_deref()
                .unwrap_or(Path::new(""))
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("invalid Cargo config path"))?;
            validate_record_field(path)?;
            validate_record_field(source)?;
            println!("{path}\x1f{source}");
        }
        Ok(())
    }
}

impl StatusArgs {
    fn run(self) -> Result<()> {
        let directory = self
            .repo
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let inputs = Inputs {
            git_root: crate::session_scratch::repo_root_for(&directory),
            directory,
            home: std::env::var_os("HOME").map(PathBuf::from),
            now: chrono::Utc::now(),
            ask_threshold: self.ask_threshold,
            log_path: std::env::var_os("LOOM_GUARD_DECISION_LOG_FILE").map(PathBuf::from),
            inherited_scratch_root: std::env::var_os(crate::session_scratch::ROOT_ENV),
            scratch_free_gb: None,
        };
        let report = guards_status::collect(&inputs);
        if self.json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            print!("{}", guards_status::render(&report));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{cargo_target_dir, parse_cargo_toml, CargoConfigResolver};
    use std::fs;

    fn target(config: &str) -> anyhow::Result<Option<String>> {
        Ok(cargo_target_dir(&parse_cargo_toml(config)?)?.map(str::to_owned))
    }

    #[test]
    fn cargo_target_dir_reads_toml_keys_and_values() {
        for config in [
            "[build]\ntarget-dir = 'some path'",
            "\u{feff}[build]\ntarget-dir = 'some path'",
            "[\"build\"]\n\"target-dir\" = 'some path'",
            "'build'.\"target-dir\" = 'some path'",
            r#"build = { "target\u002ddir" = "some\u0020path" }"#,
        ] {
            assert_eq!(target(config).unwrap().as_deref(), Some("some path"));
        }
        assert_eq!(target("[alias]\ntarget-dir = 'elsewhere'").unwrap(), None);
        assert_eq!(target("build.target-dir = ''").unwrap().as_deref(), Some("."));
        assert!(target("build.target-dir = 10").is_err());
        assert!(target("build.target-dir = '").is_err());
    }

    #[test]
    fn cargo_config_resolves_includes_in_order_with_their_own_path_base() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let cargo = root.join(".cargo");
        let nested = cargo.join("nested");
        fs::create_dir_all(&nested).unwrap();
        let main = cargo.join("config.toml");
        let included = nested.join("output.toml");
        fs::write(cargo.join("first.toml"), "build.target-dir = 'first'").unwrap();
        fs::write(&included, "\u{feff}build.target-dir = 'nested target'").unwrap();
        fs::write(cargo.join("chain.toml"), "include = ['nested/output.toml']").unwrap();
        fs::write(&main, "include = ['first.toml', 'chain.toml']").unwrap();

        let mut resolver = CargoConfigResolver::default();
        let target = resolver.file_target(&main, false).unwrap().unwrap();
        assert_eq!(target.path, cargo.join("nested target"));
        assert_eq!(target.source.as_deref(), Some(included.as_path()));

        fs::write(
            &main,
            "include = ['first.toml', 'chain.toml']\n[build]\njobs = 1\ntarget-dir = 'local'",
        )
        .unwrap();
        let target = resolver.file_target(&main, false).unwrap().unwrap();
        assert_eq!(target.path, root.join("local"));
        assert_eq!(target.source.as_deref(), Some(main.as_path()));
    }

    #[test]
    fn cargo_config_resolves_a_complete_preview_even_for_an_included_file() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let cargo = root.join(".cargo");
        fs::create_dir(&cargo).unwrap();
        let main = cargo.join("config.toml");
        let output = cargo.join("output.toml");
        fs::write(&main, "include = ['output.toml']").unwrap();
        // The preview creates the included file without touching the real
        // filesystem. A multi-key, inline-table document is parsed normally.
        let mut resolver = CargoConfigResolver {
            replacement: Some((&output, "build = { jobs = 1, target-dir = 'target' }")),
            ..Default::default()
        };
        let target = resolver.file_target(&main, false).unwrap().unwrap();
        assert_eq!(target.path, root.join("target"));
        assert_eq!(target.source.as_deref(), Some(output.as_path()));
        assert!(!output.exists());

        fs::write(&output, "build.target-dir = '/dev/shm/old'").unwrap();
        let target = resolver.file_target(&main, false).unwrap().unwrap();
        assert_eq!(target.path, root.join("target"));
    }

    #[cfg(unix)]
    #[test]
    fn cargo_config_preview_resolves_a_dangling_config_symlink() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let cargo = root.join(".cargo");
        fs::create_dir(&cargo).unwrap();
        let main = cargo.join("config.toml");
        let destination = root.join("new.toml");
        std::os::unix::fs::symlink("../new.toml", &main).unwrap();
        let mut resolver = CargoConfigResolver {
            replacement: Some((&destination, "[build]\ntarget-dir = 'target'\njobs = 1")),
            ..Default::default()
        };
        let target = resolver.file_target(&main, false).unwrap().unwrap();
        assert_eq!(target.path, root.join("target"));
        assert_eq!(target.source.as_deref(), Some(main.as_path()));
    }

    #[test]
    fn cargo_config_only_skips_missing_optional_includes() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let main = root.join("config.toml");
        fs::write(
            &main,
            "include = [{ path = 'missing.toml', optional = true }]\nbuild.target-dir = 'target'",
        )
        .unwrap();
        let mut resolver = CargoConfigResolver::default();
        assert!(resolver.file_target(&main, false).unwrap().is_some());

        for config in [
            "include = ['missing.toml']",
            "include = ['config.toml']",
            "include = [{ path = 'missing.toml', optional = 'yes' }]",
        ] {
            fs::write(&main, config).unwrap();
            assert!(CargoConfigResolver::default()
                .file_target(&main, false)
                .is_err());
        }
    }
}
