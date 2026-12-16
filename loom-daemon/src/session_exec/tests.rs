use super::*;
use std::io::{Cursor, Read};

struct Split {
    bytes: Vec<u8>,
    chunk: usize,
}
impl Read for Split {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let n = self.chunk.min(self.bytes.len()).min(out.len());
        out[..n].copy_from_slice(&self.bytes[..n]);
        self.bytes.drain(..n);
        Ok(n)
    }
}

#[test]
fn acknowledgement_does_not_change_worker_stderr_at_any_chunk_boundary() {
    let marker = ack("test-unique-invocation");
    let output = b"partial\xff stderr\nmore bytes";
    let mut input = output[..7].to_vec();
    input.extend(&marker);
    input.extend(&output[7..]);
    for chunk in 1..input.len() {
        let mut result = Vec::new();
        let outcome = host::forward_stderr(
            Split {
                bytes: input.clone(),
                chunk,
            },
            &mut result,
            None,
            "test-unique-invocation",
        )
        .unwrap();
        assert_eq!(result, output);
        assert_eq!(outcome, Some(host::WorkerExit::Clean));
    }
}

#[test]
fn another_invocation_cannot_acknowledge_cleanup() {
    let other = ack("sibling");
    let mut result = Vec::new();
    let outcome = host::forward_stderr(Cursor::new(&other), &mut result, None, "ours").unwrap();
    assert_eq!(result, other);
    assert_eq!(outcome, None);
}

#[test]
fn a_confirmed_prelaunch_refusal_is_the_workers_final_frame() {
    use host::WorkerExit;
    let refused = unlaunched_ack("dispatch");
    for (frames, expected) in [
        (refused.clone(), Some(WorkerExit::NeverLaunched)),
        ([refused.as_slice(), &ack("dispatch")].concat(), Some(WorkerExit::Clean)),
        ([refused.as_slice(), b"more stderr"].concat(), None),
        (unlaunched_ack("other"), None),
    ] {
        for chunk in 1..=frames.len() {
            let input = Split {
                bytes: frames.clone(),
                chunk,
            };
            let outcome = host::forward_stderr(input, std::io::sink(), None, "dispatch").unwrap();
            assert_eq!(outcome, expected);
        }
    }
}

/// #10364: the stale-mount refusal tells the operator what is not mounted
/// where, and the account's own recreate command, on one line. It is prose:
/// the machine-readable cause is `refusal::announce`'s line.
#[test]
fn mount_stale_line_names_the_recreate_command() {
    let state = serde_json::json!({"Config": {"Labels": {"loom.workspace": "/home/u/GitHub"}}});
    let line = host::mount_stale_line("loom-codex-session-agent-3", "/home/u/GitHub/new", &state);
    assert!(line.starts_with(
        "session-exec: /home/u/GitHub/new is not mounted in loom-codex-session-agent-3"
    ));
    assert!(line.contains(
        "accounts session stop agent-3 && loom-daemon accounts session start agent-3 \
         --mount-workspace /home/u/GitHub"
    ));
    assert!(!line.contains('\n'));
    assert!(!line.starts_with('#'), "not a marker: {line}");
}

/// #10364, #10455: one `docker inspect` answers both pre-exec questions.
/// Whether the container is running fails closed, and a refusal is named
/// `SESSION_DOWN` only when docker said so: a failed inspect (no such
/// container) or an answer that is not a running container. A probe that was
/// abandoned (deadline, signal, launcher gone) says nothing about the
/// container, so it refuses unnamed, and never as a stale mount.
#[test]
fn preflight_names_a_refusal_only_when_docker_answered() {
    use host::{preflight, Preflight, Probed};
    assert_eq!(preflight(&Probed::Abandoned, "/w/repo"), Preflight::Unknown);
    assert_eq!(
        preflight(&Probed::Failed, "/w/repo"),
        Preflight::NotRunning,
        "no such container"
    );
    for answer in [
        "",
        "true",
        "false",
        "[]",
        "not json",
        r#"[{"State":{"Running":false},"Mounts":[{"Destination":"/w"}]}]"#,
        r#"[{"State":{"Running":true,"Restarting":true},"Mounts":[{"Destination":"/w"}]}]"#,
    ] {
        assert_eq!(
            preflight(&Probed::Answered(answer.into()), "/w/repo"),
            Preflight::NotRunning,
            "{answer:?}"
        );
    }
}

