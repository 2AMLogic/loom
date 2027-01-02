#![allow(clippy::unwrap_used)]
use super::*;
use serde_json::json;
use std::ffi::OsString;

const URL: &str = "EXAMPLE_SERVICE_URL";
const KEY_FILE: &str = "EXAMPLE_SERVICE_KEY_FILE";

/// A secrets directory holding one owner-only file per class, and a home
/// directory beside it. Canonical, so expected paths compare exactly.
struct Host {
    _root: tempfile::TempDir,
    dir: PathBuf,
    home: PathBuf,
}

impl Host {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let (dir, home) = (base.join("seat-secrets"), base.join("home"));
        std::fs::create_dir_all(&dir).unwrap();
        set_mode(&dir, 0o700);
        std::fs::create_dir_all(home.join(".aws")).unwrap();
        let host = Self {
            _root: root,
            dir,
            home,
        };
        for class in SeatClass::ALL {
            host.write(&host.file(class), 0o600);
        }
        host
    }

    fn file(&self, class: SeatClass) -> PathBuf {
        self.dir.join(format!("{}.key", class.as_str()))
    }

    fn write(&self, path: &Path, mode: u32) {
        std::fs::write(path, format!("fixture-{}", path.display())).unwrap();
        set_mode(path, mode);
    }

    fn config(&self) -> SeatEnvConfig {
        parse(&tier(json!({
            "passthrough": [URL],
            "secretFile": {
                "variable": KEY_FILE,
                "classes": {
                    "codex": self.file(SeatClass::Codex),
                    "claude": self.file(SeatClass::Claude),
                    "opencode": self.file(SeatClass::Opencode),
                }
            }
        })))
        .unwrap()
        .unwrap()
    }

    fn facts(&self) -> LaunchFacts<'_> {
        LaunchFacts {
            secrets_dir: Some(&self.dir),
            home: Some(&self.home),
            ..LaunchFacts::default()
        }
    }

    fn check(&self, source: &Path) -> Result<PathBuf> {
        checked_source(&self.dir, Some(&self.home), source)
    }
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}
#[cfg(not(unix))]
fn set_mode(_: &Path, _: u32) {}

fn tier(block: Value) -> Value {
    json!({ "accounts": { "session": { "seatEnv": block } } })
}

fn refused(result: Result<impl std::fmt::Debug>) -> String {
    format!("{:#}", result.unwrap_err())
}

fn args(values: &[&str]) -> Vec<OsString> {
    values.iter().map(OsString::from).collect()
}

/// What a launch `Command` would hand its child for `key`: `Some(Some(v))`
/// set, `Some(None)` removed, `None` untouched (inherited).
fn child(command: &Command, key: &str) -> Option<Option<String>> {
    command
        .get_envs()
        .find(|(name, _)| *name == key)
        .map(|(_, value)| value.map(|value| value.to_string_lossy().into_owned()))
}

// ---- configuration -------------------------------------------------------

#[test]
fn no_block_is_no_configuration() {
    assert_eq!(parse(&json!({})).unwrap(), None);
    assert_eq!(parse(&json!({"accounts": {"session": {"image": "x"}}})).unwrap(), None);
    assert_eq!(parse(&tier(Value::Null)).unwrap(), None);
    // Present but empty: the scope variables are on, nothing else.
    assert_eq!(parse(&tier(json!({}))).unwrap(), Some(SeatEnvConfig::default()));
}

#[test]
fn the_block_parses_names_and_one_file_per_class() {
    let host = Host::new();
    let config = host.config();
    assert_eq!(config.passthrough, [URL]);
    let secret = config.secret.unwrap();
    assert_eq!(secret.variable, KEY_FILE);
    assert_eq!(secret.classes.len(), 3);
    assert_eq!(secret.classes[&SeatClass::Claude], host.file(SeatClass::Claude));
}

