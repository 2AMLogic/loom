//! Host-configured seat environment: variables passed through by name, one
//! read-only secret file per seat class, and the repository and item a
//! session is working.
//!
//! One setting, `accounts.session.seatEnv`, read from the **machine-level
//! defaults file only** ([`crate::config_resolver::private_defaults_path`]).
//! No repository tier contributes: a repository's own configuration must not
//! choose which host file a session is pointed at, or which host variables
//! reach it.
//!
//! ```json
//! { "accounts": { "session": { "seatEnv": {
//!     "passthrough": ["EXAMPLE_SERVICE_URL"],
//!     "secretFile": {
//!       "variable": "EXAMPLE_SERVICE_KEY_FILE",
//!       "classes": {
//!         "codex":    "<secrets dir>/codex.key",
//!         "claude":   "<secrets dir>/claude.key",
//!         "opencode": "<secrets dir>/opencode.key"
//!       }
//!     }
//! } } } }
//! ```
//!
//! * **`passthrough`** names variables of the launcher's own environment. A
//!   host-native session inherits them as it always has; a seat container's
//!   exec forwards each one that is set, by name, so a value never reaches
//!   argv.
//! * **`secretFile`** gives each seat class (`codex`, `claude`, `opencode`)
//!   its own file. A host-native session gets `variable` set to its class's
//!   host path. A private-clone Codex seat gets its class's file bound
//!   read-only at [`IN_SEAT_PATH`] and `variable` set to that path. A class
//!   receives only its own file: a class with none configured has `variable`
//!   removed, never another class's path.
//! * While the block is present, a session working an issue or a pull request
//!   also gets [`REPO_ENV`] and [`ISSUE_ENV`].
//!
//! Every source must be a regular, owner-only file inside the one Loom-owned
//! directory ([`secrets_dir`]) and never under `~/.aws`. Only the path enters
//! an environment. This module never opens a secret file, so nothing here can
//! log its content.
//!
//! With no `seatEnv` block nothing in this module changes a launch.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Dotted path of the setting in the machine-level defaults file.
pub const CONFIG_KEY: &str = "accounts.session.seatEnv";

/// Overrides the Loom-owned secrets directory. Empty disables it, which
/// refuses every configured secret file.
pub const DIR_ENV: &str = "LOOM_SEAT_SECRETS_DIR";

/// Home-relative default of the secrets directory, beside the machine-level
/// defaults file.
pub(crate) const DEFAULT_DIR_REL: &str = ".local/share/loom/seat-secrets";

/// Where a seat container sees its class's secret file. Fixed, so the
/// variable a session reads is the same on every host and never a host path.
pub const IN_SEAT_PATH: &str = "/run/loom-seat/secret";

/// The repository (`owner/name`) a session is working.
pub const REPO_ENV: &str = "LOOM_REPO";
/// The issue or pull request number a session is working.
pub const ISSUE_ENV: &str = "LOOM_ISSUE";

/// A seat class: the unit a secret file is issued to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SeatClass {
    Codex,
    Claude,
    Opencode,
}

impl SeatClass {
    pub const ALL: [Self; 3] = [Self::Codex, Self::Claude, Self::Opencode];

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Opencode => "opencode",
        }
    }

    /// The class of a resolved runtime name. Any other runtime has no class
    /// and so is never handed a secret file.
    #[must_use]
    pub fn of_runtime(runtime: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|class| class.as_str() == runtime)
    }
}

/// The per-class secret files and the variable that names one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretFiles {
    pub variable: String,
    pub classes: BTreeMap<SeatClass, PathBuf>,
}

/// The parsed `accounts.session.seatEnv` block.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SeatEnvConfig {
    pub passthrough: Vec<String>,
    pub secret: Option<SecretFiles>,
}