/// #10364: a running container is dispatched into only when one of its
/// mounts covers the workdir, component-wise; a private clone always is.
#[test]
fn preflight_reads_the_mounts_from_the_same_inspect() {
    use host::{Preflight, Probed};
    let preflight = |inspect: Option<&str>, workdir| {
        host::preflight(&Probed::Answered(inspect.unwrap().into()), workdir)
    };
    let running = |mounts: &str, labels: &str| {
        format!(
            r#"[{{"State":{{"Running":true}},"Config":{{"Labels":{labels}}},"Mounts":{mounts}}}]"#
        )
    };
    let host_mode = running(r#"[{"Type":"bind","Destination":"/w/repo"}]"#, "{}");
    assert!(matches!(preflight(Some(&host_mode), "/w/repo"), Preflight::Ready(_)));
    assert!(matches!(
        preflight(Some(&host_mode), "/w/repo/.loom/worktrees/issue-1"),
        Preflight::Ready(_)
    ));
    for unmounted in ["/w/repository", "/w/new", "/w"] {
        assert!(
            matches!(preflight(Some(&host_mode), unmounted), Preflight::MountStale(_)),
            "{unmounted}"
        );
    }
    let private = running("[]", r#"{"loom.workspace-mode":"private-clone"}"#);
    assert!(matches!(preflight(Some(&private), "/workspace/repo"), Preflight::Ready(_)));
}

/// #13916: a host-resolved token rides on the `docker exec` child's
/// environment, named in argv only as a bare `--env GH_TOKEN`.
#[test]
fn host_exec_sets_child_env_on_the_docker_child_never_in_argv() {
    const SECRET: &str = "ghs_hostTESTONLY13916";
    let args = HostArgs {
        owner_pid: None,
        container: "c".into(),
        workdir: "/workspace/repo".into(),
        env: vec!["GH_TOKEN".into(), "LOOM_ROLE=builder".into()],
        child_env: vec![("GH_TOKEN".into(), SECRET.into())],
        stderr_file: None,
        command: vec!["git".into(), "fetch".into()],
    };
    let command = host::exec_command(&args, "id-1");
    let argv: Vec<String> = command
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert!(
        argv.windows(2)
            .any(|w| w[0] == "--env" && w[1] == "GH_TOKEN"),
        "{argv:?}"
    );
    assert!(!argv.iter().any(|a| a.contains(SECRET)), "token leaked into argv");
    let envs: Vec<(String, Option<String>)> = command
        .get_envs()
        .map(|(k, v)| {
            (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned()))
        })
        .collect();
    assert_eq!(envs, vec![("GH_TOKEN".into(), Some(SECRET.into()))]);
}

/// #16155: the shared seat binding treats exactly the expected read-write
/// state binds as seat state. Every other mount's host source reaches the
/// kind's mount check — including a read-only bind at a state destination,
/// which is no state mount.
#[test]
fn seat_binding_passes_every_non_state_mount_source_to_the_mount_check() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("alice/data");
    std::fs::create_dir_all(&data).unwrap();
    let state = serde_json::json!({
        "Id": "abc123", "Image": format!("sha256:{}", "d".repeat(64)),
        "Config": {"Image": "img:1", "Labels": {
            "loom.session-runtime": "opencode", "loom.containment": "opencode-session",
            "loom.session-posture": "container-boundary-v1"}},
        "HostConfig": {"Privileged": false, "CapDrop": ["ALL"],
                       "SecurityOpt": ["no-new-privileges"]},
        "Mounts": [
            {"Type": "bind", "Source": data.canonicalize().unwrap(), "RW": true,
             "Destination": "/home/loom/.loom-opencode-seat/data"},
            {"Type": "bind", "Source": "/ws/repo", "RW": true, "Destination": "/ws/repo"},
            {"Type": "bind", "Source": "/opt/pdk", "RW": false, "Destination": "/opt/pdk"},
            {"Type": "bind", "Source": "/srv/ro-config", "RW": false,
             "Destination": "/home/loom/.loom-opencode-seat/config"},
        ],
    });
    let mut args = HostArgs {
        owner_pid: None,
        container: "loom-opencode-session-alice".into(),
        workdir: "/ws".into(),
        env: vec![],
        child_env: vec![],
        stderr_file: None,
        command: vec![],
    };
    let mut checked = Vec::new();
    host::bind_seat_launch(
        &mut args,
        &state,
        "OpenCode",
        "opencode",
        "opencode-session",
        &[("/home/loom/.loom-opencode-seat/data", &data, "data directory")],
        |sources| {
            checked = sources
                .iter()
                .map(|source| source.display().to_string())
                .collect();
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(checked, ["/ws/repo", "/opt/pdk", "/srv/ro-config"]);
    assert_eq!(args.container, "abc123", "the exec targets the inspected instance");
}

/// #16155: a container missing one of its state mounts is refused in the
/// kind's own words, before any mount check runs.
#[test]
fn seat_binding_refuses_a_missing_state_mount_in_the_kinds_words() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("alice/data");
    let config = dir.path().join("alice/config");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&config).unwrap();
    let state = serde_json::json!({
        "Id": "abc123", "Image": format!("sha256:{}", "d".repeat(64)),
        "Config": {"Image": "img:1", "Labels": {
            "loom.session-runtime": "opencode", "loom.containment": "opencode-session",
            "loom.session-posture": "container-boundary-v1"}},
        "HostConfig": {"Privileged": false, "CapDrop": ["ALL"],
                       "SecurityOpt": ["no-new-privileges"]},
        "Mounts": [
            {"Type": "bind", "Source": data.canonicalize().unwrap(), "RW": true,
             "Destination": "/home/loom/.loom-opencode-seat/data"},
        ],
    });
    let mut args = HostArgs {
        owner_pid: None,
        container: "loom-opencode-session-alice".into(),
        workdir: "/ws".into(),
        env: vec![],
        child_env: vec![],
        stderr_file: None,
        command: vec![],
    };
    let error = host::bind_seat_launch(
        &mut args,
        &state,
        "OpenCode",
        "opencode",
        "opencode-session",
        &[
            ("/home/loom/.loom-opencode-seat/data", &data, "data directory"),
            ("/home/loom/.loom-opencode-seat/config", &config, "config directory"),
        ],
        |_| -> anyhow::Result<()> {
            unreachable!("a missing state mount must refuse before the mount check")
        },
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "OpenCode seat does not mount its registered config directory"
    );
    assert_eq!(args.container, "loom-opencode-session-alice", "nothing was bound");
}

