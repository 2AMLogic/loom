//! #17713: with no profile in the environment or any config tier, the shell
//! adapters' prompt-profile library and this build's `loom-daemon` agree that
//! the default is `auto`, and that `auto` changes only a `/loom:<role>` launch
//! whose role has a minimal contract.
//!
//! `defaults/scripts/tests/test-spawn-freehand.sh` covers the library's
//! pure-shell fallback and `expand_prompt_cli`'s unit tests cover the
//! resolver. This suite is the half neither can witness: the same table run
//! through the library's daemon delegation, against the binary this build
//! produced, and checked for parity with the fallback answer.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_loom-daemon");
const LIB: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/../defaults/scripts/lib/expand-role-prompt.sh");

/// Every line is `key=value`; expansion results keep their newlines as `\n`.
const TABLE: &str = r#"
source "$LIB"
b="$WS"
echo "bin=$(_loom_expand_prompt_bin "$b")"
echo "config_builder=$(loom_read_configured_prompt_profile "$b" builder)"
echo "config_driver=$(loom_read_configured_prompt_profile "$b" driver)"
echo "config_none=$(loom_read_configured_prompt_profile "$b" "")"
echo "config_judge=$(loom_read_configured_prompt_profile "$b" code-review-specialist)"
while IFS='|' read -r rt model prompt; do
    echo "auto|$rt|$model|$prompt=$(loom_resolve_effective_prompt_profile auto "$rt" "$model" "$prompt" "$b")"