#[test]
fn a_malformed_block_is_an_error_never_a_partial_configuration() {
    for (block, says) in [
        (json!([]), "must be an object"),
        (json!({"passthru": []}), "unexpected key"),
        (json!({"passthrough": "A"}), "array of names"),
        (json!({"passthrough": [1]}), "must be strings"),
        (json!({"passthrough": ["lower"]}), "not an environment variable name"),
        (json!({"passthrough": ["A=B"]}), "not an environment variable name"),
        (json!({"secretFile": []}), "must be an object"),
        (json!({"secretFile": {"classes": {}}}), "variable must be a string"),
        (json!({"secretFile": {"variable": "A"}}), "classes must be an object"),
        (
            json!({"secretFile": {"variable": "A", "classes": {}, "rw": true}}),
            "unexpected key",
        ),
        (
            json!({"secretFile": {"variable": "A", "classes": {"gemini": "/x"}}}),
            "unknown seat class",
        ),
        (
            json!({"secretFile": {"variable": "A", "classes": {"codex": 1}}}),
            "file path string",
        ),
        (
            json!({"secretFile": {"variable": "A", "classes": {"codex": "rel/key"}}}),
            "absolute",
        ),
        (
            json!({"passthrough": ["A"], "secretFile": {"variable": "A", "classes": {}}}),
            "must not list the secretFile variable",
        ),
    ] {
        let error = refused(parse(&tier(block.clone())));
        assert!(error.contains(says), "{block}: {error}");
    }
}

#[test]
fn loom_harness_engine_and_cloud_credential_names_are_reserved() {
    for name in [
        "LOOM_REPO",
        "LOOM_ISSUE",
        "AWS_PROFILE",
        "AWS_SECRET_ACCESS_KEY",
        "CODEX_HOME",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "ZAI_API_KEY",
        "GEMINI_API_KEY",
        "AZURE_CLIENT_SECRET",
        "GOOGLE_APPLICATION_CREDENTIALS",
        "CLOUDSDK_AUTH_ACCESS_TOKEN",
        "OTHER_MODEL_API_KEY",
        "OTHER_CLOUD_CLIENT_SECRET",
        "OTHER_SERVICE_SECRET",
        "STRIPE_SECRET_KEY",
        "OTHER_PROVIDER_TOKEN",
        "DOCKER_HOST",
        "GH_TOKEN",
        "GITHUB_TOKEN",
        "GIT_AUTHOR_NAME",
        "PATH",
        "HOME",
        "TMPDIR",
        "BASH_ENV",
        "ENV",
        "ZDOTDIR",
        "PYTHONSTARTUP",
        "NODE_OPTIONS",
        "PERL5OPT",
        "RUBYOPT",
        "LUA_INIT_5_4",
        "LD_PRELOAD",
        "DYLD_INSERT_LIBRARIES",
    ] {
        let passed = refused(parse(&tier(json!({"passthrough": [name]}))));
        assert!(passed.contains("reserved"), "{name}: {passed}");
        let variable =
            refused(parse(&tier(json!({"secretFile": {"variable": name, "classes": {}}}))));
        assert!(variable.contains("reserved"), "{name}: {variable}");
    }
}

// ---- the source refusals -------------------------------------------------

#[test]
fn a_file_inside_the_secrets_directory_is_accepted_as_its_canonical_path() {
    let host = Host::new();
    let file = host.file(SeatClass::Codex);
    assert_eq!(host.check(&file).unwrap(), file);
    // Read-only for its owner is as good as 0600.
    set_mode(&file, 0o400);
    assert_eq!(host.check(&file).unwrap(), file);
}

