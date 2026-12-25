use super::*;
use ed25519_dalek::{Signer, SigningKey};
use rustix::fs::{fcntl_add_seals, memfd_create, MemfdFlags};
use serde_json::{json, Value};
use std::ffi::OsStr;
use std::io::{Seek, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, PermissionsExt};
use tempfile::TempDir;

#[path = "../../../../tests/support/replay_bundle.rs"]
mod replay_bundle;
mod selector;

const NOW: i64 = 1_900_000_000;
const AUTH_BYTES: &[u8] = br#"{"access_token":"synthetic-seat-17"}"#;

fn location(path: &Path) -> Value {
    let m = path.metadata().unwrap();
    json!({"path": path.canonicalize().unwrap(), "device": m.dev(), "inode": m.ino()})
}

struct Stage {
    temp: TempDir,
    clone: PathBuf,
    home: PathBuf,
    scripts: PathBuf,
    record: Value,
    signer: SigningKey,
}

impl Stage {
    fn new() -> Self {
        Self::cloned_with("--no-local")
    }

    fn cloned_with(mode: &str) -> Self {
        // A real reservation keeps its credential outside every git checkout,
        // even when the builder's TMPDIR happens to be inside its worktree.
        let tmp = std::env::temp_dir();
        let parent = [tmp.as_path(), Path::new("/tmp")]
            .into_iter()
            .filter_map(|path| path.canonicalize().ok())
            .find(|path| !crate::tokens_pool::paths::is_inside_git_worktree(path))
            .expect("a fixture directory outside any Git checkout");
        let temp = tempfile::tempdir_in(parent).unwrap();
        let seed = temp.path().join("seed");
        let clone = temp.path().join("workspace");
        let home = temp.path().join("reserved-profile");
        let scripts = temp.path().join("bundle/scripts");
        for dir in [&seed, &home] {
            fs::create_dir_all(dir).unwrap();
        }
        let bundle_sha256 = replay_bundle::unpack(&temp.path().join("bundle"));
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
        let auth = home.join("auth.json");
        fs::write(&auth, AUTH_BYTES).unwrap();
        fs::set_permissions(&auth, fs::Permissions::from_mode(0o600)).unwrap();
        git(&seed, &["init"]).unwrap();
        git(
            &seed,
            &[
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "base",
            ],
        )
        .unwrap();
        assert!(Command::new("/usr/bin/git")
            .env_clear()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["clone", "--quiet", mode])
            .arg(seed)
            .arg(&clone)
            .status()
            .unwrap()
            .success());
        git(
            &clone,
            &[
                "remote",
                "set-url",
                "origin",
                "http://127.0.0.1:3123/fixture/replay.git",
            ],
        )
        .unwrap();
        let proc = Process::current().unwrap();
        let record = json!({
            "version": 1, "job": "job17", "attempt": "arm2", "role": "builder",
            "stage_uid": 17,
            "issued_at": NOW-1, "expires_at": NOW+30, "reservation_expires_at": NOW+600,
            "process": {"pid": proc.pid, "start_ticks": proc.start_ticks, "boot_id": proc.boot_id,
                "pid_namespace": proc.pid_namespace, "mount_namespace": proc.mount_namespace,
                "net_namespace": proc.net_namespace},
            "workspace": location(&clone), "git_dir": location(&clone.join(".git")),
            "forge_port": 3123, "repository": "fixture/replay",
            "base": git(&clone, &["rev-parse", "HEAD"]).unwrap().trim_end(),
            "account": "seat17", "codex_home": location(&home),
            "auth_file": location(&home.join("auth.json")),
            "auth_sha256": hex::encode(Sha256::digest(AUTH_BYTES)),
            "bundle_sha256": bundle_sha256,
            "daemon": location(Path::new("/proc/self/exe")),
            "selector": location(&scripts.join("spawn-worker.sh")),
            "adapter": location(&scripts.join("spawn-codex.sh")),
        });
        Self {
            temp,
            clone,
            home,
            scripts,
            record,
            signer: SigningKey::from_bytes(&[17; 32]),
        }
    }

    fn envelope(&self) -> Vec<u8> {
        let json = serde_json::to_vec(&self.record).unwrap();
        let signature = self.signer.sign(&[DOMAIN, &json].concat());
        [signature.to_bytes().as_slice(), &json].concat()
    }

    fn authenticate(&self) -> Record {
        authenticate(memfd(&self.envelope(), true), &self.signer.verifying_key()).unwrap()
    }

    fn env(&self, key: &str) -> Option<OsString> {
        let value = match key {
            "LOOM_RUNTIME" => "codex",
            "LOOM_ROLE" => self.record["role"].as_str().unwrap(),
            "LOOM_REPLAY_JOB" => "job17",
            "LOOM_REPLAY_ATTEMPT" => "arm2",
            "LOOM_ACCOUNT_NAME" => "seat17",
            "LOOM_FORGE_TYPE" => "gitea",
            "GITEA_URL" => "http://127.0.0.1:3123",
            "CODEX_HOME" => return Some(self.home.as_os_str().into()),
            _ => return None,
        };
        Some(value.into())
    }
}