/// What a seat container is created with for its class's secret file: the
/// checked host source, bound read-only at [`IN_SEAT_PATH`], and the variable
/// set to that path. Recorded with the seat so a recreation installs the same
/// bind and a validation expects it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretBind {
    pub source: PathBuf,
    pub variable: String,
}

impl SecretBind {
    /// Docker reopens a bind source on every start. A saved path must still
    /// be safe and resolve to itself, even if a parent has become a symlink
    /// to another class's directory within the secrets root.
    pub(crate) fn revalidate(&self) -> Result<()> {
        check_name(&self.variable, "secretFile.variable")?;
        crate::tokens_pool::session_mount_gate::check_mount_path(&self.source)?;
        let dir = secrets_dir().context("no seat secrets directory for the recorded bind")?;
        let real = checked_source_for(&dir, dirs::home_dir().as_deref(), &self.source, seat_uid())?;
        ensure!(
            real == self.source,
            "recorded seat secret file {} now resolves to a different path",
            self.source.display()
        );
        Ok(())
    }

    /// The `--mount` value of the read-only bind.
    #[must_use]
    pub fn mount_spec(&self) -> String {
        format!("type=bind,src={},dst={IN_SEAT_PATH},readonly", self.source.display())
    }

    /// The `--env` value: the in-seat path, never the host one.
    #[must_use]
    pub fn env_assignment(&self) -> String {
        format!("{}={IN_SEAT_PATH}", self.variable)
    }
}

/// Names Loom, its harnesses and the container engine own, plus cloud
/// credential variables. None may be passed through or used as the secret
/// file's variable: a host setting must not redirect a session's own state,
/// and a seat is not handed a cloud credential by name.
const RESERVED_PREFIXES: &[&str] = &[
    "LOOM_",
    "AWS_",
    "AZURE_",
    "GOOGLE_",
    "GCP_",
    "CLOUDSDK_",
    "GEMINI_",
    "ZAI_",
    "CODEX_",
    "CLAUDE_",
    "ANTHROPIC_",
    "OPENAI_",
    "OPENCODE_",
    "DOCKER_",
    "GIT_",
    "GH_",
    "CARGO_",
    "XDG_",
    "BASH_",
    "LD_",
    "DYLD_",
    "LUA_INIT_",
];
// Also cover credential names of providers without a reserved namespace.
const CREDENTIAL_SUFFIXES: &[&str] = &[
    "_API_KEY",
    "_SECRET",
    "_SECRET_KEY",
    "_ACCESS_KEY",
    "_PRIVATE_KEY",
    "_TOKEN",
    "_PASSWORD",
    "_CREDENTIALS",
];
// A shell, loader or interpreter can consume these before the adapter gets
// control. In particular, Bash sources the file named by BASH_ENV and can
// echo its contents in a startup diagnostic.
const RESERVED_NAMES: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "SHELL",
    "TMPDIR",
    "PWD",
    "ENV",
    "BASHOPTS",
    "SHELLOPTS",
    "CDPATH",
    "ZDOTDIR",
    "FPATH",
    "KSH_ENV",
    "INPUTRC",
    "PROMPT_COMMAND",
    "PS4",
    "HISTFILE",
    "PYTHONSTARTUP",
    "PYTHONPATH",
    "PYTHONHOME",
    "NODE_OPTIONS",
    "NODE_PATH",
    "PERL5OPT",
    "PERL5LIB",
    "RUBYOPT",
    "RUBYLIB",
    "LUA_INIT",
];

fn check_name(name: &str, what: &str) -> Result<()> {
    let mut chars = name.chars();
    let shaped = chars
        .next()
        .is_some_and(|c| c.is_ascii_uppercase() || c == '_')
        && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && name.len() <= 128;
    ensure!(
        shaped,
        "{CONFIG_KEY}.{what} {name:?} is not an environment variable name ([A-Z_][A-Z0-9_]*)"
    );
    ensure!(
        !RESERVED_NAMES.contains(&name)
            && !RESERVED_PREFIXES.iter().any(|p| name.starts_with(p))
            && !CREDENTIAL_SUFFIXES
                .iter()
                .any(|suffix| name.ends_with(suffix)),
        "{CONFIG_KEY}.{what} {name:?} is reserved: Loom, harness, engine, interpreter startup \
         and credential variables cannot be configured here"
    );
    Ok(())
}