#[test]
fn a_source_outside_the_secrets_directory_is_refused() {
    let host = Host::new();
    let outside = host.home.join("elsewhere.key");
    host.write(&outside, 0o600);
    let error = refused(host.check(&outside));
    assert!(error.contains("outside the seat secrets directory"), "{error}");
    // The directory itself, a sibling that shares its name as a prefix, and a
    // path that climbs out are all outside.
    assert!(host.check(&host.dir).is_err());
    let sibling = host.dir.with_file_name("seat-secrets-other");
    std::fs::create_dir_all(&sibling).unwrap();
    host.write(&sibling.join("codex.key"), 0o600);
    assert!(host.check(&sibling.join("codex.key")).is_err());
    let climbing = host.dir.join("../home/elsewhere.key");
    assert!(refused(host.check(&climbing)).contains("without `..`"));
    assert!(refused(host.check(Path::new("codex.key"))).contains("absolute"));
}

#[test]
fn a_source_under_dot_aws_is_refused_even_when_the_secrets_directory_is_there() {
    let host = Host::new();
    let credentials = host.home.join(".aws/credentials");
    host.write(&credentials, 0o600);
    let error = refused(host.check(&credentials));
    assert!(error.contains("under ~/.aws"), "{error}");
    // Naming ~/.aws as the secrets directory does not make it acceptable.
    let error = refused(checked_source(&host.home.join(".aws"), Some(&host.home), &credentials));
    assert!(error.contains("under ~/.aws"), "{error}");
}

#[cfg(unix)]
#[test]
fn a_symlink_a_directory_a_missing_file_and_a_shared_file_are_refused() {
    let host = Host::new();
    // A link inside the directory to a file outside it, and to ~/.aws.
    let credentials = host.home.join(".aws/credentials");
    host.write(&credentials, 0o600);
    let link = host.dir.join("link.key");
    std::os::unix::fs::symlink(&credentials, &link).unwrap();
    assert!(refused(host.check(&link)).contains("not a regular file"));
    // A secrets directory that is itself a link into ~/.aws.
    let aliased = host.home.join("aliased");
    std::os::unix::fs::symlink(host.home.join(".aws"), &aliased).unwrap();
    let through = aliased.join("credentials");
    let error = refused(checked_source(&aliased, Some(&host.home), &through));
    assert!(error.contains("resolves under ~/.aws"), "{error}");

    let directory = host.dir.join("nested");
    std::fs::create_dir(&directory).unwrap();
    assert!(refused(host.check(&directory)).contains("not a regular file"));
    assert!(refused(host.check(&host.dir.join("absent.key"))).contains("cannot be read"));

    for mode in [
        0o000, 0o200, 0o500, 0o700, 0o640, 0o604, 0o644, 0o660, 0o4600,
    ] {
        let file = host.file(SeatClass::Claude);
        set_mode(&file, mode);
        let error = refused(host.check(&file));
        assert!(error.contains("readable by its owner only"), "{mode:o}: {error}");
    }
}

#[test]
fn seat_secrets_require_a_private_directory_and_the_consumers_uid() {
    let host = Host::new();
    let file = host.file(SeatClass::Codex);
    let other = host_uid().wrapping_add(1);
    let error = refused(checked_source_for(&host.dir, None, &file, other));
    assert!(error.contains(&format!("owned by uid {other}")), "{error}");
    set_mode(&host.dir, 0o755);
    assert!(refused(host.check(&file)).contains("0700"));
    set_mode(&host.dir, 0o700);
    let nested = host.dir.join("nested");
    std::fs::create_dir(&nested).unwrap();
    let file = nested.join("codex.key");
    host.write(&file, 0o600);
    set_mode(&nested, 0o750);
    assert!(refused(host.check(&file)).contains("0700"));
    set_mode(&nested, 0o700);
    assert_eq!(host.check(&file).unwrap(), file);
}

#[test]
fn a_resolved_secret_inside_a_clone_or_linked_worktree_is_refused() {
    for linked in [false, true] {
        let host = Host::new();
        let git = host.dir.parent().unwrap().join(".git");
        if linked {
            std::fs::write(git, "gitdir: /fixture/worktrees/seat").unwrap();
        } else {
            std::fs::create_dir(git).unwrap();
        }
        let alias = tempfile::tempdir().unwrap();
        let root = alias.path().join("alias");
        std::os::unix::fs::symlink(&host.dir, &root).unwrap();
        let error = refused(checked_source(&root, None, &root.join("codex.key")));
        assert!(error.contains("inside a git worktree"), "{error}");
    }
}