fn memfd(bytes: &[u8], seal: bool) -> File {
    let mut file = File::from(memfd_create("loom-test", MemfdFlags::ALLOW_SEALING).unwrap());
    file.write_all(bytes).unwrap();
    if seal {
        fcntl_add_seals(
            &file,
            SealFlags::WRITE | SealFlags::GROW | SealFlags::SHRINK | SealFlags::SEAL,
        )
        .unwrap();
    }
    file.rewind().unwrap();
    file
}

#[test]
fn signed_packaged_job_matches_this_process_clone_and_reserved_profile() {
    let mut stage = Stage::new();
    for role in ["builder", "judge"] {
        stage.record["role"] = json!(role);
        let record = stage.authenticate();
        record
            .verify_process(&Process::current().unwrap(), PROFILE, NOW)
            .unwrap();
        record.verify_clone(&stage.clone, |k| stage.env(k)).unwrap();
        let home = record
            .selected_home(&stage.clone, |k| stage.env(k))
            .unwrap();
        record
            .verify_inputs(&stage.scripts, &home, Path::new("/proc/self/exe"), false)
            .unwrap();
    }
}

#[test]
fn seal_signature_and_protocol_are_all_required() {
    let mut stage = Stage::new();
    let key = stage.signer.verifying_key();
    let mut envelope = stage.envelope();
    assert_eq!(
        authenticate(memfd(&envelope, false), &key).err(),
        Some("immutable launch record required")
    );
    let other = SigningKey::from_bytes(&[18; 32]).verifying_key();
    assert_eq!(
        authenticate(memfd(&envelope, true), &other).err(),
        Some("invalid supervisor signature")
    );
    envelope.push(b' ');
    assert_eq!(
        authenticate(memfd(&envelope, true), &key).err(),
        Some("invalid supervisor signature")
    );
    assert!(authenticate(memfd(&vec![0; MAX_RECORD as usize + 1], true), &key).is_err());
    stage.record["unexpected"] = json!("private-fixture-value");
    assert_eq!(
        authenticate(memfd(&stage.envelope(), true), &key).err(),
        Some("invalid launch record schema")
    );
}

#[test]
fn process_reservation_and_enforcement_cannot_be_replayed() {
    let mut stage = Stage::new();
    let process = Process::current().unwrap();
    let record = stage.authenticate();
    for now in [NOW - 2, NOW + 30, NOW + 80] {
        assert!(record.verify_process(&process, PROFILE, now).is_err());
    }
    for label in [
        "eda-replay-model-v1 (complain)",
        "unconfined",
        "docker-default (enforce)",
        "",
    ] {
        assert!(record.verify_process(&process, label, NOW).is_err());
    }
    for (field, other) in [
        ("pid", json!(0)),
        ("start_ticks", json!(u64::MAX)),
        ("boot_id", json!("other")),
        ("pid_namespace", json!(0)),
        ("mount_namespace", json!(0)),
        ("net_namespace", json!(0)),
    ] {
        let old = stage.record["process"][field].take();
        stage.record["process"][field] = other;
        assert!(stage
            .authenticate()
            .verify_process(&process, PROFILE, NOW)
            .is_err());
        stage.record["process"][field] = old;
    }
    for (field, other) in [
        ("version", json!(2)),
        ("role", json!("driver")),
        ("reservation_expires_at", json!(NOW)),
        ("issued_at", json!(NOW - 300)),
    ] {
        let old = stage.record[field].take();
        stage.record[field] = other;
        assert!(stage
            .authenticate()
            .verify_process(&process, PROFILE, NOW)
            .is_err());
        stage.record[field] = old;
    }
}