/// Parse the block out of the machine-level defaults tree. `None` when the
/// block is absent, which is today's behaviour.
///
/// # Errors
/// The block is present but malformed. A launch then refuses instead of
/// running with part of a configuration.
pub fn parse(host_tier: &Value) -> Result<Option<SeatEnvConfig>> {
    let Some(block) = crate::config_resolver::get_path(host_tier, CONFIG_KEY) else {
        return Ok(None);
    };
    if block.is_null() {
        return Ok(None);
    }
    let Value::Object(map) = block else {
        bail!("{CONFIG_KEY} must be an object, got {block}");
    };
    for key in map.keys() {
        ensure!(
            key == "passthrough" || key == "secretFile",
            "{CONFIG_KEY} accepts only \"passthrough\" and \"secretFile\"; unexpected key {key:?}"
        );
    }
    let mut passthrough = Vec::new();
    match map.get("passthrough") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for item in items {
                let Value::String(name) = item else {
                    bail!("{CONFIG_KEY}.passthrough entries must be strings, got {item}");
                };
                check_name(name, "passthrough")?;
                if !passthrough.contains(name) {
                    passthrough.push(name.clone());
                }
            }
        }
        Some(other) => bail!("{CONFIG_KEY}.passthrough must be an array of names, got {other}"),
    }
    let secret = match map.get("secretFile") {
        None | Some(Value::Null) => None,
        Some(Value::Object(secret)) => Some(parse_secret(secret)?),
        Some(other) => bail!("{CONFIG_KEY}.secretFile must be an object, got {other}"),
    };
    if let Some(secret) = &secret {
        // Passed by name, the host's value for it (another class's path)
        // would reach the seat.
        ensure!(
            !passthrough.contains(&secret.variable),
            "{CONFIG_KEY}.passthrough must not list the secretFile variable {:?}",
            secret.variable
        );
    }
    Ok(Some(SeatEnvConfig {
        passthrough,
        secret,
    }))
}

fn parse_secret(map: &serde_json::Map<String, Value>) -> Result<SecretFiles> {
    for key in map.keys() {
        ensure!(
            key == "variable" || key == "classes",
            "{CONFIG_KEY}.secretFile accepts only \"variable\" and \"classes\"; unexpected key \
             {key:?}"
        );
    }
    let Some(Value::String(variable)) = map.get("variable") else {
        bail!("{CONFIG_KEY}.secretFile.variable must be a string");
    };
    check_name(variable, "secretFile.variable")?;
    let Some(Value::Object(entries)) = map.get("classes") else {
        bail!("{CONFIG_KEY}.secretFile.classes must be an object of class to file path");
    };
    let mut classes = BTreeMap::new();
    for (name, path) in entries {
        let class = SeatClass::ALL
            .into_iter()
            .find(|class| class.as_str() == name)
            .with_context(|| {
                format!(
                    "{CONFIG_KEY}.secretFile.classes has unknown seat class {name:?}; the classes \
                     are codex, claude and opencode"
                )
            })?;
        let Value::String(path) = path else {
            bail!("{CONFIG_KEY}.secretFile.classes.{name} must be a file path string");
        };
        ensure!(
            path.starts_with('/'),
            "{CONFIG_KEY}.secretFile.classes.{name} must be an absolute path"
        );
        classes.insert(class, PathBuf::from(path));
    }
    Ok(SecretFiles {
        variable: variable.clone(),
        classes,
    })
}