/// #17271: `forward_gateway_env` forwards `LOOM_GH_GATEWAY_DIR` by name into
/// host-mode Codex, Claude seat and OpenCode seat containers when the host's
/// gateway directory is actually mounted there, warns without refusing an
/// older container that predates the mount, and never touches a private-clone
/// container (which mounts `/run/loom/.loom/gh-config-gateway` at create time).
#[test]
fn forward_gateway_env_forwards_only_when_mounted_and_never_into_private_clones() {
    use std::ffi::OsStr;
    let host_args = || HostArgs {
        owner_pid: None,
        container: "loom-codex-session-agent-16".into(),
        workdir: "/w/repo".into(),
        env: vec![],
        child_env: vec![],
        stderr_file: None,
        command: vec![],
    };
    let gw = "/d/.loom/gh-config-gateway";

    // Mounted in a host-mode container: forwarded by name, no warning.
    let mounted_state = serde_json::json!({
        "Config": {"Labels": {"loom.session-posture": "container-boundary-v1"}},
        "Mounts": [{"Type": "bind", "Source": gw, "Destination": gw, "RW": false}],
    });
    let mut args = host_args();
    assert!(host::forward_gateway_env(&mut args, &mounted_state, Some(OsStr::new(gw))).is_none());
    assert_eq!(args.env, vec!["LOOM_GH_GATEWAY_DIR"]);

    // Already present: not duplicated.
    assert!(host::forward_gateway_env(&mut args, &mounted_state, Some(OsStr::new(gw))).is_none());
    assert_eq!(args.env, vec!["LOOM_GH_GATEWAY_DIR"]);

    // Older live container without the mount: non-fatal warning, not forwarded.
    let unmounted_state = serde_json::json!({
        "Config": {"Labels": {"loom.session-posture": "container-boundary-v1"}},
        "Mounts": [{"Type": "bind", "Source": "/d/.loom/gh-config", "Destination": "/d/.loom/gh-config", "RW": false}],
    });
    let mut args = host_args();
    let warning = host::forward_gateway_env(&mut args, &unmounted_state, Some(OsStr::new(gw)))
        .expect("expected warning for unmounted gateway");
    assert!(warning.contains("LOOM_GH_GATEWAY_DIR"), "{warning}");
    assert!(args.env.is_empty());

    // Private-clone container: untouched (owns its own container path).
    let private_state = serde_json::json!({
        "Config": {"Labels": {"loom.workspace-mode": "private-clone"}},
        "Mounts": [],
    });
    let mut args = host_args();
    assert!(host::forward_gateway_env(&mut args, &private_state, Some(OsStr::new(gw))).is_none());
    assert!(args.env.is_empty());

    // Unset on host: no-op.
    let mut args = host_args();
    assert!(host::forward_gateway_env(&mut args, &unmounted_state, None).is_none());
    assert!(args.env.is_empty());
}