#[test]
fn refuse_wrong_job_or_seat_and_replaced_launch_inputs() {
    let stage = Stage::new();
    let record = stage.authenticate();
    for wrong in [
        "LOOM_RUNTIME",
        "LOOM_RUNTIME_BUILDER",
        "LOOM_ROLE",
        "LOOM_REPLAY_JOB",
        "LOOM_REPLAY_ATTEMPT",
        "LOOM_ACCOUNT_NAME",
        "LOOM_CODEX_HOME",
        "LOOM_ACCOUNT_PROVIDER",
        "LOOM_CODEX_SESSION_EXEC",
        "LOOM_PRIVATE_LEASE_FD",
        "LOOM_WORKSPACE",
    ] {
        assert!(record
            .selected_home(&stage.clone, |k| {
                if k == wrong {
                    Some("private-fixture-value".into())
                } else {
                    stage.env(k)
                }
            })
            .is_err());
    }
    let daemon = Path::new("/proc/self/exe");
    let auth = stage.home.join("auth.json");
    let original = auth.with_extension("original");
    fs::rename(&auth, &original).unwrap();
    fs::write(&auth, AUTH_BYTES).unwrap();
    fs::set_permissions(&auth, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(record
        .verify_inputs(&stage.scripts, &stage.home, daemon, false)
        .is_err());
    fs::rename(original, auth).unwrap();
    assert!(record
        .verify_inputs(&stage.scripts, &stage.clone, daemon, false)
        .is_err());
    let alias = stage.clone.join("scripts");
    symlink(&stage.scripts, &alias).unwrap();
    assert!(record
        .verify_inputs(&alias, &stage.home, daemon, false)
        .is_err());
    let adapter = stage.scripts.join("spawn-codex.sh");
    fs::rename(&adapter, adapter.with_extension("old")).unwrap();
    fs::write(&adapter, "replacement").unwrap();
    assert!(record
        .verify_inputs(&stage.scripts, &stage.home, daemon, false)
        .is_err());
}

#[test]
fn refuse_credential_rewritten_in_place_after_issuance() {
    let stage = Stage::new();
    let record = stage.authenticate();
    let auth = stage.home.join("auth.json");
    let before = auth.metadata().unwrap();
    fs::write(&auth, br#"{"access_token":"synthetic-seat-18"}"#).unwrap();
    let after = auth.metadata().unwrap();
    assert_eq!(
        (after.dev(), after.ino(), after.mode(), after.len()),
        (before.dev(), before.ino(), before.mode(), before.len())
    );
    assert_eq!(
        record.verify_inputs(&stage.scripts, &stage.home, Path::new("/proc/self/exe"), false),
        Err("reserved account credential binding mismatch")
    );
}

#[test]
fn clone_identity_base_fetch_and_push_must_all_match() {
    let stage = Stage::new();
    let mut record = stage.authenticate();
    let env = |k: &str| stage.env(k);
    assert!(record.verify_clone(&stage.home, env).is_err());
    record.base = "1".repeat(40);
    assert!(record.verify_clone(&stage.clone, env).is_err());
    let record = stage.authenticate();
    git(
        &stage.clone,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            "http://127.0.0.1:3123/another/repo.git",
        ],
    )
    .unwrap();
    assert!(record.verify_clone(&stage.clone, env).is_err());
    git(&stage.clone, &["config", "--unset-all", "remote.origin.pushurl"]).unwrap();
    git(
        &stage.clone,
        &[
            "remote",
            "set-url",
            "origin",
            "http://127.0.0.1:3124/fixture/replay.git",
        ],
    )
    .unwrap();
    assert!(record.verify_clone(&stage.clone, env).is_err());
}

#[test]
fn matching_git_origin_does_not_override_a_different_forge_api() {
    let stage = Stage::new();
    let record = stage.authenticate();
    record
        .verify_clone(&stage.clone, |k| match k {
            "GITEA_URL" => Some("http://127.0.0.1:3123/".into()),
            _ => stage.env(k),
        })
        .unwrap();
    for (variable, value) in [
        ("GITEA_URL", Some("http://127.0.0.1:3124")),
        ("GITEA_URL", None),
        ("LOOM_FORGE_TYPE", Some("github")),
        ("LOOM_FORGE_TYPE", None),
    ] {
        assert_eq!(
            record.verify_clone(&stage.clone, |k| {
                if k == variable {
                    value.map(OsString::from)
                } else {
                    stage.env(k)
                }
            }),
            Err("replay forge API endpoint or type mismatch")
        );
    }
}

#[test]
fn forge_api_repository_must_match_the_signed_origin_and_is_pinned_on_exec() {
    let stage = Stage::new();
    let record = stage.authenticate();
    for value in [None, Some(""), Some("fixture/replay")] {
        assert_eq!(
            record.verify_clone(&stage.clone, |key| {
                if key == "LOOM_REPO" {
                    value.map(OsString::from)
                } else {
                    stage.env(key)
                }
            }),
            Ok(())
        );
        let mut command = Command::new("/usr/bin/git");
        if let Some(value) = value {
            command.env("LOOM_REPO", value);
        } else {
            command.env_remove("LOOM_REPO");
        }
        record.pin_repository(&mut command).unwrap();
        assert_eq!(
            crate::worker_spawn::child_env(&command, "LOOM_REPO"),
            Some("fixture/replay".into())
        );
    }
    assert_eq!(
        record.verify_clone(&stage.clone, |key| {
            if key == "LOOM_REPO" {
                Some("fixture/another".into())
            } else {
                stage.env(key)
            }
        }),
        Err("replay forge repository mismatch")
    );
    let mut command = Command::new("/usr/bin/git");
    command.env("LOOM_REPO", "fixture/another");
    assert_eq!(record.pin_repository(&mut command), Err("replay forge repository mismatch"));
}

#[test]
fn refuse_clone_with_a_borrowed_object_store() {
    let stage = Stage::cloned_with("--shared");
    let record = stage.authenticate();
    assert_eq!(
        git(&stage.clone, &["rev-parse", "--verify", "HEAD^{commit}"]).unwrap(),
        format!("{}\n", record.base)
    );
    assert_eq!(
        record.verify_clone(&stage.clone, |k| stage.env(k)),
        Err("replay clone must own its Git objects")
    );
}

#[test]
fn refuse_environment_object_store_override() {
    let stage = Stage::new();
    let record = stage.authenticate();
    for variable in ["GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES"] {
        assert_eq!(
            record.verify_clone(&stage.clone, |k| {
                if k == variable {
                    Some(stage.temp.path().join("seed/.git/objects").into())
                } else {
                    stage.env(k)
                }
            }),
            Err("replay clone must own its Git objects")
        );
    }
}

#[test]
fn runtime_and_trust_anchor_require_protected_ancestry_and_an_unprivileged_worker() {
    assert!(protected_file(Path::new("/usr/bin/git")));
    let temp = tempfile::tempdir().unwrap();
    let alias = temp.path().join("git");
    symlink("/usr/bin/git", &alias).unwrap();
    assert!(!protected_file(&alias));
    let file = temp.path().join("key");
    fs::write(&file, [0; 32]).unwrap();
    assert!(!protected_file(&file));
    let status = "Uid:\t17 17 17 17\nCapPrm:\t0\nCapEff:\t0\nCapAmb:\t0\nNoNewPrivs:\t1\n";
    assert!(unprivileged(status, 17));
    assert!(!unprivileged(status, 18));
    for (before, after) in [
        ("17 17", "17 0"),
        ("CapEff:\t0", "CapEff:\t1"),
        ("CapPrm:\t0", "CapPrm:\t1"),
        ("NoNewPrivs:\t1", "NoNewPrivs:\t0"),
    ] {
        assert!(!unprivileged(&status.replace(before, after), 17));
    }
}

#[test]
fn replay_proof_admits_only_its_bound_role_and_records_provenance() {
    let stage = Stage::new();
    let launch = Launch {
        record: stage.authenticate(),
        scripts: stage.scripts.clone(),
        worker_args: vec!["-p".into(), "fixture".into()],
    };
    assert!(launch.satisfies("codex", "builder"));
    assert!(!launch.satisfies("codex", "judge"));
    assert!(!launch.satisfies("claude", "builder"));
    assert_eq!(launch.account(), "seat17");

    let mut native = BTreeMap::new();
    native.insert("worktreeIsolation".into(), "partial".into());
    native.insert("hooks".into(), "partial".into());
    let prov = launch.provenance(vec!["worktreeIsolation".into()], native);
    assert_eq!(prov.mode, "replay-boundary");
    assert_eq!(prov.account, "seat17");
    assert_eq!(prov.protocol, PROTOCOL);
    assert_eq!(prov.control, "eda-replay-model-v1");
    assert_eq!(prov.repository, "http://127.0.0.1:3123/fixture/replay");
    assert_eq!(prov.clone, stage.clone.canonicalize().unwrap().display().to_string());
    assert_eq!(prov.native.get("worktreeIsolation").map(String::as_str), Some("partial"));
}

#[test]
fn protected_controls_refuse_missing_or_unprivileged_control_files() {
    let stage = Stage::new();
    // Missing control files refuse.
    assert_eq!(
        verify_protected_controls(&stage.home),
        Err("profile control file is missing or unreadable")
    );
    // Stage-owned (non-root) control files refuse.
    for name in crate::tokens_pool::private_workspace::bundle::PROFILE_CONTROLS {
        fs::write(stage.home.join(name), "{}").unwrap();
    }
    assert_eq!(
        verify_protected_controls(&stage.home),
        Err("profile control file must be root-owned and read-only")
    );
}

#[test]
fn admission_requires_lifetime_protection_for_the_matching_credential() {
    let stage = Stage::new();
    let mut record = stage.authenticate();
    record.stage_uid = stage.home.join("auth.json").metadata().unwrap().uid();
    assert_eq!(record.verify_auth(&stage.home, false), Ok(()));
    assert_eq!(
        record.verify_auth(&stage.home, true),
        Err("reserved account credential and profile path require supervisor protection")
    );
}

#[test]
fn ambient_git_rewrite_cannot_reach_the_replay_worker() {
    let stage = Stage::new();
    let expected = "http://127.0.0.1:3123/fixture/replay.git\n";
    let mut command = Command::new("/usr/bin/git");
    command
        .env_clear()
        .env("GIT_DIR", stage.home.join(".git"))
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "url.http://elsewhere.invalid/.insteadOf")
        .env("GIT_CONFIG_VALUE_0", "http://127.0.0.1:3123/")
        .env("GIT_CONFIG_GLOBAL", stage.home.join("gitconfig"))
        .current_dir(&stage.clone)
        .args(["remote", "get-url", "origin"]);
    pin_git_env(&mut command, &stage.clone).unwrap();
    let env = || {
        command
            .get_envs()
            .filter_map(|(key, value)| Some((key.to_owned(), value?.to_owned())))
    };
    assert_eq!(check_git_env(&stage.clone, env()), Ok(()));
    assert!(check_git_env(
        &stage.clone,
        env().chain([("GIT_CONFIG_GLOBAL".into(), "/fixture/ambient-gitconfig".into())])
    )
    .is_err());
    let out = command.output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap(), expected);
}

