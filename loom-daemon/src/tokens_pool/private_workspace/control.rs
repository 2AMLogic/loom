//! Supported v1 control surface: local tools in the owned clone only.
//! Config sources: https://learn.chatgpt.com/docs/config-file/config-basic
//! and https://learn.chatgpt.com/docs/config-file/config-advanced (2026-09-24).
use super::*;

/// Every sandbox mode Codex defines. `codex exec` takes the mode on `-s`;
/// `codex exec resume` takes no `-s`, so `spawn-codex.sh` carries the
/// session's mode on `-c sandbox_mode="<mode>"` instead (#10830).
const SANDBOX_MODES: [&str; 3] = ["read-only", "workspace-write", "danger-full-access"];

fn audit_file(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_file() || metadata.len() > 65536 {
        bail!("private Codex configuration must be a regular file below 64 KiB");
    }
    let value: toml::Value = toml::from_str(&std::fs::read_to_string(path)?)?;
    audit_value(&value)
}

fn audit_value(value: &toml::Value) -> Result<()> {
    if let Some(table) = value.as_table() {
        for (key, child) in table {
            if [
                "mcp_servers",
                "plugins",
                "marketplaces",
                "config_file",
                "profile",
                "profiles",
            ]
            .contains(&key.as_str())
                && child.as_table().is_none_or(|t| !t.is_empty())
            {
                bail!("private-clone v1 refuses MCP/plugin or additional profile/agent configuration; host control endpoints cannot be forwarded; configuration was preserved");
            }
            audit_value(child)?;
        }
    }
    Ok(())
}

pub(super) fn audit() -> Result<()> {
    for path in [
        Path::new(PROFILE).join("config.toml"),
        Path::new(REPO).join(".codex/config.toml"),
        PathBuf::from("/workspace/.codex/config.toml"),
        PathBuf::from("/.codex/config.toml"),
        PathBuf::from("/etc/codex/config.toml"),
    ] {
        audit_file(&path)?;
    }
    // Separate named profiles are documented config layers. Audit every such
    // file, and refuse profile selectors on argv, rather than guessing which
    // additional layer a newer CLI would activate.
    for entry in std::fs::read_dir(PROFILE)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_string_lossy()
            .ends_with(".config.toml")
        {
            audit_file(&entry.path())?;
        }
    }
    Ok(())
}

/// Whether `command` is `codex exec resume …`, the one launch form that
/// carries its sandbox mode on `-c` rather than on `-s`.
fn is_resume(command: &[String]) -> bool {
    let mut args = command.iter().skip(1).map(String::as_str);
    args.next() == Some("exec") && args.next() == Some("resume")
}

/// A `sandbox_mode` override naming exactly one Codex sandbox mode, bare or as
/// the TOML string `spawn-codex.sh` writes. Any other value, quoting or
/// trailing text is refused, so the resume carrier cannot widen the seat.
fn is_sandbox_mode(config: &str) -> bool {
    let Some((key, value)) = config.split_once('=') else {
        return false;
    };
    key == "sandbox_mode"
        && SANDBOX_MODES.contains(
            &value
                .strip_prefix('"')
                .and_then(|quoted| quoted.strip_suffix('"'))
                .unwrap_or(value),
        )
}