#[test]
fn a_refusal_names_the_path_and_never_the_content() {
    let host = Host::new();
    let outside = host.home.join("elsewhere.key");
    std::fs::write(&outside, "hunter2-secret-value").unwrap();
    set_mode(&outside, 0o600);
    let error = refused(host.check(&outside));
    assert!(error.contains("elsewhere.key"), "{error}");
    assert!(!error.contains("hunter2"), "{error}");
}

// ---- host-native sessions ------------------------------------------------

#[test]
fn a_host_native_session_gets_its_own_class_file_and_no_other() {
    let host = Host::new();
    let config = host.config();
    for class in SeatClass::ALL {
        let mut command = Command::new("agent");
        plan_launch(&config, &mut command, class.as_str(), &[], true, &host.facts(), || None)
            .unwrap();
        let named = child(&command, KEY_FILE).unwrap().unwrap();
        assert_eq!(PathBuf::from(&named), host.file(class), "{class:?}");
        for other in SeatClass::ALL.into_iter().filter(|other| *other != class) {
            assert_ne!(PathBuf::from(&named), host.file(other), "{class:?} got {other:?}");
        }
    }
}

#[test]
fn a_class_with_no_file_has_the_variable_removed_not_inherited() {
    let host = Host::new();
    let mut config = host.config();
    config
        .secret
        .as_mut()
        .unwrap()
        .classes
        .remove(&SeatClass::Claude);
    // A Claude session, and a runtime that is no seat class at all: each has
    // the variable removed, so a value inherited from the launcher (which
    // could name the Codex file) never reaches it.
    for runtime in ["claude", "pi"] {
        let mut command = Command::new("agent");
        command.env(KEY_FILE, host.file(SeatClass::Codex));
        plan_launch(&config, &mut command, runtime, &[], true, &host.facts(), || None).unwrap();
        assert_eq!(child(&command, KEY_FILE), Some(None), "{runtime}");
    }
}

#[test]
fn a_refused_file_refuses_the_host_native_launch_of_that_class_only() {
    let host = Host::new();
    let config = host.config();
    std::fs::remove_file(host.file(SeatClass::Opencode)).unwrap();
    let mut command = Command::new("agent");
    let error =
        refused(plan_launch(&config, &mut command, "opencode", &[], true, &host.facts(), || {
            None
        }));
    assert!(error.contains("cannot be read"), "{error}");
    assert_eq!(child(&command, KEY_FILE), None);
    // Another class's launch does not depend on that file.
    plan_launch(&config, &mut command, "claude", &[], true, &host.facts(), || None).unwrap();
    // With no secrets directory at all, a configured file is refused.
    let facts = LaunchFacts {
        secrets_dir: None,
        ..host.facts()
    };
    let error = refused(plan_launch(&config, &mut command, "codex", &[], true, &facts, || None));
    assert!(error.contains("no seat secrets directory"), "{error}");
}

#[test]
fn a_launch_bound_for_a_container_gets_no_host_path() {
    let host = Host::new();
    let mut command = Command::new("agent");
    plan_launch(&host.config(), &mut command, "opencode", &[], false, &host.facts(), || None)
        .unwrap();
    assert_eq!(child(&command, KEY_FILE), None);
}

#[test]
fn passthrough_names_are_left_to_inheritance_on_the_host() {
    let host = Host::new();
    let mut command = Command::new("agent");
    plan_launch(&host.config(), &mut command, "claude", &[], true, &host.facts(), || None).unwrap();
    // Neither set nor removed: the child inherits the launcher's value.
    assert_eq!(child(&command, URL), None);
}

// ---- seat containers -----------------------------------------------------