/// [`parse`] against the live machine-level defaults file.
///
/// # Errors
/// A missing or disabled tier contributes nothing. An unreadable or invalid
/// tier cannot be treated as an intentional removal of a seat's bind.
pub fn read_host() -> Result<Option<SeatEnvConfig>> {
    let Some(path) = crate::config_resolver::private_defaults_path() else {
        return Ok(None);
    };
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        // A dangling defaults symlink is a failed read, not an absent tier.
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && path
                    .symlink_metadata()
                    .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let tier: Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("cannot parse {}", path.display()))?;
    ensure!(tier.is_object(), "{} must contain a JSON object", path.display());
    for key in ["accounts", "accounts.session"] {
        if let Some(value) = crate::config_resolver::get_path(&tier, key) {
            ensure!(
                value.is_object() || value.is_null(),
                "{key} in {} must be an object",
                path.display()
            );
        }
    }
    parse(&tier)
}

/// The one Loom-owned directory a secret file may live in: [`DIR_ENV`], else
/// `~/.local/share/loom/seat-secrets`. `None` when the override is empty or
/// there is no home directory.
///
/// The home default is refused under `cfg(test)`, as the machine-level
/// defaults path is, so a unit test never reads an operator's directory.
#[must_use]
pub fn secrets_dir() -> Option<PathBuf> {
    if let Ok(value) = std::env::var(DIR_ENV) {
        return (!value.is_empty()).then(|| PathBuf::from(value));
    }
    #[cfg(test)]
    {
        None
    }
    #[cfg(not(test))]
    {
        dirs::home_dir().map(|home| home.join(DEFAULT_DIR_REL))
    }
}

fn host_uid() -> u32 {
    // SAFETY: geteuid has no arguments or preconditions.
    unsafe { libc::geteuid() }
}

/// Linux bind mounts preserve numeric ownership. Docker Desktop shares
/// files through the host account instead.
fn seat_uid() -> u32 {
    if cfg!(target_os = "linux") {
        1000
    } else {
        host_uid()
    }
}

/// Prove `source` is a file a host-native seat may be pointed at, and return its
/// canonical path. Never opens the file.
///
/// Refused: a relative path or one with `..`; anything under `home`'s `.aws`,
/// as written or once resolved; a path that is not a regular file (a symlink,
/// a directory, a missing file); a path that resolves outside `dir` or in a
/// checkout; a non-private directory or a file not private to its consumer.
///
/// # Errors
/// Any of the refusals above. The message names the path, never its content.
pub fn checked_source(dir: &Path, home: Option<&Path>, source: &Path) -> Result<PathBuf> {
    checked_source_for(dir, home, source, host_uid())
}

fn checked_source_for(dir: &Path, home: Option<&Path>, source: &Path, uid: u32) -> Result<PathBuf> {
    use std::os::unix::fs::MetadataExt;

    let shown = source.display();
    ensure!(
        source.is_absolute()
            && !source
                .components()
                .any(|c| matches!(c, Component::ParentDir)),
        "seat secret file {shown} must be an absolute path without `..`"
    );
    let aws = home.map(|home| home.join(".aws"));
    let under_aws = |path: &Path| {
        aws.as_ref().is_some_and(|aws| {
            path.starts_with(aws) || aws.canonicalize().is_ok_and(|real| path.starts_with(real))
        })
    };
    ensure!(
        !under_aws(source),
        "seat secret file {shown} is under ~/.aws; a cloud credential is never handed to a seat"
    );
    let meta = std::fs::symlink_metadata(source)
        .with_context(|| format!("seat secret file {shown} cannot be read"))?;
    ensure!(
        meta.file_type().is_file(),
        "seat secret file {shown} is not a regular file (a symlink or directory is refused)"
    );
    let real_dir = dir
        .canonicalize()
        .with_context(|| format!("seat secrets directory {} cannot be resolved", dir.display()))?;
    let real = source
        .canonicalize()
        .with_context(|| format!("seat secret file {shown} cannot be resolved"))?;
    ensure!(
        real.starts_with(&real_dir) && real != real_dir,
        "seat secret file {shown} is outside the seat secrets directory {}",
        dir.display()
    );
    ensure!(
        !under_aws(&real),
        "seat secret file {shown} resolves under ~/.aws; a cloud credential is never handed to a \
         seat"
    );
    ensure!(
        !crate::tokens_pool::paths::is_inside_git_worktree(&real),
        "seat secret file {shown} is inside a git worktree"
    );
    for parent in real
        .ancestors()
        .skip(1)
        .take_while(|p| p.starts_with(&real_dir))
    {
        let metadata = parent.symlink_metadata()?;
        ensure!(
            metadata.is_dir() && metadata.uid() == host_uid() && metadata.mode() & 0o7777 == 0o700,
            "seat secrets directory {} must be owned by the launcher with mode 0700",
            parent.display()
        );
    }
    let mode = meta.mode() & 0o7777;
    ensure!(
        matches!(mode, 0o600 | 0o400),
        "seat secret file {shown} has mode {mode:04o}; it must be readable by its owner only \
         (0600 or 0400)"
    );
    ensure!(meta.uid() == uid, "seat secret file {shown} must be owned by uid {uid}");
    Ok(real)
}