pub(super) fn audit_args(command: &[String]) -> Result<()> {
    let resume = is_resume(command);
    let mut args = command.iter().skip(1);
    while let Some(arg) = args.next() {
        if matches!(
            arg.as_str(),
            "--profile" | "-p" | "--cd" | "-C" | "--add-dir" | "--remote" | "--remote-executor"
        ) || [
            "--profile=",
            "--cd=",
            "--add-dir=",
            "--remote=",
            "--remote-executor=",
        ]
        .iter()
        .any(|p| arg.starts_with(p))
            || (arg.starts_with("-C") && arg.len() > 2)
            || (arg.starts_with("-p") && !arg.starts_with("--"))
        {
            bail!("private-clone v1 refuses host path, remote executor and alternate profile arguments");
        }
        let config = if matches!(arg.as_str(), "-c" | "--config") {
            Some(args.next().context("missing config override")?.as_str())
        } else {
            arg.strip_prefix("--config=")
                .or_else(|| arg.strip_prefix("-c="))
                .or_else(|| arg.strip_prefix("-c").filter(|s| !s.is_empty()))
        };
        if let Some(config) = config {
            let key = config.split('=').next().unwrap_or("");
            if !["model", "model_reasoning_effort"].contains(&key)
                && !(resume && is_sandbox_mode(config))
            {
                bail!("private-clone v1 only permits model/effort CLI configuration overrides");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_project_profile_agent_and_cli_control_routes_without_rewriting_files() {
        for text in [
            "[mcp_servers.host]\nurl='http://host/control'",
            "[agents.worker]\nconfig_file='/host/agent.toml'",
            "[profiles.other.mcp_servers.host]\ncommand='ssh'",
            "[plugins.host]\nenabled=true",
        ] {
            assert!(audit_value(&toml::from_str::<toml::Value>(text).unwrap()).is_err());
        }
        assert!(audit_value(
            &toml::from_str::<toml::Value>(
                "model='fixture'\n[hooks.state.test]\ntrusted_hash='synthetic'"
            )
            .unwrap()
        )
        .is_ok());
        for args in [
            vec!["codex", "exec", "--profile", "host"],
            vec!["codex", "exec", "-c", "mcp_servers.host.url='http://host'"],
        ] {
            assert!(audit_args(&args.into_iter().map(str::to_owned).collect::<Vec<_>>()).is_err());
        }
    }

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().copied().map(str::to_owned).collect()
    }

    const READ_ONLY: &str = "sandbox_mode=\"read-only\"";
    const WIDE_OPEN: &str = "sandbox_mode=\"danger-full-access\"";

    /// `codex exec resume <args…> <session> <prompt>`: the adapter's form.
    fn resume(args: &[&str]) -> Vec<String> {
        let mut out = argv(&["codex", "exec", "resume"]);
        out.extend(args.iter().copied().map(str::to_owned));
        out.extend(argv(&["<session>", "<prompt>"]));
        out
    }

    /// #17516: the resume argv `spawn-codex.sh` assembles on a session-managed
    /// private-clone seat, where the posture check grants `danger-full-access`
    /// and the adapter carries it on `-c`, is admitted.
    #[test]
    fn admits_the_sandbox_mode_a_roll_resume_carries_on_c() {
        let report = [
            "codex",
            "exec",
            "resume",
            "-c",
            WIDE_OPEN,
            "4910f978-64b9-4654-942a-dae6514e859c",
            "Reply with the single word two",
        ];
        assert!(audit_args(&argv(&report)).is_ok());
        for config in [
            READ_ONLY,
            "sandbox_mode=\"workspace-write\"",
            WIDE_OPEN,
            "sandbox_mode=workspace-write",
        ] {
            assert!(audit_args(&resume(&["-c", config])).is_ok(), "{config}");
        }
        for flag in [
            format!("--config={READ_ONLY}"),
            format!("-c{READ_ONLY}"),
            format!("-c={READ_ONLY}"),
        ] {
            assert!(audit_args(&resume(&[&flag])).is_ok(), "{flag}");
        }
    }

    /// #17516: the carrier admits only a mode the seat could already run
    /// under. A value outside Codex's sandbox modes is refused, and a plain
    /// `codex exec`, which carries its mode on `-s`, never admits the key.
    #[test]
    fn refuses_a_sandbox_mode_outside_the_allowed_posture() {
        for config in [
            "sandbox_mode=\"wide-open\"",
            "sandbox_mode=\"\"",
            "sandbox_mode=\"Danger-Full-Access\"",
            "sandbox_mode=\"danger-full-access\" ",
            "sandbox_mode=\"danger-full-access\"\nsandbox_mode=\"read-only\"",
            "sandbox_mode=\"'danger-full-access'\"",
            "sandbox_mode=\"danger-full-access\"#\"",
            "sandbox_mode",
            "sandbox_mode_x=danger-full-access",
            "sandbox_workspace_write.network_access=true",
        ] {
            assert!(audit_args(&resume(&["-c", config])).is_err(), "{config}");
        }
        let attached = format!("--config={READ_ONLY}");
        for args in [
            argv(&["codex", "exec", "-c", WIDE_OPEN, "<prompt>"]),
            argv(&["codex", "exec", &attached, "<prompt>"]),
            argv(&["codex", "resume", "-c", READ_ONLY]),
        ] {
            assert!(audit_args(&args).is_err(), "{args:?}");
        }
    }

    /// #17516: the resume form opens no other route.
    #[test]
    fn a_resume_still_refuses_selectors_and_every_other_configuration_override() {
        for args in [
            resume(&["--profile", "host"]),
            resume(&["--cd", "/host"]),
            resume(&["--add-dir", "/host"]),
            resume(&["--remote", "ssh://host"]),
            resume(&["-c", "mcp_servers.host.url='http://host'"]),
            resume(&["-c", "profiles.other.model='fixture'"]),
            resume(&["-c", "features.plugins=true"]),
        ] {
            assert!(audit_args(&args).is_err(), "{args:?}");
        }
    }
}