#[test]
fn a_seat_container_binds_its_class_file_read_only_at_the_fixed_path() {
    let host = Host::new();
    let config = host.config();
    let result = config.container_bind(SeatClass::Codex, Some(&host.dir), Some(&host.home));
    // A Linux CI runner may own the fixture as a different uid from the seat.
    if cfg!(target_os = "linux") && host_uid() != 1000 {
        assert!(refused(result).contains("owned by uid 1000"));
        return;
    }
    let bind = result.unwrap().unwrap();
    assert_eq!(bind.source, host.file(SeatClass::Codex));
    assert_eq!(bind.variable, KEY_FILE);
    assert_eq!(
        bind.mount_spec(),
        format!(
            "type=bind,src={},dst=/run/loom-seat/secret,readonly",
            host.file(SeatClass::Codex).display()
        )
    );
    // The variable names the in-seat path, never the host one.
    assert_eq!(bind.env_assignment(), format!("{KEY_FILE}=/run/loom-seat/secret"));
    assert!(!bind.env_assignment().contains(host.dir.to_str().unwrap()));
    // No other class's file can be what a Codex seat binds.
    assert_ne!(bind.source, host.file(SeatClass::Claude));
    assert_ne!(bind.source, host.file(SeatClass::Opencode));
}

#[test]
fn a_seat_container_of_a_class_with_no_file_binds_nothing_and_a_refusal_propagates() {
    let host = Host::new();
    let mut config = host.config();
    config
        .secret
        .as_mut()
        .unwrap()
        .classes
        .remove(&SeatClass::Codex);
    assert_eq!(
        config
            .container_bind(SeatClass::Codex, Some(&host.dir), Some(&host.home))
            .unwrap(),
        None
    );
    assert_eq!(
        SeatEnvConfig::default()
            .container_bind(SeatClass::Codex, Some(&host.dir), Some(&host.home))
            .unwrap(),
        None
    );
    let config = host.config();
    set_mode(&host.file(SeatClass::Codex), 0o644);
    #[cfg(unix)]
    assert!(config
        .container_bind(SeatClass::Codex, Some(&host.dir), Some(&host.home))
        .is_err());
}

#[test]
fn a_seat_exec_forwards_set_passthrough_and_scope_names_bare_and_never_the_secret_variable() {
    let host = Host::new();
    let config = host.config();
    let all = |_: &str| true;
    assert_eq!(config.exec_names(all), [URL, REPO_ENV, ISSUE_ENV]);
    // Only what the launcher actually carries.
    assert_eq!(config.exec_names(|name| name == ISSUE_ENV), [ISSUE_ENV]);
    assert!(config.exec_names(|_| false).is_empty());
    // Bare names only: a value never reaches argv.
    assert!(config
        .exec_names(all)
        .iter()
        .all(|name| !name.contains('=')));
    assert!(!config.exec_names(all).contains(&KEY_FILE.to_owned()));

    // Added to an exec's list without repeating what it already forwards.
    let mut env = vec![
        "LOOM_ROLE=builder".to_owned(),
        format!("{REPO_ENV}=o/r"),
        URL.to_owned(),
    ];
    extend_exec_env_with(&config, &mut env, all);
    assert_eq!(env, ["LOOM_ROLE=builder", "LOOM_REPO=o/r", URL, ISSUE_ENV]);
}

// ---- LOOM_REPO and LOOM_ISSUE --------------------------------------------