#[test]
fn replay_builder_can_branch_into_a_worktree_with_read_only_git_config() {
    let stage = Stage::new();
    git(&stage.clone, &["update-ref", "refs/remotes/origin/main", "HEAD"]).unwrap();
    git(&stage.clone, &["config", "branch.autoSetupMerge", "true"]).unwrap();
    let base = stage.authenticate().base;
    let git_dir = stage.clone.join(".git");
    let config = git_dir.join("config");
    let config_bytes = fs::read(&config).unwrap();
    fs::create_dir(git_dir.join("worktrees")).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(&git_dir, fs::Permissions::from_mode(0o555)).unwrap();
    // The clone's refs, objects and worktrees remain writable. Exercise the
    // exact fresh-branch invocation in worktree.sh with pinned replay Git.
    let worktree = stage.temp.path().join("issue-17");
    let mut command = Command::new("/usr/bin/git");
    command
        .env_clear()
        .current_dir(&stage.clone)
        .args(["worktree", "add"])
        .arg(&worktree)
        .args(["-b", "feature/issue-17", "origin/main"]);
    pin_git_env(&mut command, &stage.clone).unwrap();
    let output = command.output();
    fs::set_permissions(&git_dir, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o644)).unwrap();
    let output = output.unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(fs::read(&config).unwrap(), config_bytes);
    assert_eq!(git(&worktree, &["rev-parse", "HEAD"]).unwrap().trim_end(), base);
    assert_eq!(
        git(&worktree, &["branch", "--show-current"])
            .unwrap()
            .trim_end(),
        "feature/issue-17"
    );
}

