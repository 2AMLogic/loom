use super::*;

#[test]
fn sealed_hooks_use_only_the_supplied_policy_and_require_a_declaration() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    for name in [".loom-project/roles", ".loom/roles"] {
        let ws_roles = ws.join(name);
        std::fs::create_dir_all(&ws_roles).unwrap();
        write_role(&ws_roles, "judge", r#"{"toolPolicy":{"allowedCapabilities":["*"]}}"#);
    }
    write_role(dir.path(), "judge", r#"{"toolPolicy":{"allowedCapabilities":[]}}"#);

    let policy = |roles_dir_only| PolicyArgs {
        role: Some("judge".to_string()),
        workspace: Some(ws.clone()),
        roles_dir: vec![dir.path().to_path_buf()],
        roles_dir_only,
        json: false,
    };
    for (command, path) in [
        (Some("gh secret list".to_string()), None),
        (None, Some("/fixture/.ssh/authorized_keys".to_string())),
    ] {
        let check = |roles_dir_only| CheckArgs {
            policy: policy(roles_dir_only),
            command: command.clone(),
            path: path.clone(),
        };
        assert!(check(false)
            .verdict_for_home(Some("/fixture".into()))
            .is_none());
        let reason = check(true)
            .verdict_for_home(Some("/fixture".into()))
            .unwrap();
        assert!(reason.contains(dir.path().join("judge.json").to_str().unwrap()));
    }

    write_role(dir.path(), "judge", "{}");
    let check = CheckArgs {
        policy: policy(true),
        command: Some("gh pr view 3".into()),
        path: None,
    };
    assert!(check.verdict().is_some());
    std::fs::remove_file(dir.path().join("judge.json")).unwrap();
    assert!(check.verdict().is_some());
}