#[test]
fn the_item_comes_from_the_launchs_own_facts_before_an_inherited_one() {
    use LaunchItem::{Context, Prompt};
    let (step, prompt) = (Some("step-judge-8-1700000000"), Some("/loom:builder 42"));
    assert_eq!(launch_item(Some("7"), step, Some("9"), prompt), Some(Prompt(42)));
    assert_eq!(launch_item(Some("7"), step, Some("9"), None), Some(Context(8)));
    assert_eq!(
        launch_item(None, Some("step-doctor-8-1700000000-r2"), None, None),
        Some(Context(8))
    );
    assert_eq!(launch_item(Some("7"), None, Some(" 9 "), None), Some(Context(9)));
    assert_eq!(launch_item(Some("7"), None, None, None), Some(Context(7)));
    assert_eq!(launch_item(None, None, None, Some("/loom:champion --pr 77")), Some(Prompt(77)));
    assert_eq!(launch_item(None, None, None, Some("/loom:judge #5")), Some(Prompt(5)));
    // A sweep on issue 42 launches a Judge on pull request 318: the Judge's
    // variable names the pull request, not the item it inherited.
    assert_eq!(
        launch_item(Some("42"), None, Some("42"), Some("/loom:judge 318")),
        Some(Prompt(318))
    );
    assert_eq!(launch_item(Some("7"), step, Some("9"), Some("/loom:sweep --prs 1 2")), None);
    assert_eq!(
        launch_item(None, None, None, Some("/loom:sweep --builders-per-wave 2 #42")),
        Some(Prompt(42))
    );
    assert_eq!(launch_item(Some("abc"), Some("daemon-3"), Some("x"), prompt), Some(Prompt(42)));
    assert_eq!(launch_item(Some("abc"), Some("daemon-3"), Some("x"), None), None);
}

#[test]
fn only_targets_determine_scope_even_when_the_prompt_contains_other_numbers() {
    let facts = LaunchFacts {
        inherited_repo: Some("parent/repo"),
        inherited_issue: Some("7"),
        ..LaunchFacts::default()
    };
    for prompt in [
        "/loom:sweep 42 --claim-owned 42 --depends-on 41",
        "/loom:sweep --depends-on 41 --builders-per-wave 2 #42",
        "/loom:sweep --prs 42 --builders-per-wave 2",
        "/loom:doctor 42 --cycle-grant\n\nAuthorized scope\nCheck 3 cases",
    ] {
        let mut command = Command::new("agent");
        plan_launch(
            &SeatEnvConfig::default(),
            &mut command,
            "codex",
            &args(&["-p", prompt]),
            false,
            &facts,
            || Some("child/repo".into()),
        )
        .unwrap();
        assert_eq!(child(&command, REPO_ENV), Some(Some("child/repo".into())), "{prompt}");
        assert_eq!(child(&command, ISSUE_ENV), Some(Some("42".into())), "{prompt}");
    }
}

#[test]
fn a_launch_that_names_no_single_item_has_none() {
    for prompt in [
        "/loom:watch --max-ticks 1",
        "/loom:sweep --depends-on 41 --claim-owned 42",
        "/loom:sweep --prs 1 2 3",
        "/loom:guide",
        "/loom:builder",
        "fix issue 42 please",
        "/loom:builder 0",
    ] {
        assert_eq!(launch_item(None, None, None, Some(prompt)), None, "{prompt}");
    }
    assert_eq!(launch_item(None, None, None, None), None);
}

#[test]
fn explicit_sets_clear_parent_scope_before_host_and_container_launches() {
    let facts = LaunchFacts {
        inherited_repo: Some("parent/repo"),
        inherited_issue: Some("7"),
        step_id: Some("step-judge-8-1700000000"),
        claim_owned: Some("9"),
        ..LaunchFacts::default()
    };
    for prompt in [
        "/loom:sweep --prs 1 2",
        "/loom:sweep --prs 1\n2",
        "/loom:sweep --prs 42 --builders-per-wave 2 43",
        "/loom:sweep #1 #2",
        "/loom:sweep all",
    ] {
        for native in [true, false] {
            let mut command = Command::new("agent");
            command.env(REPO_ENV, "parent/repo").env(ISSUE_ENV, "7");
            plan_launch(
                &SeatEnvConfig::default(),
                &mut command,
                "codex",
                &args(&["-p", prompt]),
                native,
                &facts,
                || panic!("no repository lookup for a set"),
            )
            .unwrap();
            for key in [REPO_ENV, ISSUE_ENV] {
                assert_eq!(child(&command, key), Some(None), "{prompt}: {key}");
            }
        }
    }
}