impl SeatEnvConfig {
    /// The checked host file of `class`, or `None` when the class has none.
    fn class_source(
        &self,
        class: Option<SeatClass>,
        dir: Option<&Path>,
        home: Option<&Path>,
        uid: u32,
    ) -> Result<Option<(&str, PathBuf)>> {
        let Some(secret) = &self.secret else {
            return Ok(None);
        };
        let Some(source) = class.and_then(|class| secret.classes.get(&class)) else {
            return Ok(None);
        };
        let dir = dir.with_context(|| {
            format!("{CONFIG_KEY}.secretFile is configured but there is no seat secrets directory")
        })?;
        Ok(Some((&secret.variable, checked_source_for(dir, home, source, uid)?)))
    }

    /// What a **host-native** session of `class` is launched with: the
    /// secret variable set to the class's own host path, or removed when the
    /// class has no file, so an inherited value can never name another
    /// class's file. Empty when no secret file is configured at all.
    ///
    /// # Errors
    /// The class's file is refused by [`checked_source`].
    pub fn host_plan(
        &self,
        class: Option<SeatClass>,
        dir: Option<&Path>,
        home: Option<&Path>,
    ) -> Result<Vec<(String, Option<PathBuf>)>> {
        let Some(secret) = &self.secret else {
            return Ok(Vec::new());
        };
        let path = self
            .class_source(class, dir, home, host_uid())?
            .map(|(_, path)| path);
        Ok(vec![(secret.variable.clone(), path)])
    }

    /// What a **seat container** of `class` is created with, or `None` when
    /// the class has no file.
    ///
    /// # Errors
    /// The class's file is refused by [`checked_source`].
    pub fn container_bind(
        &self,
        class: SeatClass,
        dir: Option<&Path>,
        home: Option<&Path>,
    ) -> Result<Option<SecretBind>> {
        let Some((variable, source)) = self.class_source(Some(class), dir, home, seat_uid())?
        else {
            return Ok(None);
        };
        crate::tokens_pool::session_mount_gate::check_mount_path(&source)?;
        Ok(Some(SecretBind {
            source,
            variable: variable.to_owned(),
        }))
    }

    /// The bare names a seat container's exec forwards from the launcher's
    /// environment: each configured passthrough name and the two scope
    /// variables, when `is_set`. The secret variable is never among them: in
    /// a container it is set at creation, to the in-seat path.
    #[must_use]
    pub fn exec_names(&self, is_set: impl Fn(&str) -> bool) -> Vec<String> {
        self.passthrough
            .iter()
            .map(String::as_str)
            .chain([REPO_ENV, ISSUE_ENV])
            .filter(|name| self.secret.as_ref().is_none_or(|s| s.variable != *name))
            .filter(|name| is_set(name))
            .map(str::to_owned)
            .collect()
    }
}