#[test]
fn replay_requires_provably_absent_system_codex_configuration() {
    let tmp = tempfile::tempdir().unwrap();
    let etc = tmp.path();
    let codex = etc.join("codex");
    let verify = || verify_no_system_config(etc, |path| path == etc);
    assert_eq!(verify(), Ok(()));
    assert!(verify_no_system_config(etc, |_| false).is_err());
    fs::create_dir(&codex).unwrap();
    assert!(verify().is_err(), "even an empty host layer is refused");
    fs::write(codex.join("config.toml"), "[features]\nhooks = false\n").unwrap();
    assert!(verify().is_err());
    fs::remove_file(codex.join("config.toml")).unwrap();
    fs::remove_dir(&codex).unwrap();
    symlink(etc.join("missing"), &codex).unwrap();
    assert!(verify().is_err(), "a dangling entry is not absence");
    fs::remove_file(&codex).unwrap();
    fs::set_permissions(etc, fs::Permissions::from_mode(0o000)).unwrap();
    let inaccessible = verify();
    fs::set_permissions(etc, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(inaccessible.is_err(), "an uninspectable host layer is refused");
}

#[test]
fn replay_bundle_requires_readable_guards_and_protects_the_capture_classifier() {
    use crate::tokens_pool::private_workspace::bundle::sealed_assets;
    let temp = tempfile::tempdir().unwrap();
    let bundle = temp.path();
    let scripts = bundle.join("scripts");
    for name in sealed_assets().chain([
        "scripts/spawn-worker.sh",
        "scripts/spawn-codex.sh",
        "scripts/lib/locate-daemon-bin.sh",
        "scripts/lib/repo-root.sh",
        "scripts/lib/spawn-codex-headless.sh",
        "scripts/lib/agent-scope.sh",
        "scripts/lib/systemd-user.sh",
        "scripts/lib/bounded-run.sh",
        "roles/builder.json",
        "roles/judge.json",
    ]) {
        let path = bundle.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "fixture").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    }
    for dir in [scripts.join("lib"), bundle.join("hooks")] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
    }
    // Ordinary CI cannot install a root-owned bundle. Supply the supervisor
    // ownership check for this fixture while exercising real read access,
    // file types and permissions as the unprivileged test process.
    let file = |path: &Path| {
        path.symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.mode() & 0o022 == 0)
    };
    let directory = |path: &Path| {
        path.symlink_metadata()
            .is_ok_and(|m| m.is_dir() && m.mode() & 0o022 == 0)
    };
    let verify = || verify_guard_bundle(&scripts, file, directory);
    assert_eq!(verify(), Ok(()));
    for name in [
        "hooks/guard-codex-bridge.sh",
        "hooks/guard-loom-workflow.sh",
        "scripts/lib/canonical-path.sh",
        "scripts/lib/spawn-codex-headless.sh",
        "scripts/lib/agent-scope.sh",
        "scripts/lib/systemd-user.sh",
        "scripts/lib/bounded-run.sh",
    ] {
        let path = bundle.join(name);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(file(&path), "the protection check alone accepts {name}");
        assert!(verify().is_err(), "{name} must be readable by the stage");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    }
    let classifier = scripts.join("lib/classify-error.sh");
    fs::write(&classifier, "fixture classifier").unwrap();
    fs::set_permissions(&classifier, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(verify(), Ok(()));
    for mode in [0o000, 0o666] {
        fs::set_permissions(&classifier, fs::Permissions::from_mode(mode)).unwrap();
        assert!(verify().is_err(), "classifier with mode {mode:o}");
    }
    fs::remove_file(&classifier).unwrap();
    symlink(bundle.join("hooks/guard-codex-bridge.sh"), &classifier).unwrap();
    assert!(verify().is_err(), "classifier cannot be a symlink");
    fs::remove_file(&classifier).unwrap();
    assert_eq!(verify(), Ok(()), "protected absence is permitted");
}

