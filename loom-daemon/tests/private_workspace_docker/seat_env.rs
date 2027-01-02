//! A real seat container's view of the host's `accounts.session.seatEnv`:
//! the Codex class's secret file bound read-only at the fixed in-seat path,
//! and the configured variable naming that path.
use super::{checked, docker, Fixture};
use serde_json::Value;
use std::path::Path;
use std::process::Output;

const VARIABLE: &str = "EXAMPLE_SERVICE_KEY_FILE";
const IN_SEAT_PATH: &str = "/run/loom-seat/secret";

/// `accounts session start <name> --private-clone …` with the machine-level
/// defaults file and the seat secrets directory pointed at the fixture's.
fn start(f: &Fixture, name: &str, defaults: &Path, secrets: &Path) -> Output {
    f.command(&[
        "session",
        "start",
        name,
        "--private-clone",
        &f.repository,
        "--image",
        &f.image,
        "--json",
    ])
    .env("LOOM_CONFIG_DEFAULTS_FILE", defaults)
    .env("LOOM_SEAT_SECRETS_DIR", secrets)
    .output()
    .unwrap()
}

fn owner_only(path: &Path, content: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, content).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

fn defaults(f: &Fixture, file: &str, codex: &Path, claude: &Path) -> std::path::PathBuf {
    let path = f.root.path().join(file);
    let tier = serde_json::json!({ "accounts": { "session": { "seatEnv": {
        "passthrough": ["EXAMPLE_SERVICE_URL"],
        "secretFile": {
            "variable": VARIABLE,
            "classes": { "codex": codex, "claude": claude }
        }
    } } } });
    std::fs::write(&path, tier.to_string()).unwrap();
    path
}

#[test]
#[ignore = "requires Docker; explicitly run by CI"]
fn a_seat_gets_its_class_file_read_only_and_the_variable_naming_the_in_seat_path() {
    use std::os::unix::fs::PermissionsExt;

    let f = Fixture::new();
    let (configured, plain, refused) = (&f.names[0], &f.names[1], &f.names[2]);
    let secrets = f.root.path().join("seat-secrets");
    std::fs::create_dir_all(&secrets).unwrap();
    std::fs::set_permissions(&secrets, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (codex, claude) = (secrets.join("codex.key"), secrets.join("claude.key"));
    owner_only(&codex, "codex-class-fixture");
    owner_only(&claude, "claude-class-fixture");
    let tier = defaults(&f, "defaults.json", &codex, &claude);

    let started: Value =
        serde_json::from_str(&checked(start(&f, configured, &tier, &secrets))).unwrap();
    assert_eq!(started["config"]["seat_secret"]["variable"], VARIABLE, "{started}");

    // The variable names the fixed in-seat path, never the host one.
    assert_eq!(f.exec(configured, &format!("printenv {VARIABLE}")).trim(), IN_SEAT_PATH);
    // The file is the Codex class's, owner-only, and cannot be written or
    // replaced from inside the seat.
    assert_eq!(
        f.exec(configured, &format!("stat -c '%a %F' \"${VARIABLE}\""))
            .trim(),
        "600 regular file"
    );
    assert_eq!(
        f.exec(configured, &format!("cat \"${VARIABLE}\"")).trim(),
        "codex-class-fixture"
    );
    let probe = format!(
        "for op in 'echo x > {IN_SEAT_PATH}' 'rm -f {IN_SEAT_PATH}' 'mv {IN_SEAT_PATH} /tmp/k'; \
         do if sh -c \"$op\" 2>/dev/null; then echo \"did: $op\"; fi; done; echo done"
    );
    assert_eq!(f.exec(configured, &probe).trim(), "done");
    assert_eq!(std::fs::read_to_string(&codex).unwrap(), "codex-class-fixture");

    // Docker's own inventory: one read-only bind of exactly that host file.
    let container = format!("loom-codex-session-{configured}");
    let mounts: Value =
        serde_json::from_str(&docker(&["inspect", "--format", "{{json .Mounts}}", &container]))
            .unwrap();
    let bound: Vec<&Value> = mounts
        .as_array()
        .unwrap()
        .iter()
        .filter(|mount| mount["Destination"] == IN_SEAT_PATH)
        .collect();
    assert_eq!(bound.len(), 1, "{mounts}");
    assert_eq!(bound[0]["RW"], false, "{mounts}");
    assert!(
        bound[0]["Source"]
            .as_str()
            .is_some_and(|source| source.ends_with("/seat-secrets/codex.key")),
        "{mounts}"
    );
    // No other class's file is anywhere in the seat.
    assert!(!mounts.to_string().contains("claude.key"), "{mounts}");

    // Drive the supervised job through Loom, selecting an additional clone
    // rather than relying on the primary repository or the launcher scope.
    let other = super::publish(&f, "other", "second");
    let run = |args: &[&str]| {
        checked(
            f.command(args)
                .env("LOOM_CONFIG_DEFAULTS_FILE", &tier)
                .env("LOOM_SEAT_SECRETS_DIR", &secrets)
                .env("LOOM_REPO", "parent/repo")
                .env("LOOM_ISSUE", "7")
                .env("EXAMPLE_SERVICE_URL", "https://service.invalid")
                .output()
                .unwrap(),
        )
    };
    run(&[
        "session",
        "start",
        configured,
        "--private-clone",
        &other,
        "--image",
        &f.image,
        "--json",
    ]);
    let job = run(&[
        "session",
        "job",
        configured,
        "--kind",
        "role",
        "--owner",
        "docker-proof",
        "--repository",
        &other,
        "--issue",
        "42",
        "--",
        "sh",
        "-c",
        "echo \"$EXAMPLE_SERVICE_URL $LOOM_REPO $LOOM_ISSUE $EXAMPLE_SERVICE_KEY_FILE\"",
    ]);
    assert!(
        job.contains(&format!("https://service.invalid other/second 42 {IN_SEAT_PATH}")),
        "{job}"
    );

    // A seat started with no such configuration has neither the variable nor
    // the mount.
    f.start(plain);
    assert_eq!(
        f.exec(plain, &format!("printenv {VARIABLE} || echo unset"))
            .trim(),
        "unset"
    );
    assert_eq!(
        f.exec(plain, &format!("test -e {IN_SEAT_PATH} && echo present || echo absent"))
            .trim(),
        "absent"
    );

    // A source outside the secrets directory refuses the creation: no
    // container is left behind.
    let outside = f.root.path().join("outside.key");
    owner_only(&outside, "outside-fixture");
    let tier = defaults(&f, "defaults-outside.json", &outside, &claude);
    let output = start(&f, refused, &tier, &secrets);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("outside the seat secrets directory"), "{stderr}");
    assert!(!stderr.contains("outside-fixture"), "{stderr}");
    let names = docker(&["ps", "-a", "--format", "{{.Names}}"]);
    assert!(!names.contains(&format!("loom-codex-session-{refused}")), "{names}");
}