/// Add [`SeatEnvConfig::exec_names`] to `env` without repeating a name the
/// caller already forwards, bare or assigned.
pub fn extend_exec_env_with(
    config: &SeatEnvConfig,
    env: &mut Vec<String>,
    is_set: impl Fn(&str) -> bool,
) {
    for name in config.exec_names(is_set) {
        let taken = env
            .iter()
            .any(|entry| entry.split_once('=').map_or(entry.as_str(), |(key, _)| key) == name);
        if !taken {
            env.push(name);
        }
    }
}

/// [`extend_exec_env_with`] for the live host configuration and this
/// process's environment. A malformed block forwards nothing and says so
/// once on stderr: the exec itself is not this setting's to refuse.
pub fn extend_exec_env(env: &mut Vec<String>) {
    if let Some(config) = exec_config() {
        extend_exec_env_with(&config, env, is_set);
    }
}

fn is_set(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| !value.is_empty())
}

fn exec_config() -> Option<SeatEnvConfig> {
    read_host().unwrap_or_else(|error| {
        eprintln!("seat environment not forwarded: {error:#}");
        None
    })
}

/// Both private job paths know the selected clone at exec time. Prefer
/// that authoritative repository over any launcher guess or parent scope.
/// Keep values on the Docker child and pass only bare names in argv.
pub(crate) fn extend_job_env(
    exec: &mut crate::session_exec::HostArgs,
    repository: &str,
    issue: Option<u64>,
) {
    let Some(config) = exec_config() else { return };
    let scope = issue.filter(|n| *n > 0).and_then(|issue| {
        Some((crate::tokens_pool::private_workspace::clone_owner_name(repository)?, issue))
    });
    extend_exec_env_with(&config, &mut exec.env, |name| match name {
        REPO_ENV | ISSUE_ENV => scope.is_some(),
        _ => is_set(name),
    });
    if let Some((repo, issue)) = scope {
        exec.child_env.extend([
            (REPO_ENV.into(), repo),
            (ISSUE_ENV.into(), issue.to_string()),
        ]);
    }
}

/// Keep the item's source until we can pair it with the right repository.
#[derive(Debug, PartialEq, Eq)]
enum LaunchItem {
    Prompt(u32),
    Context(u32),
}

/// The item a launch is working, from the facts the launch carries, the
/// launch's own first: its role prompt when that names exactly one target
/// (`/loom:builder 42`, `/loom:champion --pr 7`), then the daemon's step id
/// (`step-<role>-<item>-<ts>`), the sweep's claim marker, and last an
/// inherited [`ISSUE_ENV`]. The prompt leads because a session working one
/// item launches workers on others (a sweep on an issue runs a Judge on its
/// pull request), and each worker's variable must name its own. A prompt
/// naming several items names no single one.
#[must_use]
fn launch_item(
    inherited: Option<&str>,
    step_id: Option<&str>,
    claim_owned: Option<&str>,
    prompt: Option<&str>,
) -> Option<LaunchItem> {
    let number = |text: &str| text.trim().parse::<u32>().ok().filter(|n| *n > 0);
    if let Some(rest) = prompt.and_then(|p| p.trim_start().strip_prefix("/loom:")) {
        let mut args = rest.split_whitespace();
        let role = args.next()?;
        let sweep = role == "sweep";
        let mut item = None;
        while let Some(token) = args.next() {
            // The daemon appends a grant description, which can mention
            // other numbers, after the targeted Doctor invocation.
            if role == "doctor" && token == "--cycle-grant" {
                break;
            }
            // Strip option operands before counting positional issues/PRs.
            // In particular the daemon appends both the claim and a stacked
            // parent to an issue sweep. Neither is a second target.
            if matches!(
                token,
                "--builders-per-wave"
                    | "--claim-owned"
                    | "--depends-on"
                    | "--max-ticks"
                    | "--interval"
                    | "--until"
            ) {
                args.next();
                continue;
            }
            if token.starts_with("--") {
                continue;
            }
            if let Some(n) = number(token.trim_start_matches('#')) {
                if item.is_some_and(|first| first != n) {
                    return None; // Explicit set: never fall back to the parent.
                }
                item = Some(n);
            } else if sweep {
                return None; // "all" or a search description, not an explicit target.
            }
        }
        if sweep || item.is_some() {
            return item.map(LaunchItem::Prompt);
        }
    }
    step_id
        .and_then(crate::step_role::StepRole::parse_sweep_id)
        .map(|(_, item)| item)
        .filter(|n| *n > 0)
        .or_else(|| claim_owned.and_then(number))
        .or_else(|| inherited.and_then(number))
        .map(LaunchItem::Context)
}