#[test]
fn admission_requires_protected_self_contained_git_configuration() {
    let stage = Stage::new();
    let config = stage.clone.join(".git/config");
    let common = stage.clone.join(".git/commondir");
    fs::set_permissions(&config, fs::Permissions::from_mode(0o666)).unwrap();
    assert_eq!(
        verify_git_config(&stage.clone, protected_file),
        Err("replay requires protected local Git configuration")
    );

    // Ordinary CI cannot install supervisor-owned paths. Exercise the
    // protected-source check with the exact fixture path as the trust root,
    // and use real Git to detect all config indirections.
    fs::set_permissions(stage.clone.join(".git"), fs::Permissions::from_mode(0o1777)).unwrap();
    let protected = |path: &Path| path == config || path == common;
    assert_eq!(
        verify_git_config(&stage.clone, protected),
        Err("replay requires a protected Git common directory binding")
    );
    fs::write(&common, ".\n").unwrap();
    assert_eq!(
        verify_git_config(&stage.clone, |path| path == config),
        Err("replay requires a protected Git common directory binding")
    );
    fs::write(&common, "../other.git\n").unwrap();
    assert_eq!(
        verify_git_config(&stage.clone, protected),
        Err("replay requires a protected Git common directory binding")
    );
    fs::write(&common, ".\n").unwrap();
    assert_eq!(verify_git_config(&stage.clone, protected), Ok(()));
    let included = stage.clone.join(".git/transport.config");
    fs::write(&included, "# Empty at handoff, but stage-writable later.\n").unwrap();
    // The config can resolve to a matching origin now while a conditional
    // include becomes active later or a previously absent include appears.
    for (key, value) in [
        ("include.path", "transport.config"),
        ("includeIf.onbranch:future.path", "later.config"),
        ("extensions.worktreeConfig", "true"),
    ] {
        git(&stage.clone, &["config", "--file", ".git/config", key, value]).unwrap();
        assert_eq!(
            verify_git_config(&stage.clone, protected),
            Err("replay Git configuration must be self-contained"),
            "{key}"
        );
        git(&stage.clone, &["config", "--file", ".git/config", "--unset-all", key]).unwrap();
    }
    assert_eq!(verify_git_config(&stage.clone, protected), Ok(()));

    git(
        &stage.clone,
        &[
            "config",
            "--file",
            ".git/config",
            "--unset-all",
            "remote.origin.url",
        ],
    )
    .unwrap();
    fs::create_dir_all(stage.clone.join(".git/remotes")).unwrap();
    fs::write(
        stage.clone.join(".git/remotes/origin"),
        "URL: http://127.0.0.1:3123/fixture/replay.git\n",
    )
    .unwrap();
    assert_eq!(
        git(&stage.clone, &["remote", "get-url", "origin"]).unwrap(),
        "http://127.0.0.1:3123/fixture/replay.git\n"
    );
    assert_eq!(
        verify_git_config(&stage.clone, protected),
        Err("replay Git origin must be declared in protected local configuration")
    );
}