#[test]
fn every_seat_class_working_an_item_gets_the_repository_and_the_item() {
    let host = Host::new();
    let config = host.config();
    let repo = || Some("owner/name".to_owned());
    for class in SeatClass::ALL {
        // A host-native session and one bound for a seat container alike.
        for host_native in [true, false] {
            for argv in [
                args(&["--prompt", "/loom:builder 42"]),
                args(&["-p", "/loom:builder 42"]),
                args(&["--prompt=/loom:builder 42"]),
            ] {
                let mut command = Command::new("agent");
                plan_launch(
                    &config,
                    &mut command,
                    class.as_str(),
                    &argv,
                    host_native,
                    &host.facts(),
                    repo,
                )
                .unwrap();
                assert_eq!(child(&command, REPO_ENV), Some(Some("owner/name".into())));
                assert_eq!(child(&command, ISSUE_ENV), Some(Some("42".into())));
            }
        }
    }
    // A pull request step: the daemon's step id names it.
    let facts = LaunchFacts {
        step_id: Some("step-judge-318-1700000000"),
        ..host.facts()
    };
    let mut command = Command::new("agent");
    plan_launch(&config, &mut command, "claude", &[], true, &facts, repo).unwrap();
    assert_eq!(child(&command, ISSUE_ENV), Some(Some("318".into())));
    // The scope needs no secret file or passthrough: an empty block sets it.
    let mut command = Command::new("agent");
    plan_launch(&SeatEnvConfig::default(), &mut command, "codex", &[], true, &facts, repo).unwrap();
    assert_eq!(child(&command, REPO_ENV), Some(Some("owner/name".into())));
    assert_eq!(child(&command, KEY_FILE), None);
}

#[test]
fn a_prompted_item_uses_its_own_origin_before_the_parent_repository() {
    let facts = LaunchFacts {
        inherited_repo: Some("parent/repo"),
        inherited_issue: Some("7"),
        ..LaunchFacts::default()
    };
    for (origin, expected) in [(Some("child/repo"), "child/repo"), (None, "parent/repo")] {
        let mut command = Command::new("agent");
        plan_launch(
            &SeatEnvConfig::default(),
            &mut command,
            "codex",
            &args(&["-p", "/loom:judge 42"]),
            true,
            &facts,
            || origin.map(str::to_owned),
        )
        .unwrap();
        assert_eq!(child(&command, REPO_ENV), Some(Some(expected.into())));
        assert_eq!(child(&command, ISSUE_ENV), Some(Some("42".into())));
    }
}

#[test]
#[serial_test::serial]
#[serial_test::serial(loom_config_env)]
fn private_prompt_and_exec_use_the_selected_clone_on_a_prefixed_forge() {
    use crate::env_test_support::EnvGuard;
    const REMOTE: &str = "https://forge.example/git/alice/tool.git";
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let git = crate::test_git_helpers::run;
    git(root, &["init", "-q"]);
    git(root, &["remote", "add", "origin", REMOTE]);
    let defaults = root.join("defaults.json");
    std::fs::write(&defaults, tier(json!({})).to_string()).unwrap();
    let _env = EnvGuard::set("LOOM_CONFIG_DEFAULTS_FILE", defaults)
        .and_set(REPO_ENV, Some("parent/repo".as_ref()))
        .and_set(ISSUE_ENV, Some("7".as_ref()));
    let mut command = Command::new("agent");
    apply_to_launch(&mut command, root, "codex", &args(&["-p", "/loom:judge 42"]), false).unwrap();
    assert_eq!(child(&command, REPO_ENV), Some(Some("alice/tool".into())));
    assert_eq!(child(&command, ISSUE_ENV), Some(Some("42".into())));

    let mut exec = crate::session_exec::HostArgs {
        owner_pid: None,
        container: "fixture".into(),
        workdir: "/workspace".into(),
        env: vec![],
        child_env: vec![],
        stderr_file: None,
        codex_stdout_id: None,
        command: vec!["true".into()],
    };
    extend_job_env(&mut exec, REMOTE, Some(42));
    let docker = crate::session_exec::exec_command(&exec, "fixture");
    assert_eq!(child(&docker, REPO_ENV), Some(Some("alice/tool".into())));
    assert_eq!(child(&docker, ISSUE_ENV), Some(Some("42".into())));
}