/// The `-p` / `--prompt` value of a worker argv, in either spelling.
fn prompt_arg(args: &[std::ffi::OsString]) -> Option<&str> {
    let mut args = args.iter().map(|arg| arg.to_str());
    while let Some(arg) = args.next() {
        let arg = arg?;
        if arg == "-p" || arg == "--prompt" {
            return args.next().flatten();
        }
        if let Some(value) = arg.strip_prefix("--prompt=") {
            return Some(value);
        }
    }
    None
}

/// Set [`REPO_ENV`] and [`ISSUE_ENV`] on a launch that works one item.
/// A prompted item belongs to this checkout first. An item inferred from
/// the launch context keeps that context's repository when available.
fn apply_scope(
    command: &mut Command,
    origin: impl FnOnce() -> Option<String>,
    item: Option<LaunchItem>,
    inherited_repo: Option<&str>,
) {
    command.env_remove(REPO_ENV).env_remove(ISSUE_ENV);
    let inherited = || {
        inherited_repo
            .map(str::trim)
            .filter(|repo| !repo.is_empty())
            .map(str::to_owned)
    };
    let (issue, repo) = match item {
        Some(LaunchItem::Prompt(n)) => (n, origin().or_else(inherited)),
        Some(LaunchItem::Context(n)) => (n, inherited().or_else(origin)),
        None => return,
    };
    let Some(repo) =
        repo.filter(|repo| repo.split('/').filter(|part| !part.is_empty()).count() == 2)
    else {
        return;
    };
    command
        .env(REPO_ENV, repo)
        .env(ISSUE_ENV, issue.to_string());
}

/// Apply a host-native plan to a launch.
pub fn apply_host_plan(command: &mut Command, plan: Vec<(String, Option<PathBuf>)>) {
    for (variable, path) in plan {
        match path {
            Some(path) => command.env(variable, path),
            None => command.env_remove(variable),
        };
    }
}

/// The facts of one launch that [`plan_launch`] reads, gathered by the
/// caller so the plan itself touches no process state.
#[derive(Debug, Default, Clone, Copy)]
pub struct LaunchFacts<'a> {
    /// An inherited [`ISSUE_ENV`].
    pub inherited_issue: Option<&'a str>,
    /// The daemon's step id (`LOOM_DAEMON_ITEM_ID`).
    pub step_id: Option<&'a str>,
    /// The sweep's claim marker (`LOOM_SWEEP_CLAIM_OWNED`).
    pub claim_owned: Option<&'a str>,
    /// An inherited [`REPO_ENV`].
    pub inherited_repo: Option<&'a str>,
    /// The seat secrets directory ([`secrets_dir`]).
    pub secrets_dir: Option<&'a Path>,
    /// The launcher's home directory, for the `~/.aws` refusal.
    pub home: Option<&'a Path>,
}