#[test]
fn admission_requires_the_bundle_codex_even_if_another_installation_exists() {
    let stage = Stage::new();
    let packaged = stage.scripts.parent().unwrap().join("bin/codex");
    let stale = stage.temp.path().join("host-bin/codex");
    fs::create_dir_all(packaged.parent().unwrap()).unwrap();
    fs::create_dir_all(stale.parent().unwrap()).unwrap();
    fs::write(&stale, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&stale, fs::Permissions::from_mode(0o755)).unwrap();
    let search_path =
        std::env::join_paths([stale.parent().unwrap(), packaged.parent().unwrap()]).unwrap();
    let protected = |path: &Path| path == packaged || path == stale;
    assert_eq!(crate::fs_util::find_executable_in("codex", &search_path), Some(stale.clone()));
    // A protected but unrelated installation cannot certify the bundle.
    assert!(verify_packaged_codex(&stage.scripts, protected).is_err());

    fs::write(&packaged, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&packaged, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(crate::fs_util::find_executable_in("codex", &search_path), Some(stale.clone()));
    assert_eq!(verify_packaged_codex(&stage.scripts, protected), Ok(()));
    assert!(verify_packaged_codex(&stage.scripts, |_| false).is_err());
    fs::set_permissions(&packaged, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(verify_packaged_codex(&stage.scripts, |p| p == packaged).is_err());
}

#[test]
fn replay_hook_command_pins_bundle_paths_and_quotes_workspace_as_data() {
    let command = hook_command(
        Path::new("/bundle/hooks/guard-codex-bridge.sh"),
        Path::new("/replay/job's clone"),
        Path::new("/bundle/bin/loom-daemon"),
        "judge",
    )
    .unwrap();
    assert!(command.contains("LOOM_DAEMON_SELF_BIN='/bundle/bin/loom-daemon'"));
    assert!(command.contains("LOOM_ROLE='judge'"));
    assert!(command.contains("/bin/bash '/bundle/hooks/guard-codex-bridge.sh'"));
    let workspace = crate::shell_quote::shell_quote("/replay/job's clone");
    assert!(command.contains(&format!("--project-root {workspace}")));
    assert!(command.ends_with("--loom-hook-version 1 --replay-protected"));
}

fn proc_stat(parent: u32, ticks: u64) -> String {
    format!("17 (test process with ) character) S {parent} {} {ticks}", ["0"; 17].join(" "))
}

#[test]
fn hook_verifier_stops_at_the_signed_worker_and_refuses_bad_ancestry() {
    let stage = Stage::new();
    let record = stage.authenticate();
    let worker = &record.process;
    let child = Process {
        pid: worker.pid + 2,
        start_ticks: worker.start_ticks + 5,
        ..worker.clone()
    };
    let intermediate = worker.pid + 1;
    let read = |pid| {
        if pid == child.pid {
            Ok(proc_stat(intermediate, child.start_ticks))
        } else if pid == intermediate {
            Ok(proc_stat(worker.pid, worker.start_ticks + 1))
        } else if pid == worker.pid {
            Ok(proc_stat(1, worker.start_ticks))
        } else {
            panic!("must not read the supervisor after matching the signed worker")
        }
    };
    assert!(record.verify_process(&child, PROFILE, NOW).is_err());
    record
        .verify_hook_process(&child, PROFILE, NOW, read)
        .unwrap();
    assert!(record
        .verify_hook_process(worker, PROFILE, NOW, read)
        .is_err());
    assert!(record
        .verify_hook_process(&child, "unconfined", NOW, read)
        .is_err());
    assert!(record
        .verify_hook_process(&child, PROFILE, NOW + 10_000, read)
        .is_err());
    let outside_namespace = Process {
        mount_namespace: worker.mount_namespace + 1,
        ..child.clone()
    };
    assert!(record
        .verify_hook_process(&outside_namespace, PROFILE, NOW, read)
        .is_err());
    for refused in [
        Ok(proc_stat(0, child.start_ticks)),
        Err(std::io::ErrorKind::PermissionDenied.into()),
    ] {
        let read = |_| {
            refused
                .as_ref()
                .cloned()
                .map_err(|e: &std::io::Error| e.kind().into())
        };
        assert!(record
            .verify_hook_process(&child, PROFILE, NOW, read)
            .is_err());
    }
    let recycled_worker = |pid| {
        if pid == worker.pid {
            Ok(proc_stat(1, worker.start_ticks + 42))
        } else {
            read(pid)
        }
    };
    assert!(record
        .verify_hook_process(&child, PROFILE, NOW, recycled_worker)
        .is_err());
}

#[test]
fn ancestor_walk_reads_the_real_parent_and_its_start_time() {
    let mut parent = Process::current().unwrap();
    parent.pid = std::os::unix::process::parent_id();
    parent.start_ticks = crate::allocator::procfs::start_time_ticks(parent.pid).unwrap();
    assert!(has_worker_ancestor(std::process::id(), &parent, |pid| {
        fs::read_to_string(format!("/proc/{pid}/stat"))
    })
    .unwrap());
}

#[test]
fn namespace_ids_are_read_from_the_link_text_and_equal_the_stat_inode() {
    let proc = Process::current().unwrap();
    for (kind, id) in [
        ("pid", proc.pid_namespace),
        ("mnt", proc.mount_namespace),
        ("net", proc.net_namespace),
    ] {
        let path = format!("/proc/self/ns/{kind}");
        assert_eq!(id, fs::metadata(&path).unwrap().ino(), "{path}");
        assert_eq!(namespace_id(kind, fs::read_link(&path).unwrap()), Ok(id));
    }
}

#[test]
fn namespace_id_refuses_all_but_the_expected_kind_and_a_decimal_inode() {
    assert_eq!(namespace_id("pid", "pid:[4026531836]"), Ok(4_026_531_836));
    assert_eq!(namespace_id("mnt", "mnt:[0]"), Ok(0));
    assert_eq!(namespace_id("net", format!("net:[{}]", u64::MAX)), Ok(u64::MAX));
    for text in [
        "",
        "pid",
        "pid:",
        "pid:[",
        "pid]",
        "pid:[]",
        "[4026531836]",
        "pid:4026531836]",
        "pid:[4026531836",
        "pid:[4026531836]]",
        "pid:[4026531836] ",
        " pid:[4026531836]",
        "xpid:[4026531836]",
        "pid::[4026531836]",
        "pid:[-1]",
        "pid:[+1]",
        "pid:[ 1]",
        "pid:[1 ]",
        "pid:[1\n]",
        "pid:[1.0]",
        "pid:[1_0]",
        "pid:[0x1]",
        "pid:[１]",
        "pid:[18446744073709551616]",
        "pid:[99999999999999999999999999999999999]",
    ] {
        assert_eq!(namespace_id("pid", text), Err("cannot identify worker process"), "{text:?}");
    }
    for kind in ["mnt", "net", "user", "cgroup", "pidns", "pi", ""] {
        assert_eq!(
            namespace_id(kind, "pid:[4026531836]"),
            Err("cannot identify worker process"),
            "{kind:?}"
        );
    }
    assert_eq!(
        namespace_id("pid", OsStr::from_bytes(b"pid:[\xff]")),
        Err("cannot identify worker process")
    );
}