#[test]
fn a_context_item_keeps_its_inherited_repository_and_an_unknown_one_clears_both_names() {
    let mut command = Command::new("agent");
    apply_scope(
        &mut command,
        || Some("origin/name".into()),
        Some(LaunchItem::Context(4)),
        Some("fixture/other"),
    );
    assert_eq!(child(&command, REPO_ENV), Some(Some("fixture/other".into())));
    assert_eq!(child(&command, ISSUE_ENV), Some(Some("4".into())));

    for repo in [None, Some("basename-only"), Some("a/b/c"), Some("/name")] {
        let mut command = Command::new("agent");
        apply_scope(&mut command, || repo.map(str::to_owned), Some(LaunchItem::Context(4)), None);
        assert_eq!(child(&command, REPO_ENV), Some(None), "{repo:?}");
        assert_eq!(child(&command, ISSUE_ENV), Some(None), "{repo:?}");
    }
    // No item: the repository lookup is not even made.
    let mut command = Command::new("agent");
    apply_scope(&mut command, || panic!("no lookup without an item"), None, None);
    assert_eq!(child(&command, REPO_ENV), Some(None));
    assert_eq!(child(&command, ISSUE_ENV), Some(None));
}

#[test]
fn an_empty_block_with_no_item_only_removes_scope() {
    let mut command = Command::new("agent");
    command.env(REPO_ENV, "parent/repo");
    plan_launch(
        &SeatEnvConfig::default(),
        &mut command,
        "claude",
        &args(&["--prompt", "/loom:guide"]),
        true,
        &LaunchFacts {
            inherited_repo: Some("parent/repo"),
            ..LaunchFacts::default()
        },
        || Some("owner/name".into()),
    )
    .unwrap();
    assert_eq!(child(&command, REPO_ENV), Some(None));
    assert_eq!(child(&command, ISSUE_ENV), Some(None));
    assert_eq!(command.get_envs().count(), 2);
}

#[test]
fn only_the_three_runtimes_are_seat_classes() {
    assert_eq!(SeatClass::of_runtime("codex"), Some(SeatClass::Codex));
    assert_eq!(SeatClass::of_runtime("claude"), Some(SeatClass::Claude));
    assert_eq!(SeatClass::of_runtime("opencode"), Some(SeatClass::Opencode));
    for other in ["pi", "kimi", "agy", "Claude", ""] {
        assert_eq!(SeatClass::of_runtime(other), None, "{other}");
    }
}

/// With no machine-level defaults file (this crate's tests never have one),
/// the live entry points change nothing: a launch keeps its environment and
/// an exec its list, exactly as before the setting existed.
#[test]
fn with_no_configuration_the_live_entry_points_change_nothing() {
    if crate::config_resolver::private_defaults_path().is_some() {
        return; // A test elsewhere is pointing the tier at a fixture right now.
    }
    let mut command = Command::new("agent");
    command.env("KEPT", "1");
    apply_to_launch(
        &mut command,
        Path::new("/nonexistent"),
        "claude",
        &args(&["--prompt", "/loom:builder 42"]),
        true,
    )
    .unwrap();
    assert_eq!(command.get_envs().count(), 1);
    let mut env = vec!["LOOM_ROLE".to_owned()];
    extend_exec_env(&mut env);
    assert_eq!(env, ["LOOM_ROLE"]);
}