/// Everything a worker launch gets from the host configuration: the item
/// scope always, and the class's host secret path when the session runs on
/// the host itself (`host_native`). A launch that is re-executed inside a
/// container, or handed to a seat container's exec, passes `false`: a host
/// path means nothing there, and the seat's own bind sets the variable.
///
/// # Errors
/// The class's file is refused. The launch must refuse: running without the
/// configured file would send the session out unable to do what the host set
/// it up for, and silently.
pub fn plan_launch(
    config: &SeatEnvConfig,
    command: &mut Command,
    runtime: &str,
    args: &[std::ffi::OsString],
    host_native: bool,
    facts: &LaunchFacts<'_>,
    repo: impl FnOnce() -> Option<String>,
) -> Result<()> {
    let item =
        launch_item(facts.inherited_issue, facts.step_id, facts.claim_owned, prompt_arg(args));
    apply_scope(command, repo, item, facts.inherited_repo);
    if host_native {
        let plan =
            config.host_plan(SeatClass::of_runtime(runtime), facts.secrets_dir, facts.home)?;
        apply_host_plan(command, plan);
    }
    Ok(())
}

/// [`plan_launch`] for the live host configuration and this process's
/// environment. Does nothing without the `seatEnv` block.
///
/// # Errors
/// The block is malformed, or as [`plan_launch`].
pub fn apply_to_launch(
    command: &mut Command,
    root: &Path,
    runtime: &str,
    args: &[std::ffi::OsString],
    host_native: bool,
) -> Result<()> {
    let Some(config) = read_host()? else {
        return Ok(());
    };
    apply_config(&config, command, root, runtime, args, host_native)
}

/// tmux keeps a server environment that can predate the launcher. Explicitly
/// carry passthrough variables (including removals) into its first pane.
pub(crate) fn claude_pane(root: &Path, prompt: &str) -> Result<Vec<(String, Option<String>)>> {
    let Some(config) = read_host()? else {
        return Ok(Vec::new());
    };
    let mut command = Command::new("claude");
    apply_config(&config, &mut command, root, "claude", &["-p".into(), prompt.into()], true)?;
    for name in &config.passthrough {
        match std::env::var_os(name) {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    command
        .get_envs()
        .map(|(key, value)| {
            let name = key.to_str().context("invalid seat variable name")?;
            let value = value
                .map(|v| v.to_str().context("seat variable is not UTF-8"))
                .transpose()?;
            Ok((name.to_owned(), value.map(str::to_owned)))
        })
        .collect()
}

fn apply_config(
    config: &SeatEnvConfig,
    command: &mut Command,
    root: &Path,
    runtime: &str,
    args: &[std::ffi::OsString],
    host_native: bool,
) -> Result<()> {
    let var = |name: &str| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
    };
    let (issue, step, claim, repo) = (
        var(ISSUE_ENV),
        var(crate::roll_pause::ITEM_ENV),
        var("LOOM_SWEEP_CLAIM_OWNED"),
        var(REPO_ENV),
    );
    let (dir, home) = (secrets_dir(), dirs::home_dir());
    let facts = LaunchFacts {
        inherited_issue: issue.as_deref(),
        step_id: step.as_deref(),
        claim_owned: claim.as_deref(),
        inherited_repo: repo.as_deref(),
        secrets_dir: dir.as_deref(),
        home: home.as_deref(),
    };
    plan_launch(config, command, runtime, args, host_native, &facts, || origin_repo(root))
}

/// `owner/name` of `root`'s `origin` remote, on any forge host.
fn origin_repo(root: &Path) -> Option<String> {
    let url = crate::git_utils::origin_url_bounded(root, crate::cmd_out::DEFAULT_TIMEOUT)?;
    crate::forge_cmd::parse_remote_url(&url)
        .map(|(_, repo)| repo)
        .or_else(|| crate::tokens_pool::private_workspace::clone_owner_name(&url))
}

#[cfg(test)]
#[path = "seat_env_tests.rs"]
mod tests;