done <<'ROWS'
claude|opus|/loom:builder 1
claude|sonnet|/loom:builder 1
codex|astra|/loom:builder 1
freehand||/loom:builder 1
claude|opus|fix the typo
claude|opus|
claude|opus|/loom:driver 1
claude|opus|/loom:site-local 1
claude|opus|/loom:sweep 1
claude|opus|/loom:Sweep 1
codex|astra|fix the typo
ROWS
echo "unset|/loom:builder 1=$(loom_resolve_effective_prompt_profile "" claude opus "/loom:builder 1" "$b")"
echo "unset|/loom:driver 1=$(loom_resolve_effective_prompt_profile "" claude opus "/loom:driver 1" "$b")"
echo "stock|/loom:builder 1=$(loom_resolve_effective_prompt_profile stock claude opus "/loom:builder 1" "$b")"
echo "minimal|fix the typo=$(loom_resolve_effective_prompt_profile minimal claude opus "fix the typo" "$b")"
export LOOM_STEP_TIMEOUT_SECS=1800
expand() {
    local out
    if [[ $# -ge 3 ]]; then
        out="$(loom_expand_role_prompt "$2" "$b" "$3")"
    else
        out="$(loom_expand_role_prompt "$2" "$b")"
    fi
    echo "expand|$1=${out//$'\n'/\\n}"
}
expand "auto|driver" "/loom:driver 1" auto
expand "stock|driver" "/loom:driver 1" stock
expand "unset|driver" "/loom:driver 1"
expand "auto|builder" "/loom:builder 1" auto
expand "unset|builder" "/loom:builder 1"
expand "stock|builder" "/loom:builder 1" stock
"#;

struct Fixture {
    _tmp: tempfile::TempDir,
    workspace: PathBuf,
    home: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(workspace.join(".loom")).unwrap();
        std::fs::create_dir_all(workspace.join("defaults/roles/minimal")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        // A tier that names the key without naming a profile for the roles under
        // test, so the configured lookup cannot take its no-key early return.
        std::fs::write(
            workspace.join(".loom/config.json"),
            r#"{"runtimes":{"rolePromptProfiles":{"judge":"minimal"}}}"#,
        )
        .unwrap();
        std::fs::write(workspace.join("defaults/roles/minimal/builder.md"), "MINIMAL $ARGUMENTS\n")
            .unwrap();
        std::fs::write(workspace.join("defaults/roles/driver.md"), "DRIVER $ARGUMENTS\n").unwrap();
        std::fs::write(workspace.join("defaults/roles/builder.md"), "STOCK $ARGUMENTS\n").unwrap();
        Self {
            _tmp: tmp,
            workspace,
            home,
        }
    }

    /// Nothing from this session's environment: a fleet host exports runtime,
    /// model and profile pins that would decide every answer under test.
    fn scrubbed(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command.env_clear();
        command.env("PATH", std::env::var_os("PATH").unwrap());
        command.env("HOME", &self.home);
        command.env("LOOM_WORKSPACE", &self.workspace);
        command.env("LOOM_CONFIG_DEFAULTS_FILE", "");
        command
    }

    fn daemon(&self) -> Command {
        self.scrubbed(BIN)
    }

    /// The table through the library with `daemon` as its resolver: this
    /// build's binary, or none (the pure-shell fallback).
    fn table(&self, daemon: Option<&str>) -> BTreeMap<String, String> {
        let mut command = self.scrubbed("bash");
        match daemon {
            Some(bin) => {
                command.env("LOOM_DAEMON_SELF_BIN", bin);
            }
            None => {
                command.env("LOOM_DAEMON_BIN", "/bin/false");
            }
        }
        let output = command
            .args(["-c", TABLE])
            .env("LIB", LIB)
            .env("WS", &self.workspace)
            .output()
            .expect("bash runs the profile table");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(
            output.status.success(),
            "daemon={daemon:?} stderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        stdout
            .lines()
            .map(|line| {
                let (key, value) = line.split_once('=').expect("key=value line");
                (key.to_string(), value.to_string())
            })
            .collect()
    }

    fn expand(&self, profile: &str, prompt: &str) -> String {
        let output = self
            .daemon()
            .env("LOOM_STEP_TIMEOUT_SECS", "1800")
            .args([
                "expand-prompt",
                "--workspace",
                self.workspace.to_str().unwrap(),
                "expand",
                "--profile",
                profile,
                "--prompt",
                prompt,
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{profile} {prompt}");
        String::from_utf8(output.stdout).unwrap()
    }

    /// `expand-prompt resolve --configured-only` for a `/loom:<role>` prompt.
    fn configured(&self, tune: impl FnOnce(&mut Command), prompt: &str) -> String {
        let mut command = self.daemon();
        tune(&mut command);
        let output = command
            .args([
                "expand-prompt",
                "--workspace",
                self.workspace.to_str().unwrap(),
                "resolve",
                "--configured-only",
                "--prompt",
                prompt,
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{prompt}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn resolve(&self, runtime: &str, model: &str, prompt: Option<&str>) -> String {
        let mut args = vec![
            "expand-prompt".to_string(),
            "--workspace".to_string(),
            self.workspace.display().to_string(),
            "resolve".to_string(),
            "--runtime".to_string(),
            runtime.to_string(),
            "--model".to_string(),
            model.to_string(),
        ];
        if let Some(prompt) = prompt {
            args.extend(["--prompt".to_string(), prompt.to_string()]);
        }
        let output = self.daemon().args(&args).output().unwrap();
        assert!(
            output.status.success(),
            "{} {model} {prompt:?}: {}",
            runtime,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }
}

#[test]
fn shell_library_and_this_daemon_agree_on_where_the_auto_default_applies() {
    let fixture = Fixture::new();
    let daemon = fixture.table(Some(BIN));
    let fallback = fixture.table(None);

    assert_eq!(daemon["bin"], BIN, "the library must delegate to this build");
    assert_eq!(fallback["bin"], "", "the fallback run must find no daemon");

    for key in ["config_builder", "config_driver", "config_none"] {
        assert_eq!(daemon[key], "auto", "{key}");
    }
    assert_eq!(daemon["config_judge"], "minimal");
    let expected: &[(&str, &str)] = &[
        ("auto|claude|opus|/loom:builder 1", "freehand"),
        ("auto|claude|sonnet|/loom:builder 1", "minimal"),
        ("auto|codex|astra|/loom:builder 1", "minimal"),
        ("auto|freehand||/loom:builder 1", "freehand"),
        ("unset|/loom:builder 1", "freehand"),
        ("unset|/loom:driver 1", "stock"),
        ("stock|/loom:builder 1", "stock"),
        ("minimal|fix the typo", "minimal"),
        ("auto|claude|opus|fix the typo", "stock"),
        ("auto|claude|opus|", "stock"),
        ("auto|claude|opus|/loom:driver 1", "stock"),
        ("auto|claude|opus|/loom:site-local 1", "stock"),
        ("auto|claude|opus|/loom:sweep 1", "stock"),
        ("auto|claude|opus|/loom:Sweep 1", "stock"),
        ("auto|codex|astra|fix the typo", "stock"),
    ];
    for (key, value) in expected {
        assert_eq!(daemon[*key], *value, "daemon: {key}");
        assert_eq!(fallback[*key], *value, "fallback: {key}");
    }
    for (key, value) in &daemon {
        if key != "bin" {
            assert_eq!(fallback.get(key).expect("same keys"), value, "parity: {key}");
        }
    }

    let stock_driver = &daemon["expand|stock|driver"];
    assert!(stock_driver.contains("\\nDRIVER 1\\n"), "{stock_driver}");
    assert!(!stock_driver.contains("Time budget"), "{stock_driver}");
    assert_eq!(daemon["expand|auto|driver"], *stock_driver);
    assert_eq!(daemon["expand|unset|driver"], *stock_driver);
    let auto_builder = &daemon["expand|auto|builder"];
    assert!(auto_builder.contains("\\nMINIMAL 1\\n"), "{auto_builder}");
    assert!(auto_builder.contains("Time budget: 1800s hard timeout"), "{auto_builder}");
    assert_eq!(daemon["expand|unset|builder"], *auto_builder);
    let stock_builder = &daemon["expand|stock|builder"];
    assert!(stock_builder.contains("\\nSTOCK 1\\n"), "{stock_builder}");
    assert!(!stock_builder.contains("Time budget"), "{stock_builder}");
}

#[test]
fn expand_prompt_subcommands_apply_the_same_default() {
    let fixture = Fixture::new();
    assert_eq!(fixture.resolve("claude", "opus", Some("/loom:builder 1")), "freehand");
    assert_eq!(fixture.resolve("claude", "sonnet", Some("/loom:builder 1")), "minimal");
    for keeps_stock in [Some("/loom:driver 1"), Some("fix the typo"), None] {
        assert_eq!(fixture.resolve("claude", "opus", keeps_stock), "stock");
    }
    assert_eq!(fixture.resolve("claude", "opus", Some("/loom:builder 1")), "freehand");

    let stock = fixture.expand("stock", "/loom:driver 1");
    assert!(!stock.contains("Time budget"), "{stock}");
    assert_eq!(fixture.expand("auto", "/loom:driver 1"), stock);
    let auto = fixture.expand("auto", "/loom:builder 1");
    assert!(auto.contains("\nMINIMAL 1\n"), "{auto}");
    assert!(auto.contains("Time budget: 1800s hard timeout"), "{auto}");
}

/// The contract is looked up under the workspace the caller names, whichever
/// of the six directories it sits in.
#[test]
fn a_contract_is_found_in_every_directory_the_adapters_search() {
    for dir in [
        ".loom-project/roles/minimal",
        ".loom-project/roles-minimal",
        ".loom/roles/minimal",
        ".loom/roles-minimal",
        "defaults/roles/minimal",
        "defaults/roles-minimal",
    ] {
        let fixture = Fixture::new();
        let contract: PathBuf = [
            fixture.workspace.as_path(),
            Path::new(dir),
            Path::new("doctor.md"),
        ]
        .iter()
        .collect();
        std::fs::create_dir_all(contract.parent().unwrap()).unwrap();
        std::fs::write(&contract, "DOCTOR $ARGUMENTS\n").unwrap();
        assert_eq!(
            fixture.resolve("codex", "gpt-6.3-astra", Some("/loom:doctor 4")),
            "minimal",
            "{dir}"
        );
        assert_eq!(fixture.resolve("codex", "gpt-6.3-astra", Some("/loom:curator 4")), "stock");
    }
}

/// `stock` stays selectable from the environment and from each config tier,
/// and a tier that does not name it for a role leaves that role on `auto`.
#[test]
fn an_explicit_stock_wins_over_the_default_from_every_tier() {
    let fixture = Fixture::new();
    let effective = |prompt: &str| {
        fixture
            .daemon()
            .args([
                "expand-prompt",
                "--workspace",
                fixture.workspace.to_str().unwrap(),
                "resolve",
                "--runtime",
                "claude",
                "--model",
                "opus",
                "--prompt",
                prompt,
            ])
            .output()
            .unwrap()
    };
    let text = |output: std::process::Output| {
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };
    assert_eq!(text(effective("/loom:builder 1")), "freehand");

    // The environment.
    assert_eq!(
        fixture.configured(
            |command| {
                command.env("LOOM_PROMPT_PROFILE", "stock");
            },
            "/loom:builder 1"
        ),
        "stock"
    );

    // The private defaults tier.
    let private = fixture.workspace.join("defaults.json");
    std::fs::write(&private, r#"{"runtimes":{"promptProfile":"stock"}}"#).unwrap();
    assert_eq!(
        fixture.configured(
            |command| {
                command.env("LOOM_CONFIG_DEFAULTS_FILE", &private);
            },
            "/loom:builder 1"
        ),
        "stock"
    );

    // The repository's own config.
    std::fs::write(
        fixture.workspace.join(".loom/config.json"),
        r#"{"runtimes":{"promptProfile":"stock"}}"#,
    )
    .unwrap();
    assert_eq!(fixture.configured(|_| {}, "/loom:builder 1"), "stock");
    assert_eq!(text(effective("/loom:builder 1")), "stock");

    // One role only, from the project tier over a legacy tier naming another.
    std::fs::write(
        fixture.workspace.join(".loom/config.json"),
        r#"{"runtimes":{"rolePromptProfiles":{"judge":"minimal"}}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(fixture.workspace.join(".loom-project")).unwrap();
    std::fs::write(
        fixture.workspace.join(".loom-project/project.json"),
        r#"{"runtimes":{"rolePromptProfiles":{"builder":"stock"}}}"#,
    )
    .unwrap();
    assert_eq!(fixture.configured(|_| {}, "/loom:development-worker 1"), "stock");
    assert_eq!(text(effective("/loom:builder 1")), "stock");
    assert_eq!(fixture.configured(|_| {}, "/loom:judge 1"), "minimal");
}
