//! #12772: unattended recovery of a private session, driven through the fake
//! Docker seam ([`docker::fake`]) so the rules a live engine would otherwise
//! be the only witness to are pinned here: the wrong engine or container is
//! refused, the exclusive account lease is never broken, a stopped container
//! is started (never removed or recreated), a missing one is recreated only
//! against its surviving volume and recorded image, and an operator `stop`
//! holds the account down until an operator `start` lifts it.

use super::*;
use crate::tokens_pool::account_lifecycle::{AccountLifecycle, ProcessCodexRunner};
use crate::tokens_pool::account_registry::{account_inventory, AccountDescriptor, AccountProvider};
use crate::tokens_pool::docker_cli;
use crate::tokens_pool::profile_root_env::ProfileRootEnv;
use crate::tokens_pool::session_hold::{self, OperatorHeld};
use crate::tokens_pool::session_lifecycle::container_name;
use serde_json::{json, Value};
use serial_test::serial;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

const ENGINE: &str = "engine-a";
const IMAGE: &str = "example/private-session:pinned";
const CONTAINER_ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const ORIGINAL_IMAGE_ID: &str =
    "sha256:abababababababababababababababababababababababababababababababab";
const OTHER_ID: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReplacementFailure {
    Create,
    Start,
    Control,
    RemoveOriginal,
    CrashAfterCreate,
    CrashBeforeRemove,
    CrashAfterRemove,
}

/// One fake engine: containers and volumes as `docker inspect` would report
/// them, the local images, and every call made against it.
#[derive(Clone, Default)]
struct Engine {
    id: String,
    containers: BTreeMap<String, Value>,
    /// The `args` column of `docker top` per container.
    processes: BTreeMap<String, Vec<String>>,
    volumes: BTreeMap<String, Value>,
    images: Vec<String>,
    /// The account profile a control report is cross-checked against.
    profile: PathBuf,
    /// Per-container profiles (#14578): a control report is cross-checked
    /// against the profile of the CONTAINER it addresses, so a draw over
    /// several seats sees each seat's own boundary. Containers absent here
    /// fall back to `profile`.
    profiles: BTreeMap<String, PathBuf>,
    /// `docker start` leaves the container stopped (its process exits at once).
    start_dies: bool,
    /// `docker start` hits its deadline (a wedged engine).
    start_times_out: bool,
    /// The verbatim body the fake returns for `private-workspace recover`
    /// execs; `None` answers with an empty published report (#14030).
    recover_response: Option<String>,
    /// Exec records as the Engine API `/exec/{id}/json` would report them
    /// (#14943), keyed by exec id.
    execs: BTreeMap<String, Value>,
    /// Every exec inspection fails: the engine API is unreachable.
    exec_inspect_unreachable: bool,
    /// The verbatim body for `private-workspace rebind` execs (#14357).
    rebind_response: Option<String>,
    /// What the sealed-bundle probe of a configured override image prints
    /// (#14451); `None` fails the probe.
    probe_output: Option<String>,
    /// `docker pull` fails: the image is neither local nor obtainable (#14112).
    pull_fails: bool,
    /// The control-provisioning helper run fails (#14112).
    provision_fails: bool,
    /// The next primary `control` probe fails once (#16550).
    control_fails_once: bool,
    /// Stage of an idle seat replacement at which Docker refuses the operation.
    replacement_failure: Option<ReplacementFailure>,
    /// A worker appears in the seat while an image is being pulled: the seat
    /// changed between a roll's two looks at it (#14112).
    busy_after_pull: bool,
    /// Per-container `private-workspace capabilities` answers (#15397): a
    /// container (by name or id) absent here reports the current-image
    /// answer (`sealed_trust` true); `false` simulates a session image that
    /// predates sealed support.
    sealed_trust: BTreeMap<String, bool>,
    /// Containers whose image answers standing authorizations from the clone
    /// (#17695).
    stale_standing_auth: std::collections::BTreeSet<String>,
    /// Per-container `private-workspace prepare` refusals (#17684), by name:
    /// the `error` text the in-container worker answers with. A container
    /// absent here prepares.
    prepare_refusals: BTreeMap<String, String>,
    calls: Vec<Vec<String>>,
    created: u32,
}

impl Engine {
    fn names(&self) -> String {
        self.containers
            .keys()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn find(&self, target: &str) -> Option<&Value> {
        self.containers
            .get(target)
            .or_else(|| self.containers.values().find(|c| c["Id"] == target))
    }

    fn find_name(&self, target: &str) -> Option<String> {
        self.containers
            .iter()
            .find(|(name, c)| *name == target || c["Id"] == target)
            .map(|(name, _)| name.clone())
    }

    /// Containers attached to the volume (by name) or bind source `source`.
    fn attached(&self, source: &str) -> String {
        self.containers
            .iter()
            .filter(|(_, c)| {
                c["Mounts"].as_array().is_some_and(|mounts| {
                    mounts
                        .iter()
                        .any(|m| m["Name"] == source || m["Source"] == source)
                })
            })
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn handle(&mut self, args: &[&str]) -> Result<String> {
        self.calls
            .push(args.iter().map(ToString::to_string).collect());
        match args {
            ["info", "--format", "{{.ID}}"] => Ok(self.id.clone()),
            ["info", "--format", "{{.OperatingSystem}}"] => Ok("Docker Engine - Community".into()),
            ["container", "ls", "-a", "--format", "{{.Names}}"] => Ok(self.names()),
            ["container", "ls", "-aq", "--no-trunc"] => Ok(self
                .containers
                .values()
                .map(|c| c["Id"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
                .join("\n")),
            ["inspect", target] => {
                let container = self.find(target).context("no such container")?;
                Ok(json!([container]).to_string())
            }
            // The Engine API exec probe's pseudo-argv (docker.rs
            // `exec_inspect_body`): the body of `/exec/{id}/json`, or an
            // error for an inspection that could not answer (#14943).
            ["exec-inspect", id] => {
                if self.exec_inspect_unreachable {
                    bail!("fake Docker: engine API unreachable");
                }
                let record = self.execs.get(*id).context("fake Docker: no such exec")?;
                Ok(record.to_string())
            }
            ["ps", "-a", "--filter", filter, "--format", "{{.Names}}"] => {
                let source = filter
                    .strip_prefix("volume=")
                    .context("unexpected filter")?;
                Ok(self.attached(source))
            }
            ["top", container, "-o", "pid,args"] => {
                let name = self.find_name(container).context("no such container")?;
                let processes = self.processes.get(&name).context("not running")?;
                let mut out = String::from("PID ARGS\n");
                for (i, p) in processes.iter().enumerate() {
                    out.push_str(&format!("{} {p}\n", i + 1));
                }
                Ok(out)
            }
            ["volume", "ls", "--format", "{{.Name}}"] => {
                Ok(self.volumes.keys().cloned().collect::<Vec<_>>().join("\n"))
            }
            ["volume", "inspect", name] => {
                let volume = self.volumes.get(*name).context("no such volume")?;
                Ok(json!([volume]).to_string())
            }
            ["volume", "create", rest @ ..] => {
                let name = rest.last().unwrap();
                self.volumes
                    .insert((*name).to_owned(), volume_json(name, &labels_of(rest)));
                Ok((*name).to_owned())
            }
            ["image", "inspect", "--format", "{{.Id}}", image] => {
                if self.images.iter().any(|i| i == image) {
                    Ok("sha256:0".into())
                } else {
                    bail!("Docker image failed (exit status: 1)")
                }
            }
            ["pull", image] => {
                if self.pull_fails {
                    bail!("fake Docker: pull failed");
                }
                self.images.push((*image).to_owned());
                if self.busy_after_pull {
                    let name = self.containers.keys().next().cloned();
                    if let Some(processes) = name.as_deref().and_then(|n| self.processes.get_mut(n))
                    {
                        processes.push("codex exec".into());
                    }
                }
                Ok(String::new())
            }
            ["start", _] if self.start_times_out => Err(docker_cli::DockerTimedOut {
                subcommand: "start".into(),
                secs: docker_cli::DOCKER_CALL_TIMEOUT.as_secs(),
            }
            .into()),
            ["rename", target, new_name] => {
                let name = self.find_name(target).context("no such container")?;
                anyhow::ensure!(!self.containers.contains_key(*new_name), "name in use");
                let mut state = self.containers.remove(&name).unwrap();
                state["Name"] = json!(format!("/{new_name}"));
                self.containers.insert((*new_name).to_owned(), state);
                if let Some(processes) = self.processes.remove(&name) {
                    self.processes.insert((*new_name).to_owned(), processes);
                }
                Ok(String::new())
            }
            ["start", target] => {
                let container = self.find_name(target).context("no such container")?;
                let state = self
                    .containers
                    .get_mut(&container)
                    .context("no such container")?;
                if !self.start_dies {
                    state["State"]["Running"] = json!(true);
                    self.processes.insert(container, idle_processes());
                }
                Ok(String::new())
            }
            ["run", rest @ ..] if rest.contains(&"--rm") && rest.contains(&"/bin/sh") => self
                .probe_output
                .clone()
                .context("fake Docker: bundle probe failed"),
            ["run", rest @ ..] if rest.contains(&"--rm") => {
                if rest.ends_with(&["private-workspace", "provision-controls"]) {
                    if self.provision_fails && !rest.contains(&ORIGINAL_IMAGE_ID) {
                        bail!("Docker run failed (fake: provisioning)");
                    }
                    Ok(json!({"protocol": PROTOCOL, "status": "ready"}).to_string())
                } else {
                    // The fresh-volume `chown` initializer.
                    Ok(String::new())
                }
            }
            ["run", rest @ ..] => {
                if self.replacement_failure == Some(ReplacementFailure::Create) {
                    bail!("Docker run failed (fake: create)");
                }
                let run = parse_run(rest);
                anyhow::ensure!(!self.containers.contains_key(&run.name), "name in use");
                assert!(
                    self.containers
                        .values()
                        .all(|c| c["State"]["Running"] == false
                            || !run.mounts.iter().any(|m| (m["Destination"] == ROOT
                                || m["Destination"] == PROFILE)
                                && c["Mounts"].as_array().unwrap().contains(m))),
                    "two running owners of a workspace volume or profile"
                );
                self.created += 1;
                let id = format!("{:0>64}", format!("c{}", self.created));
                let name = run.name.clone();
                let start_failed = self.replacement_failure == Some(ReplacementFailure::Start);
                let container = run.inspect(&id, !start_failed);
                self.containers.insert(name.clone(), container);
                if start_failed {
                    bail!("Docker run failed (fake: container created but failed to start)");
                }
                self.processes.insert(name, idle_processes());
                if self.replacement_failure == Some(ReplacementFailure::CrashAfterCreate) {
                    panic!("interrupted after creating the replacement");
                }
                Ok(id)
            }
            ["exec", .., "private-workspace", "setup"] => {
                Ok(json!({"protocol": PROTOCOL, "status": "ready"}).to_string())
            }
            ["exec", target, "loom-daemon", "private-workspace", "control"] => {
                if std::mem::take(&mut self.control_fails_once) {
                    bail!("fake Docker: control probe failed");
                }
                // Addressed by immutable id, never by name.
                if self.replacement_failure == Some(ReplacementFailure::Control)
                    && *target != CONTAINER_ID
                {
                    bail!("replacement control probe failed");
                }
                assert_eq!(target.len(), 64, "control probe must address the container id");
                self.find(target).context("no such container")?;
                let profile = self
                    .find_name(target)
                    .and_then(|name| self.profiles.get(&name).cloned())
                    .unwrap_or_else(|| self.profile.clone());
                let report = bundle::Report {
                    protocol: bundle::CONTROL_PROTOCOL.into(),
                    control_version: bundle::CONTROL_VERSION,
                    status: bundle::Status::Ready,
                    codex_cli: "codex 0.0.0".into(),
                    identity: "ab".repeat(32),
                    profile: bundle::profile_digests(&profile),
                    managed: true,
                };
                Ok(serde_json::to_string(&report)?)
            }
            ["exec", target, "loom-daemon", "private-workspace", "capabilities"] => {
                // #15397: addressed by immutable id like the control probe,
                // and the default answer is a current image.
                assert_eq!(target.len(), 64, "capabilities probe must address the container id");
                let name = self.find_name(target).unwrap_or_default();
                let supported = self.sealed_trust.get(&name).copied().unwrap_or(true);
                let mut report = json!({
                    "sealed_trust": supported,
                    "checked_branch_recovery": true,
                    "job_token_renewal": true,
                });
                if !self.stale_standing_auth.contains(&name) {
                    report["dispatched_standing_auth"] = json!(true);
                }
                Ok(report.to_string())
            }
            ["exec", rest @ ..] if rest.contains(&"prepare") => {
                if let Some(error) = rest.iter().find_map(|arg| self.prepare_refusals.get(*arg)) {
                    return Ok(json!({"protocol": PROTOCOL, "error": error}).to_string());
                }
                Ok(json!({"protocol": PROTOCOL, "revision": "a".repeat(40)}).to_string())
            }
            ["exec", rest @ ..] if rest.contains(&"rebind") => self
                .rebind_response
                .clone()
                .context("no rebind response seeded"),
            ["exec", rest @ ..] if rest.contains(&"recover") => match &self.recover_response {
                Some(body) => Ok(body.clone()),
                None => Ok(json!({
                    "protocol": PROTOCOL,
                    "outcome": {
                        "repository": "https://forge.example/a/b",
                        "cloned": true,
                        "branches": [],
                        "published": [],
                        "discarded": [],
                        "ignored": [],
                        "detached": []
                    }
                })
                .to_string()),
            },
            ["stop", .., container] => {
                let name = self.find_name(container).context("no such container")?;
                self.containers.get_mut(&name).unwrap()["State"]["Running"] = json!(false);
                self.processes.remove(&name);
                Ok(String::new())
            }
            ["rm", container] | ["rm", "-f", container] => {
                if self.replacement_failure == Some(ReplacementFailure::CrashBeforeRemove) {
                    panic!("interrupted before removing the backup");
                }
                if self.replacement_failure == Some(ReplacementFailure::RemoveOriginal)
                    && self
                        .find(container)
                        .is_some_and(|c| c["Id"] == CONTAINER_ID)
                {
                    bail!("Docker rm failed (fake)");
                }
                let name = self.find_name(container).context("no such container")?;
                self.containers.remove(&name);
                self.processes.remove(&name);
                if self.replacement_failure == Some(ReplacementFailure::CrashAfterRemove) {
                    panic!("interrupted after removing the backup");
                }
                Ok(String::new())
            }
            other => bail!("fake Docker: unexpected call {other:?}"),
        }
    }

    /// A live worker in `container`'s process list: the seat is busy.
    fn busy(&mut self, container: &str) {
        if let Some(processes) = self.processes.get_mut(container) {
            processes.push("codex exec".into());
        }
    }

    /// `container`'s process list back to the idle baseline.
    fn idle(&mut self, container: &str) {
        self.processes
            .insert(container.to_owned(), idle_processes());
    }

    /// Calls that change engine state, rendered as `<verb> <object>`.
    fn mutations(&self) -> Vec<String> {
        self.calls
            .iter()
            .filter_map(|call| {
                let args: Vec<&str> = call.iter().map(String::as_str).collect();
                Some(match args.as_slice() {
                    ["start", c] => format!("start {c}"),
                    ["stop", .., c] => format!("stop {c}"),
                    ["rename", c, name] => format!("rename {c} {name}"),
                    ["rm", c] | ["rm", "-f", c] => format!("rm {c}"),
                    ["volume", "create", .., v] => format!("volume create {v}"),
                    ["volume", "rm", v] => format!("volume rm {v}"),
                    ["run", rest @ ..] if rest.contains(&"--rm") => {
                        format!("run --rm {}", rest.last().unwrap())
                    }
                    ["run", rest @ ..] => format!("run {}", parse_run(rest).image),
                    ["exec", .., last] => format!("exec {last}"),
                    _ => return None,
                })
            })
            .collect()
    }
}

fn idle_processes() -> Vec<String> {
    vec![
        "/usr/bin/tini -- /bin/sleep infinity".into(),
        "/bin/sleep infinity".into(),
    ]
}

/// A valid engine exec id for fixtures (`seed` rendered as 64 hex digits).
fn exec_id(seed: u64) -> String {
    format!("{seed:064x}")
}

/// One Engine API exec record as `/exec/{id}/json` reports it (#14943). The
/// `ProcessConfig` payload is deliberately present: classification and the
/// refusal clause must never lean on it.
fn exec_record(id: &str, container: &str, running: bool, exit_code: Value, pid: i64) -> Value {
    json!({
        "ID": id,
        "Running": running,
        "ExitCode": exit_code,
        "Pid": pid,
        "ContainerID": container,
        "ProcessConfig": {"entrypoint": "loom-daemon",
                          "arguments": ["private-workspace", "snapshot"]}
    })
}

/// The stale job of the reported incident (#14943): a finished step's
/// durable lease naming the still-running container, with a live host pid,
/// so only the idle proof can retire it.
fn stale_job(container: &str) -> lease::Job {
    lease::Job {
        owner: "sweep-1".into(),
        kind: JobKind::Sweep,
        issue: None,
        branch: None,
        container_id: container.into(),
        base_revision: "a".repeat(40),
        host_pid: std::process::id(),
        control: String::new(),
        repository: String::new(),
    }
}

fn labels_of(args: &[&str]) -> BTreeMap<String, String> {
    args.windows(2)
        .filter(|w| w[0] == "--label")
        .filter_map(|w| w[1].split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

fn volume_json(name: &str, labels: &BTreeMap<String, String>) -> Value {
    json!({"Name": name, "Driver": "local", "Options": null, "Labels": labels})
}

/// What a `docker run` asked for, enough to answer `docker inspect` for it.
struct Run {
    name: String,
    env: Vec<String>,
    user: String,
    read_only: bool,
    cap_drop: Vec<String>,
    security_opt: Vec<String>,
    mounts: Vec<Value>,
    labels: BTreeMap<String, String>,
    entrypoint: String,
    image: String,
    cmd: Vec<String>,
}

impl Run {
    fn inspect(&self, id: &str, running: bool) -> Value {
        json!({
            "Id": id,
            "Image": ORIGINAL_IMAGE_ID,
            "Name": format!("/{}", self.name),
            "State": {"Running": running, "Restarting": false, "Paused": false},
            "ExecIDs": null,
            "Config": {
                "Image": self.image,
                "Env": self.env,
                "User": self.user,
                "Entrypoint": [self.entrypoint],
                "Cmd": self.cmd,
                "Labels": self.labels,
            },
            "HostConfig": {
                "Privileged": false,
                "ReadonlyRootfs": self.read_only,
                "CapDrop": self.cap_drop,
                "SecurityOpt": self.security_opt,
            },
            "Mounts": self.mounts,
        })
    }
}

fn parse_mount(spec: &str) -> Value {
    let mut kind = "";
    let mut src = "";
    let mut dst = "";
    let mut read_only = false;
    for part in spec.split(',') {
        match part.split_once('=') {
            Some(("type", v)) => kind = v,
            Some(("src", v)) => src = v,
            Some(("dst", v)) => dst = v,
            None if part == "readonly" => read_only = true,
            other => panic!("unexpected mount option {other:?}"),
        }
    }
    match kind {
        "volume" => json!({"Destination": dst, "Type": "volume", "Name": src, "RW": !read_only}),
        "bind" => json!({"Destination": dst, "Type": "bind", "Source": src, "RW": !read_only}),
        other => panic!("unexpected mount type {other}"),
    }
}

fn parse_run(args: &[&str]) -> Run {
    let mut run = Run {
        name: String::new(),
        env: vec![],
        user: String::new(),
        read_only: false,
        cap_drop: vec![],
        security_opt: vec![],
        mounts: vec![],
        labels: BTreeMap::new(),
        entrypoint: String::new(),
        image: String::new(),
        cmd: vec![],
    };
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "-d" | "--read-only" | "--rm" => {
                run.read_only |= args[i] == "--read-only";
                i += 1;
            }
            "--name" => {
                run.name = args[i + 1].into();
                i += 2;
            }
            "--user" => {
                run.user = args[i + 1].into();
                i += 2;
            }
            "--cap-drop" => {
                run.cap_drop.push(args[i + 1].into());
                i += 2;
            }
            "--security-opt" => {
                run.security_opt.push(args[i + 1].into());
                i += 2;
            }
            "--mount" => {
                run.mounts.push(parse_mount(args[i + 1]));
                i += 2;
            }
            "--label" => {
                let (k, v) = args[i + 1].split_once('=').unwrap();
                run.labels.insert(k.into(), v.into());
                i += 2;
            }
            "--env" => {
                run.env.push(args[i + 1].into());
                i += 2;
            }
            "--tmpfs" | "--network" | "--cap-add" | "--restart" | "--memory" | "--memory-swap" => {
                i += 2
            }
            "--entrypoint" => {
                run.entrypoint = args[i + 1].into();
                i += 2;
            }
            image => {
                run.image = image.into();
                run.cmd = args[i + 1..].iter().map(ToString::to_string).collect();
                break;
            }
        }
    }
    run
}

/// The session container `docker::create` would make for `config`, as
/// `docker inspect` reports it, in the given state.
fn session_container(config: &Config, id: &str, running: bool, image: &str) -> Value {
    let mut labels = BTreeMap::new();
    labels.insert("loom.workspace-mode".to_owned(), MODE.to_owned());
    labels.insert("loom.workspace".to_owned(), REPO.to_owned());
    labels.insert("loom.account".to_owned(), config.account.clone());
    labels.insert("loom.repository".to_owned(), config.repository.clone());
    let mut mounts = vec![
        json!({"Destination": ROOT, "Type": "volume", "Name": config.volume, "RW": true}),
        json!({"Destination": PROFILE, "Type": "bind", "Source": config.profile, "RW": true}),
    ];
    for name in bundle::PROFILE_CONTROLS {
        mounts.push(json!({
            "Destination": bundle::control_destination(name),
            "Type": "bind",
            "Source": config.profile.join(name),
            "RW": false,
        }));
    }
    if let Some(bind) = &config.seat_secret {
        mounts.push(json!({
            "Destination": crate::seat_env::IN_SEAT_PATH,
            "Type": "bind", "Source": bind.source, "RW": false,
        }));
    }
    for extra in &config.extra_mounts {
        mounts.push(json!({
            "Destination": extra.container,
            "Type": "bind",
            "Source": extra.host,
            "RW": false,
        }));
    }
    // The origin mirror binds the container was created with (#14680): the
    // host objects directories of exactly the recorded slugs, read-only.
    if !config.mirror_binds.is_empty() {
        let root = mirror::mirror_root().unwrap();
        for slug in &config.mirror_binds {
            mounts.push(json!({
                "Destination": mirror::in_container_objects(slug),
                "Type": "bind",
                "Source": mirror::objects_dir(&root, slug),
                "RW": false,
            }));
        }
    }
    Run {
        name: config.container.clone(),
        env: config
            .seat_secret
            .iter()
            .map(|bind| bind.env_assignment())
            .collect(),
        user: "1000:1000".into(),
        read_only: true,
        cap_drop: vec!["ALL".into()],
        security_opt: vec!["no-new-privileges".into()],
        mounts,
        labels,
        entrypoint: "/usr/bin/tini".into(),
        image: image.into(),
        cmd: vec!["--".into(), "/bin/sleep".into(), "infinity".into()],
    }
    .inspect(id, running)
}

struct Env {
    workspace: tempfile::TempDir,
    _root: tempfile::TempDir,
    _env: ProfileRootEnv,
    account: AccountDescriptor,
    config: Config,
    dir: PathBuf,
    engine: Rc<RefCell<Engine>>,
    _fake: docker::fake::Guard,
}

impl Env {
    fn engine(&self) -> std::cell::Ref<'_, Engine> {
        self.engine.borrow()
    }
    fn with(&self, f: impl FnOnce(&mut Engine)) {
        f(&mut self.engine.borrow_mut());
    }
    fn seed_container(&self, id: &str, running: bool) {
        self.seed_container_on(id, running, IMAGE);
    }
    /// [`Env::seed_container`] with the seat created from `image` (#14112).
    fn seed_container_on(&self, id: &str, running: bool, image: &str) {
        let container = session_container(&self.config, id, running, image);
        self.with(|e| {
            e.containers
                .insert(self.config.container.clone(), container);
            if running {
                e.processes
                    .insert(self.config.container.clone(), idle_processes());
            }
        });
    }
    fn seed_volume(&self) {
        let mut labels = BTreeMap::new();
        labels.insert("loom.account".to_owned(), self.config.account.clone());
        labels.insert("loom.repository".to_owned(), self.config.repository.clone());
        labels
            .insert("loom.profile".to_owned(), self.config.profile.to_string_lossy().into_owned());
        self.with(|e| {
            e.volumes
                .insert(self.config.volume.clone(), volume_json(&self.config.volume, &labels));
        });
    }
    /// List one exec record under the session container's `ExecIDs` and
    /// answer the engine API's `/exec/{id}/json` with `record` (#14943).
    fn seed_exec_for(&self, container: &str, id: &str, record: Value) {
        self.with(|e| {
            e.execs.insert(id.to_owned(), record);
            let state = e.containers.get_mut(container).unwrap();
            let mut ids = state["ExecIDs"].as_array().cloned().unwrap_or_default();
            ids.push(json!(id));
            state["ExecIDs"] = json!(ids);
        });
    }
    fn seed_exec(&self, id: &str, record: Value) {
        self.seed_exec_for(&self.config.container.clone(), id, record);
    }
    fn mutations(&self) -> Vec<String> {
        self.engine().mutations()
    }
    fn recover(&self, image: Option<&str>) -> Result<Status> {
        // A git fork anywhere in this test binary (thousands of tests drive
        // real git in parallel threads) inherits copies of every open
        // descriptor between fork and exec, and can keep this lease's flock
        // alive microseconds past its release (the #9409 transient). A real
        // holder persists; the transient clears, so a bounded retry of the
        // busy error — which `Lease::acquire` reports before any mutation —
        // tells the two apart, exactly like `reacquire` does in tests.rs.
        let mut attempt = 0;
        loop {
            match recover(self.workspace.path(), "alice", image, &|| Ok(())) {
                Err(error) if attempt < 20 && error.to_string().contains("busy") => {
                    attempt += 1;
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                other => return other,
            }
        }
    }

    /// Single-shot recovery for the tests that pin the exact engine-call
    /// sequence, where a retried probe would show up in the record.
    fn recover_strict(&self, image: Option<&str>) -> Result<Status> {
        recover(self.workspace.path(), "alice", image, &|| Ok(()))
    }
    fn held(&self) -> bool {
        session_hold::held_across(std::slice::from_ref(&self.account.credential_reference))
    }
    /// An unattended image roll of alice's seat onto `image` (#14112).
    fn roll_to(&self, image: &str) -> Result<Rolled> {
        roll(self.workspace.path(), "alice", image, &|| Ok(()))
    }
}

/// A configured private account `alice` on a fake engine with nothing on it.
fn setup() -> Env {
    setup_for_repository("https://forge.example/a/b")
}

fn setup_for_repository(repository: &str) -> Env {
    let workspace = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let env = ProfileRootEnv::set(root.path());
    let service = AccountLifecycle::new(workspace.path(), ProcessCodexRunner).unwrap();
    let source_dir = tempfile::tempdir().unwrap();
    let source = source_dir.path().join("auth.json");
    std::fs::write(&source, "fake-secret").unwrap();
    service.import_with_email("alice", &source, None).unwrap();
    let account = account_inventory(workspace.path(), AccountProvider::Codex)
        .unwrap()
        .into_iter()
        .find(|a| a.id.name == "alice")
        .unwrap();
    let profile = account.credential_reference.canonicalize().unwrap();
    for name in bundle::PROFILE_CONTROLS {
        std::fs::write(profile.join(name), name).unwrap();
    }
    let config = Config {
        schema_version: 1,
        account: "alice".into(),
        container: container_name("alice"),
        engine: ENGINE.into(),
        docker_desktop: false,
        repository: repository.into(),
        base: "main".into(),
        repositories: vec![],
        volume: "loom-codex-workspace-alice".into(),
        profile: profile.clone(),
        gh_config: None,
        gh_gateway: None,
        seat_secret: None,
        session_image: None,
        extra_mounts: Vec::new(),
        mirror_binds: Vec::new(),
        image_choice: None,
    };
    let dir = state_dir(&account.credential_reference).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    save(&dir.join("workspace.json"), &config).unwrap();
    let engine = Rc::new(RefCell::new(Engine {
        id: ENGINE.into(),
        images: vec![IMAGE.into()],
        profile,
        ..Engine::default()
    }));
    let handler = engine.clone();
    let fake = docker::fake::install(Box::new(move |args| handler.borrow_mut().handle(args)));
    Env {
        workspace,
        _root: root,
        _env: env,
        account,
        config,
        dir,
        engine,
        _fake: fake,
    }
}

fn message(error: &anyhow::Error) -> String {
    format!("{error:#}")
}

#[cfg(target_os = "linux")]
#[test]
#[serial]
fn an_updated_host_reclaims_the_legacy_uv_venv_before_preparing_a_reused_seat() {
    use crate::env_test_support::EnvGuard;

    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let _environment = EnvGuard::clear(&[
        "CODEX_HOME",
        "LOOM_CODEX_HOME",
        "LOOM_CODEX_PROFILE",
        "LOOM_CODEX_NO_EXEC",
        "LOOM_CODEX_SESSION_EXEC",
        "LOOM_SPAWN_NO_EXPORT",
    ]);
    let _probe = EnvGuard::set("LOOM_CODEX_SESSION_PROBE", "0");
    let env = setup();
    let root = env.workspace.path();
    let git = crate::test_git_helpers::run;
    git(root, &["init", "-q"]);
    git(root, &["remote", "add", "origin", &env.config.repository]);
    install_codex_dispatch_manifest(root);
    super::super::session_lifecycle::mark_session_managed(
        &env.config.profile,
        &env.config.container,
    )
    .unwrap();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);

    let container_tmp = tempfile::tempdir().unwrap();
    let alternate_tmp = tempfile::tempdir().unwrap();
    let legacy = container_tmp.path().join("loom-uv-venv");
    let unrelated = alternate_tmp.path().join("loom-uv-venv");
    std::fs::create_dir(&legacy).unwrap();
    std::fs::create_dir(&unrelated).unwrap();
    std::fs::write(legacy.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
    let sentinel = unrelated.join("keep");
    std::fs::write(&sentinel, "keep").unwrap();
    env.with(|engine| {
        engine.containers.get_mut(&env.config.container).unwrap()["Config"]["Env"] = json!([
            "UV_PROJECT_ENVIRONMENT=/tmp/loom-uv-venv",
            format!("TMPDIR={}", alternate_tmp.path().display())
        ]);
    });

    let engine = env.engine.clone();
    let lease_dir = env.dir.clone();
    let tmp_path = container_tmp.path().to_owned();
    let tmp_override = alternate_tmp.path().to_owned();
    let old_venv = legacy.clone();
    let _engine = docker::fake::install(Box::new(move |args| match args {
        ["exec", CONTAINER_ID, "/usr/bin/find", "-P", "/tmp", find_args @ ..] => {
            assert!(lease::Lease::acquire(&lease_dir).is_err());
            assert_eq!(lease::read(&lease_dir)?.unwrap().container_id, CONTAINER_ID);
            // Run the real cleanup argv, mapping the container's /tmp mount
            // to this test's fixture. The alternate TMPDIR stays distinct.
            let status = std::process::Command::new("/usr/bin/find")
                .arg("-P")
                .arg(&tmp_path)
                .args(find_args)
                .env("TMPDIR", &tmp_override)
                .status()?;
            anyhow::ensure!(status.success(), "legacy venv cleanup failed");
            Ok(String::new())
        }
        ["exec", rest @ ..] if rest.contains(&"prepare") => {
            assert!(!std::fs::symlink_metadata(&old_venv).is_ok_and(|meta| meta.is_dir()));
            engine.borrow_mut().handle(args)
        }
        _ => engine.borrow_mut().handle(args),
    }));
    let prepare = || {
        dispatch::Selection::prepare_named(
            root,
            &env.config,
            JobKind::Role,
            None,
            "test-uv-migration",
            dispatch::ForgeNeed::Any,
        )
    };

    env.with(|engine| {
        engine
            .processes
            .get_mut(&env.config.container)
            .unwrap()
            .push("codex exec".into());
    });
    let error = prepare()
        .err()
        .expect("a busy seat must refuse preparation");
    assert!(error.is::<AccountBusy>(), "{error:#}");
    assert!(legacy.is_dir());
    env.with(|engine| {
        engine
            .processes
            .insert(env.config.container.clone(), idle_processes());
    });

    let selection = prepare().unwrap().unwrap();
    assert!(selection.lease().is_some());
    assert!(!legacy.exists());
    assert!(sentinel.exists());
    assert_eq!(env.engine().containers[&env.config.container]["Id"], CONTAINER_ID);
    drop(selection);

    // A same-named symlink in the legacy location is left intact on reuse.
    std::os::unix::fs::symlink(&unrelated, &legacy).unwrap();
    let selection = prepare().unwrap().unwrap();
    assert!(selection.lease().is_some());
    assert!(std::fs::symlink_metadata(&legacy).unwrap().is_symlink());
    assert!(sentinel.exists());
}

#[test]
#[serial]
fn seat_secrets_inside_the_writable_profile_refuse_provisioning_and_reuse() {
    let env = setup();
    let secrets = env.config.profile.join("seat-secrets");
    std::fs::create_dir(&secrets).unwrap();
    let _guard = crate::env_test_support::EnvGuard::set(crate::seat_env::DIR_ENV, &secrets);
    env.seed_volume();
    // Even a seat without a dedicated bind must not see the other classes.
    for running in [false, true] {
        if running {
            env.seed_container(CONTAINER_ID, true);
        }
        let error = operator_start(&env, None).unwrap_err();
        assert!(message(&error).contains(&secrets.display().to_string()), "{error:#}");
        assert!(env.mutations().is_empty(), "{:?}", env.mutations());
    }
}

#[test]
#[serial]
fn private_dispatch_rechecks_seat_secrets_before_preparing_work() {
    admission(
        None,
        |_| {},
        |env| {
            let secrets = env.config.profile.join("seat-secrets");
            let _guard = crate::env_test_support::EnvGuard::set(crate::seat_env::DIR_ENV, &secrets);
            let error = prepare(env.workspace.path(), &env.config)
                .err()
                .expect("dispatch must refuse an overlapping profile");
            assert!(message(&error).contains("protected host path"), "{error:#}");
            assert!(env.mutations().is_empty(), "{:?}", env.mutations());
        },
    );
}

#[test]
#[serial]
fn seat_secrets_are_checked_before_finishing_or_undoing_an_interrupted_roll() {
    use std::os::unix::fs::symlink;

    for replacement in [false, true] {
        let mut env = setup();
        let safe = tempfile::tempdir().unwrap();
        let secrets = tempfile::tempdir().unwrap();
        let _guard =
            crate::env_test_support::EnvGuard::set(crate::seat_env::DIR_ENV, secrets.path());
        let alias = env.workspace.path().join("data");
        symlink(safe.path(), &alias).unwrap();
        env.config
            .extra_mounts
            .push(crate::tokens_pool::session_image::ExtraMount {
                host: alias.clone(),
                container: "/data".into(),
            });
        save(&env.dir.join("workspace.json"), &env.config).unwrap();
        env.seed_volume();
        env.seed_container_on(CONTAINER_ID, true, LEGACY_LATEST);
        interrupt_roll(&env, replacement);
        let before = env.mutations();
        std::fs::remove_file(&alias).unwrap();
        symlink(secrets.path(), &alias).unwrap();
        for error in [
            env.recover(None).unwrap_err(),
            env.roll_to(&release()).unwrap_err(),
        ] {
            assert!(message(&error).contains("protected host path"), "{error:#}");
            assert_eq!(env.mutations(), before);
        }
    }
}

#[test]
#[serial]
fn seat_secret_mode_change_refuses_restart_recovery_and_roll_before_mutation() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let dir = root.path().canonicalize().unwrap();
    let _guard = crate::env_test_support::EnvGuard::set(crate::seat_env::DIR_ENV, &dir);
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let source = dir.join("codex.key");
    std::fs::write(&source, "fixture").unwrap();
    std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o644)).unwrap();
    for running in [None, Some(false), Some(true)] {
        let mut env = setup();
        env.config.seat_secret = Some(crate::seat_env::SecretBind {
            source: source.clone(),
            variable: "EXAMPLE_KEY_FILE".into(),
        });
        save(&env.dir.join("workspace.json"), &env.config).unwrap();
        env.seed_volume();
        if let Some(running) = running {
            env.seed_container_on(CONTAINER_ID, running, LEGACY_LATEST);
        }
        let error = if running == Some(true) {
            for error in [
                operator_start(&env, None).unwrap_err(),
                env.recover(Some(IMAGE)).unwrap_err(),
                lifecycle::run_job_with(
                    env.workspace.path(),
                    JobArgs {
                        name: "alice".into(),
                        kind: JobKind::Role,
                        owner: "test".into(),
                        issue: Some(42),
                        branch: None,
                        repository: None,
                        command: vec!["true".into()],
                    },
                    |_| panic!("an unsafe seat admitted a job"),
                )
                .unwrap_err(),
            ] {
                assert!(message(&error).contains("0644"), "{error:#}");
            }
            env.with(|e| e.images.push(release()));
            env.roll_to(&release()).unwrap_err()
        } else {
            if running == Some(false) {
                let error = operator_start(&env, None).unwrap_err();
                assert!(message(&error).contains("0644"), "{error:#}");
            }
            env.recover(Some(IMAGE)).unwrap_err()
        };
        assert!(message(&error).contains("0644"), "{error:#}");
        assert!(env.mutations().is_empty(), "{:?}", env.mutations());
        if running == Some(true) {
            assert!(status(env.workspace.path(), "alice").unwrap().running);
            assert!(!stop(env.workspace.path(), "alice", false).unwrap().running);
        }
    }
}

#[test]
#[serial]
#[serial(loom_config_env)]
fn invalid_host_defaults_cannot_remove_a_seat_secret_during_a_roll() {
    use crate::env_test_support::EnvGuard;
    use std::os::unix::fs::PermissionsExt;

    let mut env = setup();
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().canonicalize().unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let source = dir.join("codex.key");
    std::fs::write(&source, "fixture").unwrap();
    std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o600)).unwrap();
    let _guard = EnvGuard::set(crate::seat_env::DIR_ENV, &dir);
    // Only the seat uid can provide a valid recorded file on Linux. Always
    // exercise the refusal to silently roll with unreadable host settings.
    if !cfg!(target_os = "linux") || unsafe { libc::geteuid() } == 1000 {
        env.config.seat_secret = Some(crate::seat_env::SecretBind {
            source,
            variable: "EXAMPLE_KEY_FILE".into(),
        });
        save(&env.dir.join("workspace.json"), &env.config).unwrap();
    }
    env.seed_volume();
    env.seed_container_on(CONTAINER_ID, true, LEGACY_LATEST);
    env.with(|e| e.images.push(release()));
    let defaults = env.workspace.path().join("defaults.json");
    let _tier = EnvGuard::set("LOOM_CONFIG_DEFAULTS_FILE", &defaults);
    for text in ["{", "[]", r#"{"accounts":{"session":false}}"#] {
        std::fs::write(&defaults, text).unwrap();
        let error = env.roll_to(&release()).unwrap_err();
        assert!(message(&error).contains("defaults.json"), "{error:#}");
        assert!(env.mutations().is_empty(), "{:?}", env.mutations());
        assert_eq!(recorded(&env), env.config);
    }
    std::fs::remove_file(&defaults).unwrap();
    assert_eq!(crate::seat_env::read_host().unwrap(), None);
    std::os::unix::fs::symlink("missing", &defaults).unwrap();
    assert!(env.roll_to(&release()).is_err());
    let _bad = EnvGuard::set("LOOM_CONFIG_DEFAULTS_FILE", env.workspace.path());
    assert!(env.roll_to(&release()).is_err());
    assert!(env.mutations().is_empty());
    assert_eq!(recorded(&env), env.config);
}

#[test]
#[serial]
#[serial(loom_config_env)]
fn refused_seat_secret_refresh_never_stops_the_healthy_seat() {
    let env = setup();
    env.seed_volume();
    env.seed_container_on(CONTAINER_ID, true, LEGACY_LATEST);
    env.with(|e| e.images.push(release()));
    let root = tempfile::tempdir().unwrap();
    let defaults = root.path().join("defaults.json");
    let block = json!({"accounts":{"session":{"seatEnv":{"secretFile":{
        "variable":"EXAMPLE_KEY_FILE", "classes":{"codex":root.path().join("missing")}
    }}}}});
    std::fs::write(&defaults, block.to_string()).unwrap();
    let _dir = crate::env_test_support::EnvGuard::set(crate::seat_env::DIR_ENV, root.path());
    let _tier = crate::env_test_support::EnvGuard::set("LOOM_CONFIG_DEFAULTS_FILE", &defaults);
    let error = env.roll_to(&release()).unwrap_err();
    assert!(message(&error).contains("missing"), "{error:#}");
    assert!(env.mutations().is_empty(), "{:?}", env.mutations());
    assert_eq!(env.engine().containers[&env.config.container]["State"]["Running"], true);
}

#[test]
#[serial]
fn a_stopped_private_session_is_started_in_place_never_removed_or_recreated() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, false);
    let status = env.recover(Some(IMAGE)).unwrap();
    assert!(status.running);
    assert_eq!(status.container_id.as_deref(), Some(CONTAINER_ID));
    // The one mutation is `docker start`; the controls are then re-verified.
    // No `rm`, no `run`, no volume change, and no `prepare` (which would
    // clone/fetch/reset over unfinished work on the volume).
    assert_eq!(
        env.mutations(),
        vec![
            format!("start {}", env.config.container),
            "exec setup".to_owned(),
            "exec control".to_owned(),
        ]
    );
    assert!(env
        .engine()
        .calls
        .iter()
        .all(|c| !c.iter().any(|a| a == "prepare")));
    assert!(env.engine().volumes.contains_key(&env.config.volume));
    assert!(env.engine().containers[&env.config.container]["Id"] == CONTAINER_ID);
    // The image hint is irrelevant for a stopped container: none is needed.
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, false);
    assert!(env.recover(None).unwrap().running);
}

#[test]
#[serial]
fn a_missing_private_session_is_recreated_only_against_its_surviving_volume() {
    let env = setup();
    env.seed_volume();
    let status = env.recover(Some(IMAGE)).unwrap();
    assert!(status.running);
    assert_eq!(
        env.mutations(),
        vec![
            "run --rm provision-controls".to_owned(),
            format!("run {IMAGE}"),
            "exec setup".to_owned(),
            "exec control".to_owned(),
        ],
        "no `volume create` and no fresh-volume initializer: the existing volume is reused"
    );
    let run = env
        .engine()
        .calls
        .iter()
        .find(|c| c[0] == "run" && !c.contains(&"--rm".to_owned()))
        .cloned()
        .unwrap();
    let run: Vec<&str> = run.iter().map(String::as_str).collect();
    let created = parse_run(&run[1..]);
    assert_eq!(created.name, env.config.container);
    // Exactly one restart policy, before the image (#14912): on a
    // session-only host no daemon reconciles the seat, so Docker's own
    // policy is what brings it back after an engine restart. `unless-stopped`
    // (not `always`) like the host-mounted seat (#10452), because `stop`
    // removes the container — the policy never fights an operator's
    // deliberate stop.
    let at = run
        .iter()
        .position(|a| *a == "--restart")
        .expect("the persistent private seat sets a restart policy");
    assert_eq!(run[at + 1], "unless-stopped");
    assert_eq!(
        run.iter().filter(|a| **a == "--restart").count(),
        1,
        "exactly one restart policy: {run:?}"
    );
    let image_at = run
        .iter()
        .position(|a| *a == IMAGE)
        .expect("the detached run names the image");
    assert!(at < image_at, "the policy precedes the image: {run:?}");
    // The `--rm` helper runs (control provisioning here; the fresh-volume
    // initializer and bundle probe on other paths) stay ephemeral.
    for call in env
        .engine()
        .calls
        .iter()
        .filter(|c| c.first().is_some_and(|v| v == "run") && c.contains(&"--rm".to_owned()))
    {
        assert!(
            !call.iter().any(|a| a == "--restart"),
            "an ephemeral helper run must not set a restart policy: {call:?}"
        );
    }
    assert!(created.mounts.iter().any(|m| {
        m["Type"] == "volume" && m["Name"] == env.config.volume && m["Destination"] == ROOT
    }));
    // The lease-renewal store lives on the cache volume, never in the clone's
    // work tree (#14160).
    let envs: Vec<&str> = run[1..]
        .windows(2)
        .filter(|w| w[0] == "--env")
        .map(|w| w[1])
        .collect();
    assert!(
        envs.contains(&"LOOM_LEASE_RENEW_STATE_DIR=/workspace/cache/lease-renew"),
        "{envs:?}"
    );
    // Every long-lived cache and Loom state dir the seat's 512 MB `/tmp`
    // tmpfs grew across days (#14929) is pinned to the persistent cache
    // volume instead — uv's cache alone was 395 MB after two days, and the
    // forge listing / call-stats / write-scope state dirs surfaced untracked
    // in the clone when the tmpfs filled.
    for pinned in [
        "UV_CACHE_DIR=/workspace/cache/uv",
        "UV_PROJECT_ENVIRONMENT=/workspace/cache/uv-venv",
        "GH_CACHE_DIR=/workspace/cache/gh",
        "LOOM_LISTING_CACHE_DIR=/workspace/cache/forge-listing",
        "LOOM_FORGE_CALL_STATS_DIR=/workspace/cache/forge-call-stats",
        "LOOM_WRITE_SCOPE_CACHE_DIR=/workspace/cache/write-scope",
        "LOOM_VERDICT_LOCK_DIR=/workspace/cache/verdict-locks",
    ] {
        assert!(envs.contains(&pinned), "missing cache-volume pin {pinned}: {envs:?}");
    }
    // What it made passes the same validation a reused container must.
    let state = env.engine().containers[&env.config.container].clone();
    docker::validate_settings(&env.config, &state).unwrap();
}

/// #17921: a seat is created `--read-only`, so the default verdict-lock root
/// (`$HOME/.loom/locks/post-verdict`) can never be created inside it. The
/// launcher pins the root to the seat's cache volume instead — one variable,
/// set at create, for every verdict writer the session runs — and names no
/// path under the read-only home.
#[test]
#[serial]
fn a_created_seat_is_read_only_and_carries_its_verdict_lock_root_on_the_cache_volume() {
    use crate::doctor_handback::VERDICT_LOCK_DIR_ENV;
    let env = setup();
    env.seed_volume();
    env.recover(Some(IMAGE)).unwrap();
    let run = env
        .engine()
        .calls
        .iter()
        .find(|c| c[0] == "run" && !c.contains(&"--rm".to_owned()))
        .cloned()
        .unwrap();
    assert!(run.contains(&"--read-only".to_owned()), "{run:?}");
    let envs: Vec<&str> = run
        .windows(2)
        .filter(|w| w[0] == "--env")
        .map(|w| w[1].as_str())
        .collect();
    let roots: Vec<&str> = envs
        .iter()
        .copied()
        .filter(|e| e.starts_with(VERDICT_LOCK_DIR_ENV))
        .collect();
    assert_eq!(
        roots,
        [format!("{VERDICT_LOCK_DIR_ENV}={CACHE}/verdict-locks").as_str()],
        "exactly one verdict-lock root, on the cache volume: {envs:?}"
    );
    // The default root's location under the home is nowhere the seat is told
    // to write: the home is the read-only image rootfs.
    assert!(
        run.iter().all(|a| !a.contains(".loom/locks")),
        "no verdict-lock directory under the home: {run:?}"
    );
}

#[test]
#[serial]
fn recovery_refuses_to_replace_a_missing_volume_or_substitute_an_image() {
    // No volume: `create` would silently make an empty one.
    let env = setup();
    let error = env.recover(Some(IMAGE)).unwrap_err();
    assert!(message(&error).contains("volume"), "{error:#}");
    assert_eq!(env.mutations(), Vec::<String>::new());
    // Volume, but no recorded image: nothing is substituted.
    env.seed_volume();
    let error = env.recover(None).unwrap_err();
    assert!(message(&error).contains("image is unknown"), "{error:#}");
    assert_eq!(env.mutations(), Vec::<String>::new());
    // A recorded image that is not local: never pulled.
    let error = env
        .recover(Some("example/private-session:gone"))
        .unwrap_err();
    assert!(message(&error).contains("not available locally"), "{error:#}");
    assert_eq!(env.mutations(), Vec::<String>::new());
}

#[test]
#[serial]
fn recovery_refuses_another_engine_before_reading_any_container() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, false);
    env.with(|e| e.id = "engine-b".into());
    let error = env.recover_strict(Some(IMAGE)).unwrap_err();
    assert!(message(&error).contains("engine changed"), "{error:#}");
    assert_eq!(env.engine().calls, vec![vec!["info", "--format", "{{.ID}}"]]);
}

#[test]
#[serial]
fn recovery_refuses_a_container_that_is_not_this_accounts_session() {
    // Same name, another account's labels.
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, false);
    env.with(|e| {
        e.containers.get_mut(&env.config.container).unwrap()["Config"]["Labels"]["loom.account"] =
            json!("mallory");
    });
    let error = env.recover(Some(IMAGE)).unwrap_err();
    assert!(message(&error).contains("identity differs"), "{error:#}");
    assert_eq!(env.mutations(), Vec::<String>::new());

    // The right container, but the workspace volume is shared with another.
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, false);
    let intruder = session_container(&env.config, OTHER_ID, true, IMAGE);
    env.with(|e| {
        e.containers.insert("intruder".into(), intruder);
    });
    let error = env.recover(Some(IMAGE)).unwrap_err();
    assert!(message(&error).contains("another container"), "{error:#}");
    assert_eq!(env.mutations(), Vec::<String>::new());

    // Missing by name, and the volume belongs to someone else.
    let env = setup();
    env.seed_volume();
    env.with(|e| {
        e.volumes.get_mut(&env.config.volume).unwrap()["Labels"]["loom.account"] = json!("mallory");
    });
    let error = env.recover(Some(IMAGE)).unwrap_err();
    assert!(message(&error).contains("owned by this account"), "{error:#}");
    assert_eq!(env.mutations(), vec!["run --rm provision-controls".to_owned()]);
}

#[test]
#[serial]
fn recovery_never_breaks_the_exclusive_account_lease() {
    // Another holder (a job, a sweep, an operator lifecycle command): busy.
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, false);
    let holder = lease::Lease::acquire(&env.dir).unwrap();
    let error = env.recover_strict(Some(IMAGE)).unwrap_err();
    assert!(message(&error).contains("busy"), "{error:#}");
    assert_eq!(env.engine().calls, vec![vec!["info", "--format", "{{.ID}}"]]);
    drop(holder);

    // A durable job lease on a different container identity: preserved.
    let job = lease::Job {
        owner: "sweep-1".into(),
        kind: JobKind::Sweep,
        issue: None,
        branch: None,
        container_id: OTHER_ID.into(),
        base_revision: "deadbeef".into(),
        host_pid: 1,
        control: String::new(),
        repository: String::new(),
    };
    save(&env.dir.join("job.json"), &job).unwrap();
    let error = env.recover(Some(IMAGE)).unwrap_err();
    assert!(message(&error).contains("another container identity"), "{error:#}");
    assert_eq!(env.mutations(), Vec::<String>::new());
    assert!(env.dir.join("job.json").exists());

    // Missing by name, but the leased container still runs under another
    // name: the original worker may be alive.
    let env = setup();
    env.seed_volume();
    save(&env.dir.join("job.json"), &job).unwrap();
    let renamed = session_container(&env.config, OTHER_ID, true, IMAGE);
    env.with(|e| {
        e.containers.insert("renamed".into(), renamed);
        e.processes.insert("renamed".into(), idle_processes());
    });
    let error = env.recover(Some(IMAGE)).unwrap_err();
    assert!(message(&error).contains("still exists/runs"), "{error:#}");
    assert_eq!(env.mutations(), Vec::<String>::new());
    assert!(env.dir.join("job.json").exists());

    // A stale lease on the very container that stopped: the crashed job is
    // retired to `last-job.json` (its work stays on the volume) and the
    // container is started.
    let env = setup();
    env.seed_volume();
    env.seed_container(OTHER_ID, false);
    save(&env.dir.join("job.json"), &job).unwrap();
    assert!(env.recover(Some(IMAGE)).unwrap().running);
    assert!(!env.dir.join("job.json").exists());
    assert!(env.dir.join("last-job.json").exists());
    assert_eq!(env.mutations()[0], format!("start {}", env.config.container));
}

#[test]
#[serial]
fn a_never_started_or_exited_exec_no_longer_wedges_stale_job_recovery() {
    // The reported incident (#14943): the snapshot exec's create succeeded
    // and its start never came (`Running=false`, `ExitCode=null`, `Pid=0`),
    // and the record refused every later idle proof forever. A confirmed
    // exited record is equally ignorable; each is inspected through the
    // engine API, never assumed.
    for (name, exit_code, pid) in [
        ("never-started", json!(null), 0),
        ("exited", json!(0), 4242),
    ] {
        let env = setup();
        env.seed_volume();
        env.seed_container(CONTAINER_ID, true);
        save(&env.dir.join("job.json"), &stale_job(CONTAINER_ID)).unwrap();
        let id = exec_id(1);
        env.seed_exec(&id, exec_record(&id, CONTAINER_ID, false, exit_code, pid));
        let status = env.recover(Some(IMAGE)).unwrap();
        assert!(status.running, "{name}");
        // The old job was archived — not deleted — and the seat stayed on
        // the original container, with no restart of anything.
        assert!(!env.dir.join("job.json").exists(), "{name}");
        assert!(env.dir.join("last-job.json").exists(), "{name}");
        assert_eq!(status.container_id.as_deref(), Some(CONTAINER_ID), "{name}");
        assert!(
            !env.mutations()
                .iter()
                .any(|m| m.starts_with("start ") || m.starts_with("rm ") || m.starts_with("run ")),
            "{name}: {:?}",
            env.mutations()
        );
        assert!(
            env.engine()
                .calls
                .iter()
                .any(|call| call.first().is_some_and(|arg| arg == "exec-inspect")),
            "{name}: the record was inspected, not assumed"
        );
    }
}

#[test]
#[serial]
fn an_active_pending_or_foreign_exec_still_blocks_stale_job_recovery() {
    for (name, running, exit_code, pid, clause) in [
        ("running", true, json!(null), 99, "is running"),
        ("pending", false, json!(null), 99, "has not started and has not exited"),
    ] {
        let env = setup();
        env.seed_volume();
        env.seed_container(CONTAINER_ID, true);
        save(&env.dir.join("job.json"), &stale_job(CONTAINER_ID)).unwrap();
        // A stranded never-started record next to the blocking one: each is
        // classified, and the active one still holds the seat (#14943).
        let stranded = exec_id(1);
        env.seed_exec(&stranded, exec_record(&stranded, CONTAINER_ID, false, json!(null), 0));
        let blocking = exec_id(2);
        env.seed_exec(&blocking, exec_record(&blocking, CONTAINER_ID, running, exit_code, pid));
        let error = env.recover(Some(IMAGE)).unwrap_err();
        let text = message(&error);
        assert!(text.contains(&blocking), "{name}: {text}");
        assert!(text.contains(clause), "{name}: {text}");
        assert!(!text.contains(&stranded), "{name}: {text}");
        assert!(!text.contains("arguments"), "{name}: {text}");
        // The durable lease and the workspace survive the refusal intact.
        assert!(env.dir.join("job.json").exists(), "{name}");
        assert!(!env.dir.join("last-job.json").exists(), "{name}");
        assert_eq!(env.mutations(), Vec::<String>::new(), "{name}");
        drop(super::tests::reacquire(&env.dir));
    }

    // A record the engine answers for another container is not this
    // proof's to use.
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    save(&env.dir.join("job.json"), &stale_job(CONTAINER_ID)).unwrap();
    let foreign = exec_id(3);
    env.seed_exec(&foreign, exec_record(&foreign, OTHER_ID, true, json!(null), 7));
    let error = env.recover(Some(IMAGE)).unwrap_err();
    let text = message(&error);
    assert!(text.contains(&foreign), "{text}");
    assert!(text.contains("belongs to another container"), "{text}");
    assert!(env.dir.join("job.json").exists());
    drop(super::tests::reacquire(&env.dir));
}

#[test]
#[serial]
fn an_unresolvable_exec_inspection_blocks_with_an_explicit_unknown() {
    // The engine API unreachable: the refusal says unknown, and the job and
    // workspace survive (#14943).
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    save(&env.dir.join("job.json"), &stale_job(CONTAINER_ID)).unwrap();
    let id = exec_id(1);
    env.seed_exec(&id, exec_record(&id, CONTAINER_ID, false, json!(null), 0));
    env.with(|e| e.exec_inspect_unreachable = true);
    let error = env.recover(Some(IMAGE)).unwrap_err();
    let text = message(&error);
    assert!(
        text.contains(&id) && text.contains("state unknown (exec inspect failed)"),
        "{text}"
    );
    assert!(env.dir.join("job.json").exists());
    assert_eq!(env.mutations(), Vec::<String>::new());

    // A body the classifier does not recognize is the same explicit
    // unknown, never a guess.
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    save(&env.dir.join("job.json"), &stale_job(CONTAINER_ID)).unwrap();
    env.seed_exec(&id, json!({"ID": id}));
    let error = env.recover(Some(IMAGE)).unwrap_err();
    let text = message(&error);
    assert!(
        text.contains(&id) && text.contains("state unknown (exec state unrecognized)"),
        "{text}"
    );
    assert!(env.dir.join("job.json").exists());
}

#[test]
#[serial]
fn recovery_refuses_a_busy_session_and_a_hold_at_the_mutation_boundary() {
    // Running with a worker process: not idle, nothing touched.
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    env.with(|e| {
        e.processes
            .get_mut(&env.config.container)
            .unwrap()
            .push("codex exec".into());
    });
    let error = env.recover(Some(IMAGE)).unwrap_err();
    assert!(message(&error).contains("unverified worker"), "{error:#}");
    assert_eq!(env.mutations(), Vec::<String>::new());

    // The caller's hold probe says held: typed error, no mutation.
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, false);
    let error = recover(env.workspace.path(), "alice", Some(IMAGE), &|| Err(OperatorHeld.into()))
        .unwrap_err();
    assert!(error.downcast_ref::<OperatorHeld>().is_some(), "{error:#}");
    assert_eq!(env.mutations(), Vec::<String>::new());

    // The profile's own hold file is honoured whatever the caller probes:
    // stopped container and missing container alike.
    session_hold::write_hold(&env.config.profile, session_hold::now_unix_ms()).unwrap();
    let error = env.recover(Some(IMAGE)).unwrap_err();
    assert!(error.downcast_ref::<OperatorHeld>().is_some(), "{error:#}");
    assert_eq!(env.mutations(), Vec::<String>::new());
    env.with(|e| {
        e.containers.clear();
    });
    let error = env.recover(Some(IMAGE)).unwrap_err();
    assert!(error.downcast_ref::<OperatorHeld>().is_some(), "{error:#}");
    assert_eq!(env.mutations(), Vec::<String>::new());
}

#[test]
#[serial]
fn recovery_fails_closed_when_the_started_container_does_not_stay_running() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, false);
    env.with(|e| e.start_dies = true);
    let error = env.recover(Some(IMAGE)).unwrap_err();
    assert!(message(&error).contains("not running"), "{error:#}");
    // One start, no retry loop of its own (the reconciler backs off), and no
    // control exec against a dead container.
    assert_eq!(env.mutations(), vec![format!("start {}", env.config.container)]);
}

#[test]
#[serial]
fn an_operator_stop_holds_the_account_down_until_an_operator_start_lifts_it() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    assert!(!env.held());
    let status = stop(env.workspace.path(), "alice", false).unwrap();
    assert!(!status.running);
    assert!(env.held(), "stop must leave the operator hold in the profile");
    assert!(
        !env.engine().containers.contains_key(&env.config.container),
        "stop removes the container"
    );
    assert!(env.engine().volumes.contains_key(&env.config.volume), "and keeps the volume");
    let after_stop = env.mutations();
    assert_eq!(
        after_stop,
        vec![
            format!("stop {}", env.config.container),
            format!("rm {}", env.config.container)
        ]
    );
    // The reconciler's unattended recovery now refuses, so a stopped private
    // session is not recreated behind the operator's back.
    let error = env.recover(Some(IMAGE)).unwrap_err();
    assert!(error.downcast_ref::<OperatorHeld>().is_some(), "{error:#}");
    assert_eq!(env.mutations(), after_stop);
    // An operator start lifts the hold before its first mutation.
    let status = start(
        env.workspace.path(),
        "alice",
        &env.config.repository,
        &env.config.base,
        Some(IMAGE),
    )
    .unwrap();
    assert!(status.running);
    assert!(!env.held());
    assert!(env.mutations().iter().any(|m| m == &format!("run {IMAGE}")));
    // Recovery is unattended again from here.
    env.with(|e| {
        e.containers.get_mut(&env.config.container).unwrap()["State"]["Running"] = json!(false);
        e.processes.remove(&env.config.container);
    });
    assert!(env.recover(Some(IMAGE)).unwrap().running);

    // A stop with nothing to stop still holds: a session already gone is not
    // recreated either.
    let env = setup();
    env.seed_volume();
    stop(env.workspace.path(), "alice", false).unwrap();
    assert!(env.held());
    let error = env.recover(Some(IMAGE)).unwrap_err();
    assert!(error.downcast_ref::<OperatorHeld>().is_some(), "{error:#}");
    assert_eq!(env.mutations(), Vec::<String>::new());
}

#[test]
#[serial]
fn a_wedged_start_surfaces_the_typed_timeout_and_releases_the_lease() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, false);
    env.engine.borrow_mut().start_times_out = true;
    let error = env.recover(Some(IMAGE)).unwrap_err();
    // The reconcile pass keys on this type to end the pass as Docker-unavailable.
    assert!(error.downcast_ref::<docker_cli::DockerTimedOut>().is_some(), "{error:#}");
    // The flock went with the failed recovery; the account is not wedged.
    drop(super::tests::reacquire(&env.dir));
}

#[test]
fn long_execs_keep_a_budget_beyond_the_quick_call_default() {
    assert!(docker::EXEC_TIMEOUT > docker_cli::timeout_for(&["exec"]));
    assert_eq!(docker_cli::timeout_for(&["start", "c"]), docker_cli::DOCKER_CALL_TIMEOUT);
}

/// `session_recover` with the #9409 fork transient retried out (see
/// [`Env::recover`]): a concurrent git fork can keep the previous call's
/// released lease alive microseconds past its drop.
fn recover_session(
    workspace: &Path,
    name: &str,
    action: RecoverAction,
    issue: Option<u64>,
    branches: &[String],
) -> Result<RecoverReport> {
    let mut attempt = 0;
    loop {
        match session_recover(workspace, name, action, issue, branches, &[]) {
            Err(error) if attempt < 20 && error.to_string().contains("busy") => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            other => return other,
        }
    }
}

/// The clone a faked `private-workspace recover` exec was addressed to:
/// `Some(slug)` for an additional clone, `None` for the primary.
fn addressed_slug<'a>(args: &[&'a str]) -> Option<&'a str> {
    let at = args.iter().position(|arg| *arg == "--slug")?;
    args.get(at + 1).copied()
}

/// What `session recover` (#14030) asks under the job's guard policy: the
/// exclusive lease is held for the whole call, a stopped or busy session is
/// refused before any exec, and every registered clone of the account is
/// addressed with the requested scope.
#[test]
#[serial]
fn session_recover_follows_the_job_guard_policy_and_scopes_every_clone() {
    let env = setup();
    // No session at all: refused before any exec.
    let error =
        recover_session(env.workspace.path(), "alice", RecoverAction::List, None, &[]).unwrap_err();
    assert!(message(&error).contains("stopped"), "{error:#}");
    assert_eq!(env.mutations(), Vec::<String>::new());

    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    // A live worker: not idle, refused like a job.
    env.with(|e| {
        e.processes
            .get_mut(&env.config.container)
            .unwrap()
            .push("codex exec".into());
    });
    let error =
        recover_session(env.workspace.path(), "alice", RecoverAction::List, None, &[]).unwrap_err();
    assert!(message(&error).contains("idle"), "{error:#}");
    assert_eq!(env.mutations(), Vec::<String>::new());
    // Back to idle: the guard checks pass exactly like a job's.
    env.with(|e| {
        e.processes.get_mut(&env.config.container).unwrap().pop();
    });

    // A second registered repository: the recover walk covers it too.
    let mut config = env.config.clone();
    let second = identify("https://forge.example/a/c").unwrap();
    config.schema_version = 2;
    config.repositories.push(Registered {
        repository: second.url.clone(),
        base: "main".into(),
        slug: second.slug.clone(),
    });
    save(&env.dir.join("workspace.json"), &config).unwrap();
    // The fake reports a completed discard for the scoped call, so the
    // report is a real action rather than a scoped no-op.
    env.with(|e| {
        e.recover_response = Some(
            json!({
                "protocol": PROTOCOL, "recover_checks": RECOVER_CHECKS,
                "outcome": {
                    "repository": "https://forge.example/a/b",
                    "cloned": true,
                    "branches": [],
                    "published": [],
                    "discarded": ["feature/issue-7"],
                    "ignored": [],
                    "detached": []
                }
            })
            .to_string(),
        )
    });

    // While the call runs, the exclusive account lease is held: the fake's
    // handler executes between the acquire and the drop.
    let engine = env.engine.clone();
    let dir = env.dir.clone();
    let probe = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let watcher = probe.clone();
    let _wrap = docker::fake::install(Box::new(move |args| {
        if args.contains(&"recover") {
            watcher
                .borrow_mut()
                .push(lease::Lease::acquire(&dir).is_err());
        }
        engine.borrow_mut().handle(args)
    }));
    let report = recover_session(
        env.workspace.path(),
        "alice",
        RecoverAction::Discard,
        Some(7),
        &["feature/issue-7".into()],
    )
    .unwrap();
    assert_eq!(
        probe.borrow().as_slice(),
        &[true, true],
        "the lease is exclusive during the call"
    );
    assert_eq!(report.account, "alice");
    assert_eq!(report.clones.len(), 2);
    // The primary is addressed without a slug, the additional with one, and
    // both carry the requested scope and the repository-scoped env.
    let engine = env.engine();
    let recover_calls: Vec<_> = engine
        .calls
        .iter()
        .filter(|c| c.iter().any(|a| a == "recover"))
        .collect();
    assert_eq!(recover_calls.len(), 2);
    let scoped_flags = |call: &[String]| -> Vec<String> {
        call.windows(2)
            .filter(|w| w[0].starts_with("--") && w[0] != "--env")
            .map(|w| format!("{}={}", w[0], w[1]))
            .collect()
    };
    let first = scoped_flags(recover_calls[0]);
    assert!(first.iter().all(|f| !f.starts_with("--slug")));
    assert_eq!(first.iter().filter(|f| f.starts_with("--branch")).count(), 1);
    let second = scoped_flags(recover_calls[1]);
    assert!(second.iter().any(|f| f.starts_with("--slug")));
    for call in recover_calls.iter() {
        let call: &[String] = call;
        assert!(call.iter().any(|a| a == "--discard"));
        assert!(call
            .windows(2)
            .any(|w| w[0] == "--branch" && w[1] == "feature/issue-7"));
        assert!(call.windows(2).any(|w| w[0] == "--issue" && w[1] == "7"));
        assert!(call.windows(2).any(|w| w[0] == "--base" && w[1] == "main"));
    }
    // The exec ran with the same repository-scoped auth context a job uses:
    // each clone's credential scope is set on its own exec.
    let scope_of = |call: &Vec<String>| -> Option<String> {
        call.windows(2)
            .find(|w| w[0] == "--env" && w[1].starts_with("LOOM_PRIVATE_REPOSITORY="))
            .map(|w| w[1].clone())
    };
    assert_eq!(
        scope_of(recover_calls[0]).as_deref(),
        Some("LOOM_PRIVATE_REPOSITORY=https://forge.example/a/b")
    );
    assert_eq!(
        scope_of(recover_calls[1]).as_deref(),
        Some("LOOM_PRIVATE_REPOSITORY=https://forge.example/a/c")
    );
    // The lease went with the finished call; the account is not wedged.
    drop(super::tests::reacquire(&env.dir));
}

/// #14433: `recover --publish` for a GitHub clone with no write credential
/// (no env token, no published owner App directory, no `gh` login) is refused
/// before any docker exec, naming what to provide and carrying no secret. List
/// and discard push nothing and are not refused; a process token lets the
/// publish through to the worker.
#[test]
#[serial]
fn session_recover_publish_without_a_github_credential_is_refused_before_exec() {
    use crate::env_test_support::EnvGuard;
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    // The primary (a non-GitHub forge) is fine; the registered GitHub clone is
    // what lacks a credential, and it must stop the walk before the primary's
    // exec too.
    let mut config = env.config.clone();
    let github = identify("https://github.com/acme/widget").unwrap();
    config.schema_version = 2;
    config.repositories.push(Registered {
        repository: github.url.clone(),
        base: "main".into(),
        slug: github.slug.clone(),
    });
    save(&env.dir.join("workspace.json"), &config).unwrap();
    let reported = json!({
        "protocol": PROTOCOL, "recover_checks": RECOVER_CHECKS,
        "outcome": {
            "repository": "https://github.com/acme/widget",
            "cloned": true,
            "branches": [],
            "published": ["feature/issue-7"],
            "discarded": [],
            "ignored": [],
            "detached": []
        }
    })
    .to_string();
    env.with(|e| e.recover_response = Some(reported.clone()));
    let recover_calls = |env: &Env| {
        env.engine()
            .calls
            .iter()
            .filter(|c| c.iter().any(|a| a == "recover"))
            .count()
    };

    let guard = EnvGuard::set("GH_HOST", "github.com")
        .and_set("GH_TOKEN", None)
        .and_set("GITHUB_TOKEN", None)
        .and_set("LOOM_MACHINE_CHECKOUT", None);
    let error =
        recover_session(env.workspace.path(), "alice", RecoverAction::Publish, Some(7), &[])
            .unwrap_err();
    let text = message(&error);
    assert!(text.contains("no GitHub write credential"), "{text}");
    assert!(text.contains("GH_TOKEN") && text.contains("gh-config-by-owner"), "{text}");
    // #14534: the export is an override, not the normal route.
    assert!(text.contains("override"), "{text}");
    assert!(!text.contains("set LOOM_MACHINE_CHECKOUT to that root"), "{text}");
    assert_eq!(recover_calls(&env), 0, "refused before any exec");

    // Listing pushes nothing: it still reaches the worker (both clones).
    recover_session(env.workspace.path(), "alice", RecoverAction::List, None, &[]).unwrap();
    assert_eq!(recover_calls(&env), 2);

    // A process token is a credential: the publish is forwarded (bare name).
    drop(guard);
    let _token = EnvGuard::set("GH_TOKEN", "ghs_TESTONLY_14433")
        .and_set("GH_HOST", Some("github.com".as_ref()));
    let report =
        recover_session(env.workspace.path(), "alice", RecoverAction::Publish, Some(7), &[])
            .unwrap();
    assert_eq!(report.clones.len(), 2);
    assert_eq!(report.clones[1].published, ["feature/issue-7"]);
    let engine = env.engine();
    let call = engine
        .calls
        .iter()
        .rfind(|c| c.iter().any(|a| a == "recover"))
        .unwrap();
    assert!(call
        .windows(2)
        .any(|w| w[0] == "--env" && w[1] == "GH_TOKEN"));
    assert!(!call.iter().any(|a| a.contains("ghs_TESTONLY_14433")));
}

/// #14469: when the only published credential for a GitHub clone's owner is
/// provably expired, the publish preflight refuses with the expired message
/// (#14435) — not with advice to publish an App config that is already
/// published — and still before any docker exec.
#[test]
#[serial]
fn session_recover_publish_with_only_an_expired_credential_names_the_expiry() {
    use crate::env_test_support::EnvGuard;
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    let mut config = env.config.clone();
    let github = identify("https://github.com/acme/widget").unwrap();
    config.schema_version = 2;
    config.repositories.push(Registered {
        repository: github.url.clone(),
        base: "main".into(),
        slug: github.slug.clone(),
    });
    save(&env.dir.join("workspace.json"), &config).unwrap();
    // The workspace fallback holds the owner's published App config, but its
    // token sidecar expired in 2020 and nothing fresher exists.
    let dir = crate::credential_preflight::github_app_gh_config_dir_for_owner(
        env.workspace.path(),
        "acme",
    );
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("hosts.yml"), "github.com: {}\n").unwrap();
    std::fs::write(
        dir.join("identity.json"),
        r#"{"appId":"1","slug":null,"installationId":"2","owner":"acme","role":"writer","expiresAt":"2020-01-01T00:00:00Z"}"#,
    )
    .unwrap();
    let guard = EnvGuard::set("GH_HOST", "github.com")
        .and_set("GH_TOKEN", None)
        .and_set("GITHUB_TOKEN", None)
        .and_set("LOOM_MACHINE_CHECKOUT", None);
    let error =
        recover_session(env.workspace.path(), "alice", RecoverAction::Publish, Some(7), &[])
            .unwrap_err();
    let text = message(&error);
    assert!(text.contains("expired and no fresher one is published"), "{text}");
    assert!(text.contains("credential refresh has not renewed it"), "{text}");
    assert!(!text.contains("provide the repository owner's published"), "{text}");
    assert_eq!(
        env.engine()
            .calls
            .iter()
            .filter(|c| c.iter().any(|a| a == "recover"))
            .count(),
        0,
        "refused before any exec"
    );
    drop(guard);
}

/// #17868: a scopeless `--discard` is the usage error the worker always
/// refused, refused by the host before any exec — not, now that every clone
/// is asked, every clone reported as one that could not be recovered.
#[test]
#[serial]
fn a_scopeless_discard_is_refused_by_the_host_before_any_exec() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    env.with(|e| {
        e.recover_response = Some(
            json!({"protocol": PROTOCOL, "recover_checks": RECOVER_CHECKS, "error": "discard requires an explicit scope"})
                .to_string(),
        )
    });
    let error = message(
        &session_recover(env.workspace.path(), "alice", RecoverAction::Discard, None, &[], &[])
            .unwrap_err(),
    );
    assert_eq!(
        error,
        "discard requires an explicit scope (--branch BRANCH, --issue N or --worktree PATH)"
    );
    assert!(
        env.engine()
            .calls
            .iter()
            .all(|c| !c.iter().any(|a| a == "recover")),
        "refused before any exec"
    );
}

#[test]
#[serial]
fn session_recover_surfaces_worker_refusals_and_scoped_noops() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    // A worker-side refusal surfaces with its message (#14030), beside the
    // clone it came from, and fails the command (#17868).
    env.with(|e| {
        e.recover_response = Some(
            json!({"protocol": PROTOCOL, "recover_checks": RECOVER_CHECKS, "error": "discard requires an explicit branch scope"})
                .to_string(),
        )
    });
    let report = recover_session(
        env.workspace.path(),
        "alice",
        RecoverAction::Discard,
        Some(7),
        &["feature/issue-7".into()],
    )
    .unwrap();
    assert!(report.clones.is_empty(), "{report:?}");
    assert_eq!(
        report.failed,
        vec![FailedClone {
            repository: "https://forge.example/a/b".to_owned(),
            path: REPO.to_owned(),
            error: "discard requires an explicit branch scope".to_owned(),
        }]
    );
    assert!(report.failure_summary().is_some());

    // A clone that was never materialized reports cloned=false and is
    // skipped; a scoped action that acted nowhere is refused, not silent.
    env.with(|e| {
        e.recover_response = Some(
            json!({
                "protocol": PROTOCOL, "recover_checks": RECOVER_CHECKS,
                "outcome": {
                    "repository": "https://forge.example/a/b",
                    "cloned": false,
                    "branches": [],
                    "published": [],
                    "discarded": [],
                    "ignored": ["feature/issue-7"],
                    "detached": []
                }
            })
            .to_string(),
        )
    });
    let error = recover_session(
        env.workspace.path(),
        "alice",
        RecoverAction::Discard,
        Some(7),
        &["feature/issue-7".into()],
    )
    .unwrap_err();
    assert!(message(&error).contains("no clone"), "{error:#}");
    // The listing form never refuses on a no-op.
    let report =
        recover_session(env.workspace.path(), "alice", RecoverAction::List, None, &[]).unwrap();
    assert!(!report.clones[0].cloned);
    // An unscoped publish with nothing to publish succeeds quietly.
    let report =
        recover_session(env.workspace.path(), "alice", RecoverAction::Publish, None, &[]).unwrap();
    assert!(report.clones[0].published.is_empty());
}

/// #17224: a checkout the worker could not read reaches the operator through
/// the listing with its path, cause and registered branch, and an image that
/// predates the field still decodes as reporting none.
#[test]
#[serial]
fn session_recover_carries_broken_worktrees_from_the_worker_listing() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    let respond = |broken: Option<Value>| {
        env.with(|e| {
            let mut outcome = json!({
                "repository": "https://forge.example/a/b",
                "cloned": true,
                "branches": [],
                "published": [],
                "discarded": [],
                "ignored": [],
                "detached": [],
                "dirty_worktrees": []
            });
            if let Some(broken) = broken {
                outcome["broken_worktrees"] = broken;
            }
            e.recover_response = Some(
                json!({"protocol": PROTOCOL, "recover_checks": RECOVER_CHECKS, "outcome": outcome})
                    .to_string(),
            );
        });
    };
    respond(Some(json!([{
        "path": "/workspace/repo/.loom/worktrees/issue-9",
        "reason": "its directory is missing",
        "branch": "feature/issue-9"
    }])));
    let report =
        recover_session(env.workspace.path(), "alice", RecoverAction::List, None, &[]).unwrap();
    assert_eq!(
        report.clones[0].broken_worktrees,
        vec![BrokenWorktree {
            path: "/workspace/repo/.loom/worktrees/issue-9".to_owned(),
            reason: "its directory is missing".to_owned(),
            branch: Some("feature/issue-9".to_owned()),
        }]
    );
    respond(None);
    let report =
        recover_session(env.workspace.path(), "alice", RecoverAction::List, None, &[]).unwrap();
    assert!(report.clones[0].broken_worktrees.is_empty());
}

#[test]
#[serial]
fn a_worktree_refusal_in_a_second_clone_prevents_any_discard_exec() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    let mut config = env.config.clone();
    let second = identify("https://forge.example/a/c").unwrap();
    config.schema_version = 2;
    config.repositories.push(Registered {
        repository: second.url,
        base: "main".into(),
        slug: second.slug,
    });
    save(&env.dir.join("workspace.json"), &config).unwrap();

    let engine = env.engine.clone();
    let _wrap = docker::fake::install(Box::new(move |args| {
        let mut engine = engine.borrow_mut();
        if args.contains(&"recover") {
            assert!(args.contains(&"--validate-worktrees"), "removal ran before validation");
            engine.recover_response = Some(
                if args.contains(&"--slug") {
                    json!({"protocol": PROTOCOL, "recover_checks": RECOVER_CHECKS, "error": "the main checkout is ineligible"})
                } else {
                    json!({
                        "protocol": PROTOCOL, "recover_checks": RECOVER_CHECKS,
                        "outcome": {
                            "repository": "https://forge.example/a/b", "cloned": true,
                            "ignored": ["/workspace/work/second"], "branches": [],
                            "published": [], "discarded": [], "detached": []
                        }
                    })
                }
                .to_string(),
            );
        }
        engine.handle(args)
    }));

    let result = session_recover(
        env.workspace.path(),
        "alice",
        RecoverAction::Discard,
        None,
        &[],
        &[
            PathBuf::from("/workspace/leftover"),
            PathBuf::from("/workspace/work/second"),
        ],
    );
    assert!(result.unwrap_err().to_string().contains("main checkout"));
    let engine = env.engine();
    let validations = engine
        .calls
        .iter()
        .filter(|args| args.iter().any(|arg| arg == "--validate-worktrees"));
    assert_eq!(validations.count(), 2);
}

/// #17868: a clone that refuses no longer ends the walk unnamed. Every other
/// clone is still reported — and, under `--publish`, acted on — the failed
/// one is named by repository and clone path with its cause, and the report
/// carries what fails the command. An exec that answers nothing usable is
/// named the same way.
#[test]
#[serial]
fn session_recover_names_the_clone_that_failed_and_still_reports_the_rest() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    let mut config = env.config.clone();
    config.schema_version = 2;
    let dirty = identify("https://forge.example/a/dirty").unwrap();
    let broken = identify("https://forge.example/a/broken").unwrap();
    config.repositories = vec![
        Registered {
            repository: dirty.url.clone(),
            base: "main".into(),
            slug: dirty.slug.clone(),
        },
        Registered {
            repository: broken.url.clone(),
            base: "main".into(),
            slug: broken.slug.clone(),
        },
    ];
    save(&env.dir.join("workspace.json"), &config).unwrap();

    let (dirty_slug, broken_slug) = (dirty.slug.clone(), broken.slug.clone());
    let refusal = format!(
        "/workspace/work/{broken_slug}: workspace Git for-each-ref failed (exit status: 128); work \
         is retained for recovery"
    );
    // Whether the dirty clone's exec answers a report or unusable text.
    let garbled = Rc::new(RefCell::new(false));
    let engine = env.engine.clone();
    let flag = garbled.clone();
    let worker_refusal = refusal.clone();
    let _wrap = docker::fake::install(Box::new(move |args: &[&str]| {
        let mut engine = engine.borrow_mut();
        if args.contains(&"recover") {
            let slug = addressed_slug(args);
            let published = args.contains(&"--publish");
            let answer = |outcome: Value| {
                json!({"protocol": PROTOCOL, "recover_checks": RECOVER_CHECKS, "outcome": outcome})
                    .to_string()
            };
            engine.recover_response = Some(match slug {
                Some(slug) if slug == broken_slug => {
                    json!({"protocol": PROTOCOL, "recover_checks": RECOVER_CHECKS, "error": worker_refusal}).to_string()
                }
                Some(slug) if slug == dirty_slug && *flag.borrow() => "not a report".to_owned(),
                Some(slug) if slug == dirty_slug => answer(json!({
                    "repository": "https://forge.example/a/dirty",
                    "cloned": true,
                    "branches": [],
                    "published": if published { json!(["feature/issue-1"]) } else { json!([]) },
                    "discarded": [],
                    "ignored": [],
                    "detached": [],
                    "dirty_worktrees": [{
                        "path": format!("/workspace/work/{dirty_slug}/.loom/worktrees/issue-3"),
                        "branch": "feature/issue-3",
                        "tracked": 1,
                        "untracked": 0,
                        "unpublished": 0,
                        "discardable": true
                    }]
                })),
                _ => answer(json!({
                    "repository": "https://forge.example/a/b",
                    "cloned": true,
                    "branches": [],
                    "published": if published { json!(["feature/issue-1"]) } else { json!([]) },
                    "discarded": [],
                    "ignored": [],
                    "detached": []
                })),
            });
        }
        engine.handle(args)
    }));
    let recover_calls = |env: &Env| {
        env.engine()
            .calls
            .iter()
            .filter(|c| c.iter().any(|a| a == "recover"))
            .count()
    };
    let failed = FailedClone {
        repository: broken.url.clone(),
        path: format!("{}/{}", WORK_ROOT, broken.slug),
        error: refusal.clone(),
    };

    // The listing: the clean primary and the dirty clone are both reported,
    // the refusing one is named with its cause, and all three were asked.
    let report =
        recover_session(env.workspace.path(), "alice", RecoverAction::List, None, &[]).unwrap();
    assert_eq!(
        report
            .clones
            .iter()
            .map(|clone| clone.repository.as_str())
            .collect::<Vec<_>>(),
        vec!["https://forge.example/a/b", dirty.url.as_str()]
    );
    assert_eq!(report.clones[1].dirty_worktrees.len(), 1);
    assert_eq!(report.failed, vec![failed.clone()]);
    assert_eq!(recover_calls(&env), 3);
    assert_eq!(
        failed.describe(),
        format!("clone {} at {}/{}: {refusal}", broken.url, WORK_ROOT, broken.slug)
    );
    let summary = report.failure_summary().unwrap();
    assert!(summary.starts_with("1 clone(s) could not be recovered"), "{summary}");
    // #17918: the advice names the form that ran. A listing asks for no
    // removal, so its failure advises none.
    assert_eq!(report.request, RecoverRequest::List);
    assert!(summary.contains("retry the listing"), "{summary}");
    assert!(!summary.contains("--worktree"), "{summary}");

    // `--publish` still acts on the clones that answered; the refused one is
    // reported as failed, never as done.
    let report =
        recover_session(env.workspace.path(), "alice", RecoverAction::Publish, None, &[]).unwrap();
    assert_eq!(recover_calls(&env), 6);
    assert_eq!(
        report
            .clones
            .iter()
            .map(|clone| clone.published.as_slice())
            .collect::<Vec<_>>(),
        vec![
            ["feature/issue-1"].as_slice(),
            ["feature/issue-1"].as_slice()
        ]
    );
    assert_eq!(report.failed, vec![failed.clone()]);
    assert_eq!(report.request, RecoverRequest::Publish);
    let summary = report.failure_summary().unwrap();
    assert!(summary.contains("then retry the publish"), "{summary}");
    assert!(!summary.contains("--worktree"), "{summary}");

    // A scoped discard that acted nowhere in the clones that answered is
    // the failure's to report, not a "no clone has unpublished commits" no-op.
    let report =
        recover_session(env.workspace.path(), "alice", RecoverAction::Discard, Some(7), &[])
            .unwrap();
    assert_eq!(recover_calls(&env), 9);
    assert!(report.clones.iter().all(|clone| clone.discarded.is_empty()));
    assert_eq!(report.failed, vec![failed.clone()]);
    assert_eq!(report.request, RecoverRequest::BranchDiscard);
    let summary = report.failure_summary().unwrap();
    assert!(
        summary.contains("then retry the discard with the same branch scope"),
        "{summary}"
    );
    assert!(!summary.contains("--worktree"), "{summary}");

    // An exec that answers unusable text fails its clone the same way, and
    // the rest of the walk is unchanged.
    *garbled.borrow_mut() = true;
    let report =
        recover_session(env.workspace.path(), "alice", RecoverAction::List, None, &[]).unwrap();
    assert_eq!(recover_calls(&env), 12);
    assert_eq!(report.clones.len(), 1, "only the primary answered");
    assert_eq!(report.failed.len(), 2);
    let garbled = &report.failed[0];
    assert_eq!(garbled.repository, dirty.url);
    assert_eq!(garbled.path, format!("{}/{}", WORK_ROOT, dirty.slug));
    const UNUSABLE: &str =
        "private workspace endpoint unavailable; update the session image before reuse";
    assert!(garbled.error.starts_with(UNUSABLE), "{}", garbled.error);
    assert_eq!(report.failed[1], failed);
    assert!(report
        .failure_summary()
        .unwrap()
        .starts_with("2 clone(s) could not be recovered"));

    // The report round-trips with its failures, and one written before
    // #17868 (no `failed`) still decodes as having none.
    let encoded = serde_json::to_value(&report).unwrap();
    assert_eq!(encoded["failed"][1]["path"], format!("{}/{}", WORK_ROOT, broken.slug));
    assert_eq!(encoded["request"], "list");
    assert_eq!(serde_json::from_value::<RecoverReport>(encoded).unwrap(), report);
    let before = serde_json::from_value::<RecoverReport>(
        json!({"account": "alice", "clones": [{"repository": "https://forge.example/a/b", "cloned": false,
            "branches": [], "published": [], "discarded": [], "ignored": [], "detached": []}]}),
    )
    .unwrap();
    assert!(before.failed.is_empty() && before.failure_summary().is_none());
    assert_eq!(before.request, RecoverRequest::List);
    drop(super::tests::reacquire(&env.dir));
}

/// #17868: `--discard --worktree` still removes nothing when a clone cannot
/// say what it owns. Every clone is still asked, so one run names each that
/// refused, by repository and clone path.
#[test]
#[serial]
fn a_worktree_refusal_in_the_first_clone_removes_nothing_and_names_every_refusal() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    let mut config = env.config.clone();
    let second = identify("https://forge.example/a/c").unwrap();
    config.schema_version = 2;
    config.repositories.push(Registered {
        repository: second.url.clone(),
        base: "main".into(),
        slug: second.slug.clone(),
    });
    save(&env.dir.join("workspace.json"), &config).unwrap();

    let engine = env.engine.clone();
    let second_path = format!("{}/{}", WORK_ROOT, second.slug);
    let second_slug = second.slug.clone();
    let _wrap = docker::fake::install(Box::new(move |args: &[&str]| {
        let mut engine = engine.borrow_mut();
        if args.contains(&"recover") {
            let slug = addressed_slug(args);
            engine.recover_response = Some(
                match slug {
                    Some(slug) if slug == second_slug => json!({
                        "protocol": PROTOCOL, "recover_checks": RECOVER_CHECKS,
                        "error": format!(
                            "/workspace/work/{second_slug} exists but is not a Git repository; \
                             recover read nothing in it and changed nothing"
                        )
                    }),
                    _ => json!({"protocol": PROTOCOL, "recover_checks": RECOVER_CHECKS, "error": "the main checkout is ineligible"}),
                }
                .to_string(),
            );
        }
        engine.handle(args)
    }));

    let result = session_recover(
        env.workspace.path(),
        "alice",
        RecoverAction::Discard,
        None,
        &[],
        &[PathBuf::from("/workspace/leftover")],
    );
    let text = message(&result.unwrap_err());
    assert!(
        text.starts_with(&format!(
            "no worktree was removed: clone https://forge.example/a/b at {REPO}: the main checkout \
             is ineligible; clone https://forge.example/a/c at "
        )),
        "{text}"
    );
    assert!(text.contains(&second_path), "{text}");
    assert!(text.ends_with("rerun once every clone can be read"), "{text}");
    // Both clones were asked to validate; no removal exec ran.
    let engine = env.engine();
    let recover_calls: Vec<_> = engine
        .calls
        .iter()
        .filter(|args| args.iter().any(|arg| arg == "recover"))
        .collect();
    assert_eq!(recover_calls.len(), 2);
    assert!(recover_calls
        .iter()
        .all(|call| call.iter().any(|arg| arg == "--validate-worktrees")));
}

/// #17868: ownership can fail after the preflight passed. Once a clone fails
/// while removals run, no later clone is sent a `--discard`, and the path left
/// in place is reported.
#[test]
#[serial]
fn a_failure_during_removal_stops_every_later_removal() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    let mut config = env.config.clone();
    let second = identify("https://forge.example/a/c").unwrap();
    config.schema_version = 2;
    config.repositories.push(Registered {
        repository: second.url.clone(),
        base: "main".into(),
        slug: second.slug.clone(),
    });
    save(&env.dir.join("workspace.json"), &config).unwrap();

    let engine = env.engine.clone();
    let _wrap = docker::fake::install(Box::new(move |args: &[&str]| {
        let mut engine = engine.borrow_mut();
        if args.contains(&"recover") {
            let additional = addressed_slug(args).is_some();
            let validating = args.contains(&"--validate-worktrees");
            // Each clone owns one of the two paths.
            let other = if additional {
                "/workspace/first"
            } else {
                "/workspace/second"
            };
            engine.recover_response = Some(if !additional && !validating {
                json!({"protocol": PROTOCOL, "recover_checks": RECOVER_CHECKS, "error": "named worktree can no longer be read"})
                    .to_string()
            } else {
                json!({"protocol": PROTOCOL, "recover_checks": RECOVER_CHECKS, "outcome": {
                    "repository": "https://forge.example/a/c", "cloned": true,
                    "branches": [], "published": [], "discarded": [],
                    "ignored": if validating { json!([other]) } else { json!([]) },
                    "detached": []
                }})
                .to_string()
            });
        }
        engine.handle(args)
    }));

    let report = session_recover(
        env.workspace.path(),
        "alice",
        RecoverAction::Discard,
        None,
        &[],
        &[
            PathBuf::from("/workspace/first"),
            PathBuf::from("/workspace/second"),
        ],
    )
    .unwrap();
    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert_eq!(report.withheld, vec!["/workspace/second".to_owned()]);
    // #17918: only this form names paths on retry, and it still tells the
    // operator to list and inspect what remains first.
    assert_eq!(report.request, RecoverRequest::WorktreeDiscard);
    let summary = report.failure_summary().unwrap();
    assert!(summary.contains("no worktree removal was issued"), "{summary}");
    assert!(summary.contains("run the listing form again"), "{summary}");
    assert!(summary.contains("paths not removed"), "{summary}");
    assert!(
        summary.contains("name with --worktree only paths that still exist"),
        "{summary}"
    );
    assert!(!summary.contains("retry the"), "{summary}");
    let engine = env.engine();
    let removals: Vec<_> = engine
        .calls
        .iter()
        .filter(|call| {
            call.iter().any(|a| a == "--discard")
                && !call.iter().any(|a| a == "--validate-worktrees")
        })
        .collect();
    assert_eq!(removals.len(), 1, "only the failing clone was sent a removal");
}

/// #17918: the last clone can fail after an earlier one already removed its
/// path. Nothing is left to withhold, yet replaying the original path list
/// would name a path that is gone, so the retry advice still applies.
#[test]
#[serial]
fn a_failure_after_a_completed_removal_still_advises_retrying_only_remaining_paths() {
    let (env, second) = two_clone_recovery_session();
    let engine = env.engine.clone();
    let _wrap = docker::fake::install(Box::new(move |args: &[&str]| {
        let mut engine = engine.borrow_mut();
        if args.contains(&"recover") {
            let last = addressed_slug(args).is_some();
            let validating = args.contains(&"--validate-worktrees");
            // Each clone owns one of the two paths.
            let other = if last {
                "/workspace/first"
            } else {
                "/workspace/second"
            };
            let removed = if !last && !validating {
                json!(["/workspace/first"])
            } else {
                json!([])
            };
            engine.recover_response = Some(if last && !validating {
                json!({"protocol": PROTOCOL, "recover_checks": RECOVER_CHECKS, "error": "named worktree can no longer be read"})
                    .to_string()
            } else {
                json!({"protocol": PROTOCOL, "recover_checks": RECOVER_CHECKS, "outcome": {
                    "repository": "https://forge.example/a/b", "cloned": true,
                    "branches": [], "published": [], "discarded": [],
                    "ignored": if validating { json!([other]) } else { json!([]) },
                    "detached": [], "removed_worktrees": removed
                }})
                .to_string()
            });
        }
        engine.handle(args)
    }));

    let report = session_recover(
        env.workspace.path(),
        "alice",
        RecoverAction::Discard,
        None,
        &[],
        &[
            PathBuf::from("/workspace/first"),
            PathBuf::from("/workspace/second"),
        ],
    )
    .unwrap();
    assert_eq!(report.request, RecoverRequest::WorktreeDiscard);
    assert_eq!(report.clones.len(), 1, "{report:?}");
    assert_eq!(report.clones[0].removed_worktrees, vec!["/workspace/first".to_owned()]);
    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert_eq!(report.failed[0].repository, second.url);
    assert!(report.withheld.is_empty(), "{report:?}");
    let summary = report.failure_summary().unwrap();
    assert!(summary.contains("run the listing form again"), "{summary}");
    assert!(
        summary.contains("inspect each failed clone and the paths not removed"),
        "{summary}"
    );
    assert!(
        summary.contains("name with --worktree only paths that still exist"),
        "{summary}"
    );
}

/// #17868: a rejected report names no value the container sent.
#[test]
#[serial]
fn a_malformed_report_keeps_the_rejected_value_out_of_the_failure() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    env.with(|e| {
        e.recover_response = Some(
            json!({"protocol": PROTOCOL, "recover_checks": RECOVER_CHECKS, "outcome": {
                "repository": "https://forge.example/a/b", "cloned": "rejected-sentinel"}})
            .to_string(),
        )
    });
    let report =
        recover_session(env.workspace.path(), "alice", RecoverAction::List, None, &[]).unwrap();
    assert_eq!(report.failed[0].error, "private workspace recover returned an invalid report");
}

fn two_clone_recovery_session() -> (Env, RepoId) {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    let mut config = env.config.clone();
    let second = identify("https://forge.example/a/c").unwrap();
    config.schema_version = 2;
    config.repositories.push(Registered {
        repository: second.url.clone(),
        base: "main".into(),
        slug: second.slug.clone(),
    });
    save(&env.dir.join("workspace.json"), &config).unwrap();
    (env, second)
}

#[test]
#[serial]
#[serial(loom_config_env)]
fn supervised_job_forwards_seat_env_for_the_selected_clone_and_issue_only() {
    use crate::env_test_support::EnvGuard;
    use crate::seat_env::{ISSUE_ENV, REPO_ENV};

    const URL: &str = "EXAMPLE_SERVICE_URL";
    let (env, second) = two_clone_recovery_session();
    let defaults = env.workspace.path().join("defaults.json");
    let tier = json!({"accounts":{"session":{"seatEnv":{
        "passthrough":[URL],
        "secretFile":{"variable":"EXAMPLE_KEY_FILE","classes":{}}
    }}}});
    std::fs::write(&defaults, tier.to_string()).unwrap();
    let _tier = EnvGuard::set("LOOM_CONFIG_DEFAULTS_FILE", &defaults);
    let _url = EnvGuard::set(URL, "https://service.invalid");
    let _parent = EnvGuard::set(REPO_ENV, "other/repo")
        .and_set(ISSUE_ENV, Some("7".as_ref()))
        .and_set("EXAMPLE_KEY_FILE", Some("/host/other.key".as_ref()));
    for issue in [Some(42), None] {
        let args = JobArgs {
            name: "alice".into(),
            kind: JobKind::Role,
            owner: "test".into(),
            issue,
            branch: None,
            repository: Some(second.url.clone()),
            command: vec!["true".into()],
        };
        let code = lifecycle::run_job_with(env.workspace.path(), args, |exec| {
            let cmd = crate::session_exec::exec_command(&exec, "fixture");
            let argv: Vec<_> = cmd.get_args().filter_map(|arg| arg.to_str()).collect();
            let forwarded = |name| argv.windows(2).any(|pair| pair == ["--env", name]);
            assert!(forwarded(URL));
            assert!(!forwarded("EXAMPLE_KEY_FILE"));
            assert!(!argv.iter().any(|arg| arg.contains("service.invalid")));
            for (name, expected) in [(REPO_ENV, "a/c"), (ISSUE_ENV, "42")] {
                assert_eq!(forwarded(name), issue.is_some());
                let value = cmd
                    .get_envs()
                    .find(|(k, _)| *k == name)
                    .and_then(|(_, v)| v?.to_str());
                assert_eq!(value, issue.map(|_| expected));
            }
            Ok(0)
        })
        .unwrap();
        assert_eq!(code, 0);
    }
}

/// #17868: a session image older than the host. Its "owns nothing" answer
/// moves no removal to the clone beside it, and its refusal text is not shown.
#[test]
#[serial]
fn an_older_images_replies_authorize_no_removal_and_are_not_quoted() {
    let (env, _) = two_clone_recovery_session();
    let engine = env.engine.clone();
    let _wrap = docker::fake::install(Box::new(move |args: &[&str]| {
        let mut engine = engine.borrow_mut();
        if args.contains(&"recover") {
            let legacy = addressed_slug(args).is_some();
            let validating = args.contains(&"--validate-worktrees");
            let outcome = json!({
                "repository": "https://forge.example/a/b", "cloned": !legacy,
                "branches": [], "published": [], "discarded": [],
                "ignored": if legacy { json!(["/workspace/first"]) } else { json!([]) },
                "detached": []
            });
            engine.recover_response = Some(
                match (legacy, validating) {
                    (true, true) => json!({"protocol": PROTOCOL, "outcome": outcome}),
                    (true, false) => json!({"protocol": PROTOCOL, "error": "rejected-sentinel"}),
                    _ => json!({"protocol": PROTOCOL, "recover_checks": RECOVER_CHECKS,
                            "outcome": outcome}),
                }
                .to_string(),
            );
        }
        engine.handle(args)
    }));

    let error = session_recover(
        env.workspace.path(),
        "alice",
        RecoverAction::Discard,
        None,
        &[],
        &[PathBuf::from("/workspace/first")],
    )
    .unwrap_err();
    assert!(message(&error).contains("no worktree was removed"), "{error:#}");
    assert!(message(&error).contains("too old to confirm"), "{error:#}");
    assert!(env.engine().calls.iter().all(|call| {
        !call.iter().any(|a| a == "--discard") || call.iter().any(|a| a == "--validate-worktrees")
    }));

    let report =
        recover_session(env.workspace.path(), "alice", RecoverAction::List, None, &[]).unwrap();
    assert_eq!(report.clones.len(), 1, "{report:?}");
    assert!(!report.failed[0].error.contains("sentinel"), "{report:?}");
    assert!(report.failed[0].error.contains("too old"), "{report:?}");
}

/// A synthetic worker outcome that records which branch action it received.
fn branch_recovery_reply(args: &[&str], cloned: bool) -> Value {
    let repository = args
        .windows(2)
        .find(|pair| pair[0] == "--repository")
        .unwrap()[1];
    let acted_on = |flag| {
        if cloned && args.contains(&flag) {
            vec!["topic"]
        } else {
            Vec::new()
        }
    };
    json!({"protocol": PROTOCOL, "outcome": {
        "repository": repository, "cloned": cloned, "branches": [],
        "published": acted_on("--publish"), "discarded": acted_on("--discard"),
        "ignored": [], "detached": []
    }})
}

/// Until the worker distinguishes a damaged directory from a missing clone,
/// a negative answer is ambiguous, even alongside a completed branch action.
#[test]
#[serial]
fn legacy_absence_fails_the_report_and_preserves_the_sibling_outcome() {
    let (env, second) = two_clone_recovery_session();
    let primary = env.config.repository.clone();
    let engine = env.engine.clone();
    let _wrap = docker::fake::install(Box::new(move |args| {
        let mut engine = engine.borrow_mut();
        if args.contains(&"recover") {
            let reply = branch_recovery_reply(args, addressed_slug(args).is_none());
            engine.recover_response = Some(reply.to_string());
        }
        engine.handle(args)
    }));
    for action in [
        RecoverAction::List,
        RecoverAction::Publish,
        RecoverAction::Discard,
    ] {
        let report =
            recover_session(env.workspace.path(), "alice", action, None, &["topic".into()])
                .unwrap();
        assert_eq!(report.clones.len(), 1, "{report:?}");
        let clone = &report.clones[0];
        assert_eq!(clone.repository, primary);
        assert_eq!(clone.published == ["topic"], action == RecoverAction::Publish);
        assert_eq!(clone.discarded == ["topic"], action == RecoverAction::Discard);
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].repository, second.url);
        assert_eq!(report.failed[0].path, format!("{WORK_ROOT}/{}", second.slug));
        assert!(report.failed[0]
            .error
            .contains("cannot distinguish an absent clone"));
        assert!(report.failure_summary().is_some());
    }
}

/// The host must learn the running worker's capability before sending an
/// action a legacy host would have stopped. Capture the actual exec order.
#[test]
#[serial]
fn branch_recovery_after_a_refusal_requires_worker_support_before_dispatch() {
    let (env, second) = two_clone_recovery_session();
    for supported in [false, true] {
        for action in [RecoverAction::Publish, RecoverAction::Discard] {
            let engine = env.engine.clone();
            let calls = Rc::new(RefCell::new(Vec::new()));
            let recorded = calls.clone();
            let _wrap = docker::fake::install(Box::new(move |args| {
                let mut engine = engine.borrow_mut();
                if args.first() == Some(&"top") {
                    recorded.borrow_mut().push("idle check");
                }
                if args.contains(&"capabilities") {
                    assert_eq!(args[1], CONTAINER_ID);
                    recorded.borrow_mut().push("probe");
                    let capabilities = if supported {
                        json!({"checked_branch_recovery": true})
                    } else {
                        json!({})
                    };
                    return Ok(capabilities.to_string());
                }
                if args.contains(&"recover") {
                    assert!(args
                        .windows(2)
                        .any(|pair| pair == [CONTAINER_ID, "loom-daemon"]));
                    let operation = if args.contains(&"--publish") {
                        "publish"
                    } else if args.contains(&"--discard") {
                        "discard"
                    } else {
                        "list"
                    };
                    recorded.borrow_mut().push(operation);
                    let mut reply = if addressed_slug(args).is_none() {
                        json!({"protocol": PROTOCOL, "error": "first clone refused"})
                    } else {
                        branch_recovery_reply(args, true)
                    };
                    if supported {
                        reply["recover_checks"] = json!(RECOVER_CHECKS);
                    }
                    engine.recover_response = Some(reply.to_string());
                }
                engine.handle(args)
            }));
            let report =
                recover_session(env.workspace.path(), "alice", action, Some(7), &[]).unwrap();
            let requested = if action == RecoverAction::Publish {
                "publish"
            } else {
                "discard"
            };
            let last = if supported { requested } else { "list" };
            assert_eq!(*calls.borrow(), ["idle check", requested, "probe", last]);
            assert_eq!(report.clones[0].repository, second.url);
            assert_eq!(report.failed.len(), 1);
            assert_eq!(
                report.clones[0].published == ["topic"],
                supported && action == RecoverAction::Publish
            );
            assert_eq!(
                report.clones[0].discarded == ["topic"],
                supported && action == RecoverAction::Discard
            );
            // #17918: either way the advice is the branch action's own, and
            // names the withholding when there was one.
            assert_eq!(
                report.request,
                if action == RecoverAction::Publish {
                    RecoverRequest::Publish
                } else {
                    RecoverRequest::BranchDiscard
                }
            );
            let summary = report.failure_summary().unwrap();
            let retried = if action == RecoverAction::Publish {
                "the publish"
            } else {
                "the discard with the same branch scope"
            };
            assert!(!summary.contains("--worktree"), "{summary}");
            if supported {
                assert!(report.withheld_branch_actions.is_empty());
                assert!(summary.ends_with(&format!("then retry {retried}")), "{summary}");
                assert!(!summary.contains("only listed"), "{summary}");
            } else {
                assert_eq!(report.withheld_branch_actions, [second.url.as_str()]);
                assert!(summary.ends_with(&format!("before retrying {retried}.")), "{summary}");
                assert!(summary.contains("only listed"), "{summary}");
            }
        }
    }
}

/// Losing the Docker client can leave the worker running. Even a current
/// image must prove the same seat idle before the next branch mutation.
#[test]
#[serial]
fn branch_recovery_rechecks_idle_after_a_lost_exec() {
    for action in [RecoverAction::Publish, RecoverAction::Discard] {
        for seat in ["busy", "idle", "stopped", "unreachable"] {
            let (env, second) = two_clone_recovery_session();
            let engine = env.engine.clone();
            let container = env.config.container.clone();
            let _wrap = docker::fake::install(Box::new(move |args| {
                let mut engine = engine.borrow_mut();
                if args == ["inspect", CONTAINER_ID] && seat == "unreachable" {
                    engine.handle(args)?;
                    bail!("cannot inspect container");
                }
                if args.contains(&"recover") {
                    if addressed_slug(args).is_none() {
                        if seat == "busy" {
                            engine
                                .processes
                                .get_mut(&container)
                                .unwrap()
                                .push("loom-daemon private-workspace recover".into());
                        } else if seat == "stopped" {
                            engine.containers.get_mut(&container).unwrap()["State"]["Running"] =
                                json!(false);
                        }
                        bail!("lost Docker connection");
                    }
                    assert!(engine
                        .calls
                        .iter()
                        .any(|call| call == &["inspect", CONTAINER_ID]));
                    if matches!(seat, "busy" | "idle") {
                        let tops: Vec<_> = engine
                            .calls
                            .iter()
                            .filter(|call| call[0] == "top")
                            .collect();
                        assert_eq!(tops.len(), 2);
                        assert_eq!(tops[1][1], CONTAINER_ID);
                    }
                    let mut reply = branch_recovery_reply(args, true);
                    reply["recover_checks"] = json!(RECOVER_CHECKS);
                    engine.recover_response = Some(reply.to_string());
                }
                engine.handle(args)
            }));
            let report =
                recover_session(env.workspace.path(), "alice", action, None, &["topic".into()])
                    .unwrap();
            assert_eq!(report.failed.len(), 1);
            assert_eq!(report.failed[0].repository, env.config.repository);
            assert_eq!(report.clones[0].repository, second.url);
            let calls = &env.engine().calls;
            let sibling = calls
                .iter()
                .find(|call| call.iter().any(|arg| arg == &second.url))
                .unwrap();
            let mutated = sibling
                .iter()
                .any(|arg| matches!(arg.as_str(), "--publish" | "--discard"));
            assert_eq!(mutated, seat == "idle", "{seat}: {sibling:?}");
            if seat != "idle" {
                assert_eq!(report.withheld_branch_actions, [second.url.as_str()]);
            } else {
                assert!(report.withheld_branch_actions.is_empty());
            }
        }
    }
}

// ---------------------------------------------------------------------------
// #14111: converging a declared binding without an operator.
// ---------------------------------------------------------------------------

const NEW_REPO: &str = "https://forge.example/a/c";

fn converge_one(env: &Env, repository: &str, base: &str) -> Result<Converged> {
    converge(env.workspace.path(), "alice", repository, base, &|| Ok(()))
}

fn registered(env: &Env) -> Vec<String> {
    load(&env.dir)
        .unwrap()
        .repositories
        .into_iter()
        .map(|r| r.repository)
        .collect()
}

/// Calls that would remove, stop or recreate anything.
fn destructive(env: &Env) -> Vec<String> {
    env.mutations()
        .into_iter()
        .filter(|m| {
            ["stop ", "rm ", "run ", "volume "]
                .iter()
                .any(|prefix| m.starts_with(prefix))
        })
        .collect()
}

#[test]
#[serial]
fn converge_registers_a_missing_repository_on_an_idle_session_and_keeps_everything() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    assert_eq!(converge_one(&env, NEW_REPO, "main").unwrap(), Converged::Registered);
    assert_eq!(registered(&env), [NEW_REPO]);
    let config = load(&env.dir).unwrap();
    assert_eq!(config.repository, "https://forge.example/a/b", "the primary is unchanged");
    assert_eq!(destructive(&env), Vec::<String>::new(), "{:?}", env.mutations());
    assert!(env.engine().containers[&env.config.container]["Id"] == CONTAINER_ID);
    assert!(env.engine().volumes.contains_key(&env.config.volume));

    // Converged: the repeat reads no engine state at all.
    let calls = env.engine().calls.len();
    assert_eq!(converge_one(&env, NEW_REPO, "main").unwrap(), Converged::Present);
    assert_eq!(
        converge_one(&env, "https://forge.example/a/b.git", "main").unwrap(),
        Converged::Present
    );
    assert_eq!(env.engine().calls.len(), calls, "a present binding costs no docker call");
}

#[test]
#[serial]
fn converge_defers_a_busy_account_and_never_interrupts_it() {
    // A worker the lease does not name.
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    env.with(|e| {
        e.processes
            .get_mut(&env.config.container)
            .unwrap()
            .push("codex exec".into());
    });
    let error = converge_one(&env, NEW_REPO, "main").unwrap_err();
    assert!(error.downcast_ref::<AccountBusy>().is_some(), "{error:#}");
    assert_eq!(env.mutations(), Vec::<String>::new());
    assert!(registered(&env).is_empty());

    // A job holding the exclusive lease.
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    let held = lease::Lease::acquire(&env.dir).unwrap();
    let error = converge_one(&env, NEW_REPO, "main").unwrap_err();
    assert!(error.downcast_ref::<AccountBusy>().is_some(), "{error:#}");
    assert!(env.engine().calls.is_empty(), "refused before any docker call");
    drop(held);
}

#[test]
#[serial]
fn converge_refuses_a_hold_and_never_lifts_it() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    // The caller's probe, and the profile's own hold file.
    let probed =
        converge(env.workspace.path(), "alice", NEW_REPO, "main", &|| Err(OperatorHeld.into()));
    assert!(probed.unwrap_err().downcast_ref::<OperatorHeld>().is_some());
    session_hold::write_hold(&env.config.profile, session_hold::now_unix_ms()).unwrap();
    let error = converge_one(&env, NEW_REPO, "main").unwrap_err();
    assert!(error.downcast_ref::<OperatorHeld>().is_some(), "{error:#}");
    assert!(env.held(), "an unattended binding never lifts an operator hold");
    assert_eq!(env.mutations(), Vec::<String>::new());
    assert!(registered(&env).is_empty());
}

#[test]
#[serial]
fn converge_fails_closed_before_docker_on_bad_input() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    for (repository, base, what) in [
        ("http://forge.example/a/c", "main", "HTTPS"),
        ("ssh://git@forge.example/a/c", "main", "HTTPS"),
        ("https://user:token@forge.example/a/c", "main", "HTTPS"),
        (NEW_REPO, "--upload-pack=x", "base"),
    ] {
        let error = converge_one(&env, repository, base).unwrap_err();
        assert!(message(&error).contains(what), "{repository}: {error:#}");
        assert!(!message(&error).contains("token"), "no credential is echoed: {error:#}");
    }
    let unknown =
        converge(env.workspace.path(), "nobody", NEW_REPO, "main", &|| Ok(())).unwrap_err();
    assert!(message(&unknown).contains("account not found"), "{unknown:#}");
    // The registered repository with a different base is a conflict, not a change.
    let error = converge_one(&env, "https://forge.example/a/b", "develop").unwrap_err();
    assert!(message(&error).contains("already configured with base main"), "{error:#}");
    assert!(env.engine().calls.is_empty(), "every refusal precedes the first docker call");
    assert!(registered(&env).is_empty());
}

#[test]
#[serial]
fn converge_does_not_convert_a_host_mounted_session_or_recreate_a_missing_container() {
    // A host-mounted session: session-managed, no private workspace.
    let env = setup();
    std::fs::remove_file(env.dir.join("workspace.json")).unwrap();
    crate::tokens_pool::session_lifecycle::mark_session_managed(
        &env.config.profile,
        &env.config.container,
    )
    .unwrap();
    let error = converge_one(&env, NEW_REPO, "main").unwrap_err();
    assert!(message(&error).contains("host-mounted session"), "{error:#}");
    assert!(env.engine().calls.is_empty());
    assert!(!env.dir.join("workspace.json").exists());

    // A configured account whose container is gone: recovery restores it with
    // the recorded image; a binding must not create one with a default.
    let env = setup();
    env.seed_volume();
    let error = converge_one(&env, NEW_REPO, "main").unwrap_err();
    assert!(message(&error).contains("refusing to recreate"), "{error:#}");
    assert_eq!(env.mutations(), Vec::<String>::new());
    assert!(registered(&env).is_empty(), "nothing was written");
}

#[test]
#[serial]
fn registered_repositories_lists_the_primary_then_the_additional_ones() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    converge_one(&env, NEW_REPO, "main").unwrap();
    let got = registered_repositories(env.workspace.path(), "alice")
        .unwrap()
        .unwrap();
    let urls: Vec<&str> = got.iter().map(|(url, _)| url.as_str()).collect();
    assert_eq!(urls, ["https://forge.example/a/b", NEW_REPO]);
    assert_eq!(got[1].1, "forge.example/a/c");
    // check_binding yields the same key for any spelling.
    assert_eq!(check_binding("https://Forge.example/a/c.git", "main").unwrap(), got[1].1);
}

const OLD_URL: &str = "https://forge.example/old/c";

fn rebind_one(env: &Env, from: &str, to: &str, dry_run: bool) -> Result<RebindReport> {
    // The #9409 fork transient: retry only a pre-mutation busy refusal.
    let mut attempt = 0;
    loop {
        match rebind(env.workspace.path(), "alice", from, to, dry_run) {
            Err(error) if attempt < 20 && error.to_string().contains("busy") => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            other => return other,
        }
    }
}

fn seed_rebind(env: &Env, status: &str, populated: bool) {
    let state = json!({"path": "p", "populated": populated, "branches": [{"branch": "feature/issue-9", "ahead": 1}], "dirty": true, "detached": 0});
    let empty =
        json!({"path": "p", "populated": false, "branches": [], "dirty": false, "detached": 0});
    let body = json!({"protocol": PROTOCOL, "outcome": {"status": status, "from": if status == "moved" { state.clone() } else { empty }, "to": state}});
    env.with(|e| e.rebind_response = Some(body.to_string()));
}

fn register_old(env: &Env, also_new: bool) {
    let mut config = env.config.clone();
    config.schema_version = 2;
    for url in std::iter::once(OLD_URL).chain(also_new.then_some(NEW_REPO)) {
        let id = identify(url).unwrap();
        config.repositories.push(Registered {
            repository: id.url,
            base: "main".into(),
            slug: id.slug,
        });
    }
    save(&env.dir.join("workspace.json"), &config).unwrap();
}

fn rebind_calls(env: &Env) -> usize {
    env.engine()
        .calls
        .iter()
        .filter(|c| c.iter().any(|a| a == "rebind"))
        .count()
}

#[test]
#[serial]
fn rebind_replaces_the_old_registration_after_the_volume_step_and_is_repeatable() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    register_old(&env, false);
    seed_rebind(&env, "moved", true);

    // A dry run asks the worker to verify and changes no registration.
    seed_rebind(&env, "dry_run", true);
    let dry = rebind_one(&env, OLD_URL, NEW_REPO, true).unwrap();
    assert_eq!(dry.status, RebindStatus::DryRun);
    assert_eq!(registered(&env), [OLD_URL]);
    assert!(env
        .engine()
        .calls
        .iter()
        .any(|c| c.iter().any(|a| a == "--dry-run")));

    seed_rebind(&env, "moved", true);
    let report = rebind_one(&env, OLD_URL, NEW_REPO, false).unwrap();
    assert_eq!(report.status, RebindStatus::Moved);
    assert!(report.registration_changed);
    assert_eq!(registered(&env), [NEW_REPO]);
    let new = identify(NEW_REPO).unwrap();
    assert_eq!(load(&env.dir).unwrap().repositories[0].slug, new.slug);
    assert_eq!(report.clone_path, format!("{WORK_ROOT}/{}", new.slug));
    assert_eq!(load(&env.dir).unwrap().repository, "https://forge.example/a/b");
    assert_eq!(destructive(&env), Vec::<String>::new(), "{:?}", env.mutations());
    let call = env
        .engine()
        .calls
        .iter()
        .find(|c| c.iter().any(|a| a == "rebind"))
        .cloned()
        .unwrap();
    assert!(call
        .windows(2)
        .any(|w| w[0] == "--env" && w[1] == format!("LOOM_PRIVATE_REPOSITORY={NEW_REPO}")));

    // Re-running verifies the canonical clone and changes nothing.
    seed_rebind(&env, "already_bound", true);
    let again = rebind_one(&env, OLD_URL, NEW_REPO, false).unwrap();
    assert_eq!(again.status, RebindStatus::AlreadyBound);
    assert!(!again.registration_changed);
    assert_eq!(registered(&env), [NEW_REPO]);
}

#[test]
#[serial]
fn rebind_collapses_a_duplicate_registration_and_reports_two_populated_clones() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    register_old(&env, true);
    // Both populated: reported, nothing changes.
    seed_rebind(&env, "both_populated", true);
    let report = rebind_one(&env, OLD_URL, NEW_REPO, false).unwrap();
    assert_eq!(report.status, RebindStatus::BothPopulated);
    assert!(!report.registration_changed);
    assert_eq!(registered(&env), [OLD_URL, NEW_REPO]);
    // One side unpopulated: the duplicate registration is retired, once.
    seed_rebind(&env, "already_bound", true);
    let report = rebind_one(&env, OLD_URL, NEW_REPO, false).unwrap();
    assert!(report.registration_changed);
    assert_eq!(registered(&env), [NEW_REPO]);
}

#[test]
#[serial]
fn rebind_refuses_busy_held_firewalled_primary_and_unregistered_before_the_volume() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    register_old(&env, false);
    seed_rebind(&env, "moved", true);

    // Busy: a worker no lease names.
    env.with(|e| {
        e.processes
            .get_mut(&env.config.container)
            .unwrap()
            .push("codex exec".into())
    });
    let error = rebind_one(&env, OLD_URL, NEW_REPO, false).unwrap_err();
    assert!(error.downcast_ref::<AccountBusy>().is_some(), "{error:#}");
    env.with(|e| {
        e.processes.get_mut(&env.config.container).unwrap().pop();
    });
    // Busy: a job holds the lease.
    let held = super::tests::reacquire(&env.dir);
    let error = rebind(env.workspace.path(), "alice", OLD_URL, NEW_REPO, false).unwrap_err();
    assert!(error.downcast_ref::<AccountBusy>().is_some(), "{error:#}");
    drop(held);
    // Held: never lifted.
    session_hold::write_hold(&env.config.profile, session_hold::now_unix_ms()).unwrap();
    let error = rebind_one(&env, OLD_URL, NEW_REPO, false).unwrap_err();
    assert!(error.downcast_ref::<OperatorHeld>().is_some(), "{error:#}");
    assert!(env.held());
    assert_eq!(rebind_calls(&env), 0);
    assert_eq!(registered(&env), [OLD_URL]);
    session_hold::lift_holds(std::slice::from_ref(&env.config.profile)).unwrap();

    // Primary, same repository in another spelling, and unregistered.
    for (from, to) in [
        ("https://forge.example/a/b", NEW_REPO),
        (OLD_URL, "https://forge.example/a/b"),
        (OLD_URL, "https://FORGE.example/old/c.git"),
        ("https://forge.example/x/y", NEW_REPO),
    ] {
        assert!(rebind_one(&env, from, to, false).is_err(), "{from} -> {to}");
    }
    assert_eq!(rebind_calls(&env), 0, "refused before any volume exec");
    assert_eq!(registered(&env), [OLD_URL]);

    // Firewalled: the fleet roster marks the canonical repository
    // `firewall: true`, so the move is refused before the volume is touched.
    let _roster = seed_firewall_roster(NEW_REPO);
    let error = rebind_one(&env, OLD_URL, NEW_REPO, false).unwrap_err();
    assert!(message(&error).contains("firewall: true"), "{error:#}");
    assert_eq!(rebind_calls(&env), 0, "refused before any volume exec");
    assert_eq!(registered(&env), [OLD_URL]);
}

/// A cached fleet store whose roster marks `remote` `firewall: true`, reached
/// through a throwaway `$HOME`. The guard restores the environment on drop.
fn seed_firewall_roster(remote: &str) -> (crate::env_test_support::EnvGuard, tempfile::TempDir) {
    use crate::env_test_support::EnvGuard;
    let home = tempfile::tempdir().unwrap();
    let cache = home.path().join(".loom/fleet-store/acme/fleet");
    std::fs::create_dir_all(cache.join("blobs")).unwrap();
    let fleet = json!({
        "_generated": {"schema_version": 1},
        "root": "/srv/src",
        "repos": [{"name": "notebook", "dir": "notebook", "remote": remote, "firewall": true}],
        "state": {},
        "config": {"defaults": {}},
    });
    std::fs::write(cache.join("blobs/fleet-json"), fleet.to_string()).unwrap();
    let manifest = json!({
        "version": 1,
        "repo": "acme/fleet",
        "reference": "main",
        "commit": "0123456789abcdef0123456789abcdef01234567",
        "etag": null,
        "confirmedAt": "2026-11-18T00:00:00Z",
        "files": {"fleet.json": "fleet-json"},
    });
    std::fs::write(cache.join("manifest.json"), manifest.to_string()).unwrap();
    let guard = EnvGuard::set("HOME", home.path())
        .and_set("LOOM_FLEET_REPO", Some("acme/fleet".as_ref()))
        .and_set("LOOM_FLEET_REF", None);
    (guard, home)
}

#[test]
#[serial]
fn rebind_keeps_the_registration_when_the_worker_refuses_a_wrong_repository() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    register_old(&env, false);
    env.with(|e| {
        e.rebind_response = Some(
            json!({"protocol": PROTOCOL, "error": "wrong repository: shares no history"})
                .to_string(),
        )
    });
    let error = rebind_one(&env, OLD_URL, NEW_REPO, false).unwrap_err();
    assert!(message(&error).contains("wrong repository"), "{error:#}");
    assert_eq!(registered(&env), [OLD_URL]);
    assert_eq!(destructive(&env), Vec::<String>::new());
    drop(super::tests::reacquire(&env.dir));
}

// ---- #14451: accounts.session.image / extraMounts on a private-clone seat ----

const DERIVED: &str =
    "ghcr.io/example/derived@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER_DERIVED: &str =
    "ghcr.io/example/derived@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// What the bundle probe prints for an image whose sealed bundle is intact.
fn intact_probe() -> String {
    use crate::tokens_pool::session_image::BUNDLE_PROBE_MARKER;
    let mut assets = BTreeMap::new();
    for relative in bundle::sealed_assets() {
        assets.insert((*relative).to_owned(), format!("digest-of-{relative}"));
    }
    let manifest = bundle::Manifest {
        protocol: bundle::CONTROL_PROTOCOL.into(),
        control_version: bundle::CONTROL_VERSION,
        codex_cli: "codex-cli 0.0.0".into(),
        codex_schema_pin: "0.0.0".into(),
        assets: assets.clone(),
        policy: bundle::expected_policy(),
        registration: bundle::registration(),
    };
    let mut out = serde_json::to_string_pretty(&manifest).unwrap();
    out.push_str(&format!("\n{BUNDLE_PROBE_MARKER}\n"));
    for (path, digest) in assets {
        out.push_str(&format!("{digest}  ./{path}\n"));
    }
    out
}

/// Write `accounts.session` into the workspace's own config tier.
fn configure(env: &Env, image: Option<&str>, mounts: &[(&Path, &str)]) {
    configure_session(env, image, mounts, false)
}

/// [`configure`] with the origin object mirror opt-in (#14680).
fn configure_session(
    env: &Env,
    image: Option<&str>,
    mounts: &[(&Path, &str)],
    object_mirrors: bool,
) {
    let mounts: Vec<Value> = mounts
        .iter()
        .map(|(host, container)| json!({"host": host, "container": container}))
        .collect();
    let mut session = json!({"extraMounts": mounts});
    if let Some(image) = image {
        session["image"] = json!(image);
    }
    if object_mirrors {
        session["objectMirrors"] = json!(true);
    }
    let dir = env.workspace.path().join(".loom");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.json"), json!({"accounts": {"session": session}}).to_string())
        .unwrap();
}

fn operator_start(env: &Env, image: Option<&str>) -> Result<Status> {
    start(env.workspace.path(), "alice", &env.config.repository, "main", image)
}

/// The `docker run` (not `--rm`) calls, parsed.
fn created_runs(env: &Env) -> Vec<Run> {
    env.engine()
        .calls
        .iter()
        .filter(|c| c[0] == "run" && !c.contains(&"--rm".to_owned()))
        .map(|c| {
            let args: Vec<&str> = c.iter().map(String::as_str).collect();
            parse_run(&args[1..])
        })
        .collect()
}

fn probes(env: &Env) -> usize {
    env.engine()
        .calls
        .iter()
        .filter(|c| c[0] == "run" && c.contains(&"/bin/sh".to_owned()))
        .count()
}

fn recorded(env: &Env) -> Config {
    load(&env.dir).unwrap()
}

/// #14500: an operator start releases the seat's sandbox hold
/// (`sandbox_seat_hold`, #14455), exactly as the host-mounted start does.
/// The unattended converge that brings a seat up on its own is no statement
/// about the sandbox, and leaves the hold to age out.
#[test]
#[serial]
fn an_operator_start_releases_the_seats_sandbox_hold_and_an_unattended_one_leaves_it() {
    use crate::tokens_pool::health::inventory_health_snapshot;
    use crate::tokens_pool::sandbox_seat_hold::hold_seat;
    let env = setup();
    env.seed_volume();
    configure(&env, Some(DERIVED), &[]);
    env.with(|e| e.probe_output = Some(intact_probe()));
    let inventory = account_inventory(env.workspace.path(), AccountProvider::Codex).unwrap();
    let now = crate::script_helpers::now_epoch_secs();
    let held = || {
        !inventory_health_snapshot(env.workspace.path(), &inventory, now)
            .unwrap()
            .is_empty()
    };
    assert!(hold_seat(env.workspace.path(), &env.account.id, 600, now).unwrap());
    assert!(held());
    assert!(operator_start(&env, None).unwrap().running);
    assert!(!held(), "an operator start must release the seat's sandbox hold");

    assert!(hold_seat(env.workspace.path(), &env.account.id, 600, now).unwrap());
    assert_eq!(converge_one(&env, NEW_REPO, "main").unwrap(), Converged::Registered);
    assert!(held(), "an unattended start says nothing about the sandbox");
}

#[test]
#[serial]
fn private_status_reports_the_profile_hold_with_running_precedence() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, false);
    let read = || status(env.workspace.path(), &env.config.account).unwrap();

    let stopped = read();
    assert_eq!(stopped.state_label(), "stopped");
    assert_eq!(serde_json::to_value(&stopped).unwrap()["held"], false);

    session_hold::write_hold(&env.config.profile, 1).unwrap();
    let held = read();
    assert_eq!(held.state_label(), "stopped, held (operator stop)");
    assert_eq!(serde_json::to_value(&held).unwrap()["held"], true);

    env.seed_container(CONTAINER_ID, true);
    let running = read();
    assert_eq!(running.state_label(), "running");
    assert_eq!(serde_json::to_value(&running).unwrap()["held"], true);

    assert!(env.engine().calls.iter().all(|call| {
        let args = call.iter().map(String::as_str).collect::<Vec<_>>();
        matches!(
            args.as_slice(),
            ["info", "--format", "{{.ID}}"]
                | ["container", "ls", "-a", "--format", "{{.Names}}"]
                | ["inspect", _]
                | ["volume", "inspect", _]
                | ["ps", "-a", "--filter", _, "--format", "{{.Names}}"]
        )
    }));
}

#[test]
#[serial]
fn a_private_start_creates_from_the_configured_image_and_read_only_mounts() {
    let env = setup();
    env.seed_volume();
    let pdk = tempfile::tempdir().unwrap();
    configure(&env, Some(DERIVED), &[(pdk.path(), "/opt/pdk")]);
    env.with(|e| e.probe_output = Some(intact_probe()));
    let status = operator_start(&env, None).unwrap();

    let runs = created_runs(&env);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].image, DERIVED);
    let pdk_mount = runs[0]
        .mounts
        .iter()
        .find(|m| m["Destination"] == "/opt/pdk")
        .expect("the extra mount is created");
    assert_eq!(pdk_mount["RW"], false);
    assert_eq!(pdk_mount["Source"], json!(pdk.path()));
    assert!(runs[0].labels.contains_key("loom.extra-mounts"));
    // The probe ran before anything was created from the image.
    assert_eq!(probes(&env), 1);
    let calls = env.engine().calls.clone();
    let probe_at = calls
        .iter()
        .position(|c| c.contains(&"/bin/sh".to_owned()))
        .unwrap();
    let create_at = calls
        .iter()
        .position(|c| c[0] == "run" && !c.contains(&"--rm".to_owned()))
        .unwrap();
    assert!(probe_at < create_at);
    // Recorded, validated and reported.
    let saved = recorded(&env);
    assert_eq!(saved.session_image.as_deref(), Some(DERIVED));
    assert_eq!(saved.extra_mounts.len(), 1);
    assert_eq!(status.image.as_deref(), Some(DERIVED));
    assert_eq!(status.extra_mounts, saved.extra_mounts);
    let json = serde_json::to_value(&status).unwrap();
    assert_eq!(json["image"], DERIVED);
    assert_eq!(json["extra_mounts"][0]["container"], "/opt/pdk");
}

#[test]
#[serial]
fn an_explicit_image_beats_the_configured_one_and_is_not_probed_as_it() {
    let env = setup();
    env.seed_volume();
    configure(&env, Some(DERIVED), &[]);
    operator_start(&env, Some(IMAGE)).unwrap();
    assert_eq!(created_runs(&env)[0].image, IMAGE);
    assert_eq!(probes(&env), 0);
    assert_eq!(recorded(&env).session_image, None);
}

#[test]
#[serial]
fn a_failing_bundle_probe_refuses_before_any_container_exists() {
    let env = setup();
    env.seed_volume();
    let pdk = tempfile::tempdir().unwrap();
    configure(&env, Some(DERIVED), &[(pdk.path(), "/opt/pdk")]);
    env.with(|e| e.probe_output = None);
    let error = operator_start(&env, None).unwrap_err();
    assert!(message(&error).contains("override image"), "{error:#}");
    assert!(created_runs(&env).is_empty());
    assert!(env.engine().containers.is_empty());
    assert_eq!(recorded(&env).session_image, None);
    assert!(recorded(&env).extra_mounts.is_empty());
}

#[test]
#[serial]
fn a_recreate_after_stop_and_start_applies_the_new_configuration() {
    let env = setup();
    env.seed_volume();
    let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    configure(&env, Some(DERIVED), &[(first.path(), "/opt/pdk")]);
    env.with(|e| e.probe_output = Some(intact_probe()));
    operator_start(&env, None).unwrap();
    stop(env.workspace.path(), "alice", false).unwrap();
    assert!(env.engine().containers.is_empty());
    configure(&env, Some(OTHER_DERIVED), &[(second.path(), "/opt/models")]);
    operator_start(&env, None).unwrap();
    let runs = created_runs(&env);
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[1].image, OTHER_DERIVED);
    assert!(runs[1]
        .mounts
        .iter()
        .any(|m| m["Destination"] == "/opt/models"));
    assert!(runs[1]
        .mounts
        .iter()
        .all(|m| m["Destination"] != "/opt/pdk"));
    assert_eq!(recorded(&env).session_image.as_deref(), Some(OTHER_DERIVED));
}

#[test]
#[serial]
fn recover_recreates_with_the_recorded_image_and_mounts_not_the_edited_config() {
    let env = setup();
    env.seed_volume();
    let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    configure(&env, Some(DERIVED), &[(first.path(), "/opt/pdk")]);
    env.with(|e| e.probe_output = Some(intact_probe()));
    operator_start(&env, None).unwrap();
    // The container is lost; the config is edited behind the seat's back.
    env.with(|e| {
        e.containers.clear();
        e.processes.clear();
        e.images.push(DERIVED.into());
    });
    configure(&env, Some(OTHER_DERIVED), &[(second.path(), "/opt/models")]);
    // Neither the stale hint nor the edited config decides: the record does.
    env.recover(Some(IMAGE)).unwrap();
    let runs = created_runs(&env);
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[1].image, DERIVED);
    assert!(runs[1]
        .mounts
        .iter()
        .any(|m| m["Destination"] == "/opt/pdk" && m["RW"] == false));
    assert!(runs[1]
        .mounts
        .iter()
        .all(|m| m["Destination"] != "/opt/models"));
    // Re-verified on the way.
    assert_eq!(probes(&env), 2);
}

#[test]
#[serial]
fn recover_refuses_a_not_yet_rebuilt_override_image_and_never_substitutes_one() {
    let env = setup();
    env.seed_volume();
    configure(&env, Some(DERIVED), &[]);
    env.with(|e| e.probe_output = Some(intact_probe()));
    operator_start(&env, None).unwrap();
    // A daemon roll: the image's sealed bundle no longer matches.
    env.with(|e| {
        e.containers.clear();
        e.processes.clear();
        e.images.push(DERIVED.into());
        e.probe_output = Some(intact_probe().replace(
            &format!("\"control_version\": {}", bundle::CONTROL_VERSION),
            &format!("\"control_version\": {}", bundle::CONTROL_VERSION + 1),
        ));
    });
    let before = created_runs(&env).len();
    let error = env.recover(Some(IMAGE)).unwrap_err();
    assert!(message(&error).contains("override image"), "{error:#}");
    assert_eq!(created_runs(&env).len(), before, "nothing was created, stock or otherwise");
    assert!(env.engine().containers.is_empty());
}

#[test]
#[serial]
fn private_extra_mounts_pass_the_denylist_before_docker() {
    let ok = tempfile::tempdir().unwrap();
    let home = dirs::home_dir().expect("a home directory");
    let cases: Vec<(&str, PathBuf, &str)> = vec![
        ("host /", PathBuf::from("/"), "/opt/x"),
        ("host home", home.clone(), "/opt/x"),
        ("target is /", ok.path().to_path_buf(), "/"),
        ("target is /workspace", ok.path().to_path_buf(), "/workspace"),
        ("target in /workspace", ok.path().to_path_buf(), "/workspace/data"),
        ("target is the profile", ok.path().to_path_buf(), "/home/loom/.codex-profile"),
        (
            "target nests in the profile",
            ok.path().to_path_buf(),
            "/home/loom/.codex-profile/pdk",
        ),
        ("target is the bundle root", ok.path().to_path_buf(), bundle::CONTROL_ROOT),
        ("target is the forge config", ok.path().to_path_buf(), "/run/loom-gh"),
    ];
    for (what, host, target) in cases {
        let env = setup();
        env.seed_volume();
        configure(&env, None, &[(&host, target)]);
        let error = operator_start(&env, None).expect_err(what);
        assert!(message(&error).contains("refusing"), "{what}: {error:#}");
        assert!(created_runs(&env).is_empty(), "{what}: nothing reached docker run");
        assert!(recorded(&env).extra_mounts.is_empty(), "{what}: nothing was recorded");
    }
    // Two overlapping extras are refused too.
    let env = setup();
    env.seed_volume();
    configure(&env, None, &[(ok.path(), "/opt/pdk"), (ok.path(), "/opt/pdk/sub")]);
    let error = operator_start(&env, None).unwrap_err();
    assert!(message(&error).contains("overlapping"), "{error:#}");
    assert!(created_runs(&env).is_empty());
}

#[test]
#[serial]
fn validation_counts_recorded_extra_mounts_and_still_fails_closed() {
    let env = setup();
    let pdk = tempfile::tempdir().unwrap();
    let mut config = env.config.clone();
    config.extra_mounts = vec![crate::tokens_pool::session_image::ExtraMount {
        host: pdk.path().to_path_buf(),
        container: PathBuf::from("/opt/pdk"),
    }];
    let good = session_container(&config, CONTAINER_ID, true, IMAGE);
    docker::validate_settings(&config, &good).unwrap();
    // A recorded mount the container lacks.
    let mut missing = good.clone();
    missing["Mounts"].as_array_mut().unwrap().pop();
    assert!(docker::validate_settings(&config, &missing).is_err());
    // A mount nobody recorded.
    let unrecorded = session_container(&config, CONTAINER_ID, true, IMAGE);
    assert!(docker::validate_settings(&env.config, &unrecorded).is_err());
    // A recorded mount that is writable, or from another source.
    let mut writable = good.clone();
    writable["Mounts"]
        .as_array_mut()
        .unwrap()
        .last_mut()
        .unwrap()["RW"] = json!(true);
    assert!(docker::validate_settings(&config, &writable).is_err());
    let mut moved = good;
    moved["Mounts"].as_array_mut().unwrap().last_mut().unwrap()["Source"] = json!("/etc");
    assert!(docker::validate_settings(&config, &moved).is_err());
}

#[test]
#[serial]
fn without_the_configuration_a_private_start_is_unchanged() {
    let env = setup();
    env.seed_volume();
    let status = operator_start(&env, None).unwrap();
    let runs = created_runs(&env);
    assert_eq!(runs[0].image, release());
    assert_eq!(runs[0].mounts.len(), 2 + bundle::PROFILE_CONTROLS.len());
    assert!(!runs[0].labels.contains_key("loom.extra-mounts"));
    assert_eq!(probes(&env), 0);
    assert!(status.extra_mounts.is_empty());
    let text = std::fs::read_to_string(env.dir.join("workspace.json")).unwrap();
    assert!(!text.contains("extra_mounts") && !text.contains("session_image"), "{text}");
}

// ---------------------------------------------------------------------------
// Issue #14112: the seat's image follows the daemon's release.
// ---------------------------------------------------------------------------

const LEGACY_LATEST: &str = "ghcr.io/2amlogic/loom-worker-session:latest";

/// The release image of the daemon under test.
fn release() -> String {
    crate::tokens_pool::session_lifecycle::release_session_image(
        crate::tokens_pool::session_lifecycle::DAEMON_RELEASE_TAG,
    )
}

#[test]
#[serial]
fn a_private_start_without_an_image_uses_the_daemons_release_image() {
    use crate::tokens_pool::session_lifecycle::{DAEMON_RELEASE_TAG, DEFAULT_SESSION_IMAGE};
    let env = setup();
    env.seed_volume();
    let status = operator_start(&env, None).unwrap();
    // The tag the release workflow publishes, never the mutable `:latest`.
    assert!(release().ends_with(DAEMON_RELEASE_TAG), "{}", release());
    assert_ne!(release(), DEFAULT_SESSION_IMAGE);
    assert_eq!(created_runs(&env)[0].image, release());
    // The stock image is not recorded as a configured one: `recover` of a
    // missing stock seat still refuses to invent an image.
    assert_eq!(recorded(&env).session_image, None);
    assert_eq!(status.image.as_deref(), Some(release().as_str()));
    assert_eq!(status.expected_image.as_deref(), Some(release().as_str()));
    // A plain start never swaps a running seat's image, not even for an
    // explicit one: that takes a stop first.
    let error = operator_start(&env, Some(IMAGE)).unwrap_err();
    assert!(message(&error).contains("session image differs"), "{error:#}");
}

#[test]
#[serial]
fn private_status_names_the_expected_image_beside_the_running_one() {
    let read = |env: &Env| status(env.workspace.path(), "alice").unwrap();
    // A seat a roll left behind: the two differ, and the difference is reported.
    let env = setup();
    env.seed_volume();
    env.seed_container_on(CONTAINER_ID, true, LEGACY_LATEST);
    let stale = read(&env);
    assert_eq!(stale.image.as_deref(), Some(LEGACY_LATEST));
    assert_eq!(stale.expected_image.as_deref(), Some(release().as_str()));
    assert_eq!(stale.image_difference(), Some((LEGACY_LATEST, release().as_str())));
    let json = serde_json::to_value(&stale).unwrap();
    assert_eq!(json["image"], LEGACY_LATEST);
    assert_eq!(json["expected_image"], release().as_str());
    // On the release image, as Docker records it with the pull's digest
    // (#13479): expected and running agree.
    env.seed_container_on(CONTAINER_ID, true, &format!("{}@sha256:{}", release(), "a".repeat(64)));
    let current = read(&env);
    assert_eq!(current.expected_image.as_deref(), Some(release().as_str()));
    assert_eq!(current.image_difference(), None);
    // A recorded override is what the seat is expected on.
    let env = setup();
    env.seed_volume();
    env.with(|e| e.images.push(DERIVED.into()));
    let mut config = env.config.clone();
    config.session_image = Some(DERIVED.into());
    save(&env.dir.join("workspace.json"), &config).unwrap();
    env.seed_container_on(CONTAINER_ID, true, DERIVED);
    let pinned = read(&env);
    assert_eq!(pinned.expected_image.as_deref(), Some(DERIVED));
    assert_eq!(pinned.image_difference(), None, "matching configured digest pin");
    env.seed_container_on(CONTAINER_ID, true, OTHER_DERIVED);
    assert_eq!(read(&env).image_difference(), Some((OTHER_DERIVED, DERIVED)));
    // An image outside the stock repositories expects itself.
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    let explicit = read(&env);
    assert_eq!(explicit.expected_image.as_deref(), Some(IMAGE));
    // No container and nothing recorded: unknown, not the release image.
    let env = setup();
    let unknown = read(&env);
    assert_eq!(unknown.image, None);
    assert_eq!(unknown.expected_image, None);
    assert_eq!(unknown.image_difference(), None);
}

#[test]
#[serial]
fn an_explicit_stock_tag_or_digest_follows_the_release() {
    use crate::tokens_pool::session_lifecycle::SESSION_IMAGE_REPOSITORY;

    for image in [
        format!("{SESSION_IMAGE_REPOSITORY}:0.20.30"),
        format!("{SESSION_IMAGE_REPOSITORY}@sha256:{}", "a".repeat(64)),
    ] {
        let env = setup();
        env.seed_volume();
        let started = operator_start(&env, Some(&image)).unwrap();
        assert_eq!(started.image_difference(), Some((image.as_str(), release().as_str())));
        assert_eq!(env.roll_to(&release()).unwrap(), Rolled::Recreated);
        assert_eq!(created_runs(&env).last().unwrap().image, release());
    }
}

#[test]
#[serial]
fn an_idle_seat_on_a_stale_stock_image_is_recreated_on_the_release_image_and_keeps_everything() {
    for stale in [
        LEGACY_LATEST,
        "ghcr.io/rjwalters/loom-worker-session:latest",
    ] {
        let env = setup();
        env.seed_volume();
        env.seed_container_on(CONTAINER_ID, true, stale);
        let profile = env.config.profile.clone();
        let before = (
            std::fs::read_to_string(env.dir.join("workspace.json")).unwrap(),
            std::fs::read_to_string(profile.join("auth.json")).unwrap(),
            env.engine().volumes.clone(),
        );
        assert_eq!(env.roll_to(&release()).unwrap(), Rolled::Recreated);
        let calls = env.engine().calls.clone();
        let first = |verb: &str| {
            calls
                .iter()
                .position(|call| call.first().is_some_and(|arg| arg == verb))
                .unwrap_or_else(|| panic!("no `{verb}` call in {calls:?}"))
        };
        assert!(first("pull") < first("stop"), "{calls:?}");
        assert!(first("stop") < first("run"), "{calls:?}");
        assert_eq!(
            env.mutations(),
            [
                format!("stop {CONTAINER_ID}"),
                format!("rename {CONTAINER_ID} {}-previous-{CONTAINER_ID}", env.config.container),
                "run --rm provision-controls".into(),
                format!("run {}", release()),
                "exec setup".into(),
                "exec control".into(),
                format!("rm {CONTAINER_ID}"),
            ]
        );
        assert_eq!(env.engine().containers.len(), 1);
        // The account volume (and every clone on it), the credentials and
        // the seat's record are exactly as they were; no `prepare` ran.
        assert_eq!(
            (
                std::fs::read_to_string(env.dir.join("workspace.json")).unwrap(),
                std::fs::read_to_string(profile.join("auth.json")).unwrap(),
                env.engine().volumes.clone(),
            ),
            before
        );
        assert!(calls.iter().all(|c| !c.iter().any(|a| a == "prepare")));
        let state = env.engine().containers[&env.config.container].clone();
        assert_ne!(state["Id"], CONTAINER_ID, "a fresh container");
        assert_eq!(state["Config"]["Image"], release().as_str());
        assert!(state["State"]["Running"] == true);
        assert!(state["Mounts"].as_array().unwrap().iter().any(|m| {
            m["Type"] == "volume" && m["Name"] == env.config.volume && m["Destination"] == ROOT
        }));
        docker::validate_settings(&env.config, &state).unwrap();
        let status = status(env.workspace.path(), "alice").unwrap();
        assert_eq!(status.image.as_deref(), Some(release().as_str()));
        assert_eq!(status.expected_image.as_deref(), Some(release().as_str()));
        // A second roll finds nothing to do and touches nothing.
        let done = env.mutations().len();
        assert_eq!(env.roll_to(&release()).unwrap(), Rolled::Unchanged);
        assert_eq!(env.mutations().len(), done);
    }
}

#[test]
#[serial]
fn a_seat_a_job_or_worker_is_using_defers_its_roll_and_is_never_interrupted() {
    // Another holder of the exclusive account lease (a job, a sweep, a
    // lifecycle command): typed busy, and not one container call.
    let env = setup();
    env.seed_volume();
    env.seed_container_on(CONTAINER_ID, true, LEGACY_LATEST);
    let holder = lease::Lease::acquire(&env.dir).unwrap();
    let error = env.roll_to(&release()).unwrap_err();
    assert!(error.downcast_ref::<AccountBusy>().is_some(), "{error:#}");
    assert_eq!(env.engine().calls, vec![vec!["info", "--format", "{{.ID}}"]]);
    drop(holder);

    // No lease names it, but a worker is alive inside the seat.
    let env = setup();
    env.seed_volume();
    env.seed_container_on(CONTAINER_ID, true, LEGACY_LATEST);
    env.with(|e| {
        e.processes
            .get_mut(&env.config.container)
            .unwrap()
            .push("codex exec".into());
    });
    let error = env.roll_to(&release()).unwrap_err();
    assert!(error.downcast_ref::<AccountBusy>().is_some(), "{error:#}");
    assert_eq!(env.mutations(), Vec::<String>::new(), "{:?}", env.engine().calls);
    assert_eq!(env.engine().containers[&env.config.container]["State"]["Running"], true);
    // Nothing was pulled for a seat that could not be rolled.
    assert!(!env.engine().calls.iter().any(|c| c[0] == "pull"));

    // A live exec record under a durable job lease: the stale-lease refusal
    // stands, and the seat is not touched either.
    let env = setup();
    env.seed_volume();
    env.seed_container_on(CONTAINER_ID, true, LEGACY_LATEST);
    save(&env.dir.join("job.json"), &stale_job(CONTAINER_ID)).unwrap();
    let id = exec_id(1);
    env.seed_exec(&id, exec_record(&id, CONTAINER_ID, true, json!(null), 99));
    let error = env.roll_to(&release()).unwrap_err();
    assert!(error.is::<AccountBusy>(), "{error:#}");
    assert_eq!(env.mutations(), Vec::<String>::new());
    assert!(env.dir.join("job.json").exists());
    assert_eq!(env.engine().containers[&env.config.container]["Id"], CONTAINER_ID);
    env.with(|e| e.containers.get_mut(&env.config.container).unwrap()["ExecIDs"] = json!(null));
    assert_eq!(env.roll_to(&release()).unwrap(), Rolled::Recreated);
    assert!(!env.dir.join("job.json").exists());

    // A stopped seat is the recovery's, not the roll's: it is started in
    // place, and a later pass rolls it once it runs.
    let env = setup();
    env.seed_volume();
    env.seed_container_on(CONTAINER_ID, false, LEGACY_LATEST);
    assert_eq!(env.roll_to(&release()).unwrap(), Rolled::Unchanged);
    assert_eq!(env.mutations(), Vec::<String>::new());
}

#[test]
#[serial]
fn a_roll_that_fails_after_the_pull_leaves_the_previous_container_intact() {
    // The new image cannot provision the profile's controls.
    let env = setup();
    env.seed_volume();
    env.seed_container_on(CONTAINER_ID, true, LEGACY_LATEST);
    env.with(|e| e.provision_fails = true);
    let error = env.roll_to(&release()).unwrap_err();
    assert!(message(&error).contains("Docker run failed"), "{error:#}");
    assert!(
        env.engine()
            .calls
            .iter()
            .any(|c| c[0] == "pull" && c[1] == release()),
        "the image was obtained first"
    );
    // The previous container is exactly as it was, and usable.
    let state = env.engine().containers[&env.config.container].clone();
    assert_eq!(state["Id"], CONTAINER_ID);
    assert_eq!(state["Config"]["Image"], LEGACY_LATEST);
    assert_eq!(state["State"]["Running"], true);
    assert!(status(env.workspace.path(), "alice").unwrap().running);
    assert!(env.recover(None).unwrap().running);
    assert_eq!(env.engine().containers[&env.config.container]["Id"], CONTAINER_ID);

    // An operator hold appearing at the mutation boundary: the same.
    let env = setup();
    env.seed_volume();
    env.seed_container_on(CONTAINER_ID, true, LEGACY_LATEST);
    let error =
        roll(env.workspace.path(), "alice", &release(), &|| Err(OperatorHeld.into())).unwrap_err();
    assert!(error.downcast_ref::<OperatorHeld>().is_some(), "{error:#}");
    assert_eq!(env.mutations(), Vec::<String>::new());
    assert_eq!(env.engine().containers[&env.config.container]["Id"], CONTAINER_ID);
    // The hold written by `stop` is honoured whatever the caller probes.
    session_hold::write_hold(&env.config.profile, session_hold::now_unix_ms()).unwrap();
    let error = env.roll_to(&release()).unwrap_err();
    assert!(error.downcast_ref::<OperatorHeld>().is_some(), "{error:#}");
    assert_eq!(env.mutations(), Vec::<String>::new());

    // The seat got busy between the roll's two looks at it: deferred, intact.
    let env = setup();
    env.seed_volume();
    env.seed_container_on(CONTAINER_ID, true, LEGACY_LATEST);
    env.with(|e| e.busy_after_pull = true);
    let error = env.roll_to(&release()).unwrap_err();
    assert!(error.downcast_ref::<AccountBusy>().is_some(), "{error:#}");
    assert!(env.mutations().is_empty());
    assert_eq!(env.engine().containers[&env.config.container]["Id"], CONTAINER_ID);
    assert_eq!(env.engine().containers[&env.config.container]["State"]["Running"], true);
}

#[test]
#[serial]
fn an_unobtainable_release_image_is_reported_and_nothing_is_touched() {
    let env = setup();
    env.seed_volume();
    env.seed_container_on(CONTAINER_ID, true, LEGACY_LATEST);
    env.with(|e| e.pull_fails = true);
    let error = env.roll_to(&release()).unwrap_err();
    assert!(error.downcast_ref::<ImageUnavailable>().is_some(), "{error:#}");
    assert_eq!(env.mutations(), Vec::<String>::new());
    assert_eq!(env.engine().containers[&env.config.container]["Id"], CONTAINER_ID);
    assert_eq!(env.engine().containers[&env.config.container]["State"]["Running"], true);
}

#[test]
#[serial]
fn an_override_seat_and_an_image_outside_the_stock_repositories_are_kept() {
    // A recorded override (#14451): the fix for its skew is a rebuilt image.
    let env = setup();
    env.seed_volume();
    env.with(|e| e.images.push(DERIVED.into()));
    let mut config = env.config.clone();
    config.session_image = Some(DERIVED.into());
    save(&env.dir.join("workspace.json"), &config).unwrap();
    env.seed_container_on(CONTAINER_ID, true, DERIVED);
    assert_eq!(env.roll_to(&release()).unwrap(), Rolled::Kept);
    assert_eq!(env.mutations(), Vec::<String>::new());

    // An image outside the stock repositories.
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    assert_eq!(env.roll_to(&release()).unwrap(), Rolled::Kept);
    assert_eq!(env.mutations(), Vec::<String>::new());
    assert_eq!(env.engine().containers[&env.config.container]["Config"]["Image"], IMAGE);
    assert!(!env.engine().calls.iter().any(|c| c[0] == "pull"));
}

#[test]
#[serial]
fn a_failed_replacement_restores_the_original_running_seat_before_returning() {
    use ReplacementFailure::{Control, Create, RemoveOriginal, Start};
    for (failure, expected) in [
        (Create, "Docker run failed"),
        (Start, "Docker run failed"),
        (Control, "replacement control probe failed"),
        (RemoveOriginal, "Docker rm failed"),
    ] {
        let env = setup();
        env.seed_volume();
        env.seed_container_on(CONTAINER_ID, true, LEGACY_LATEST);
        let record = std::fs::read(env.dir.join("workspace.json")).unwrap();
        env.with(|e| e.replacement_failure = Some(failure));
        let err = env.roll_to(&release()).unwrap_err();
        assert!(message(&err).contains(expected), "{failure:?}: {err:#}");
        assert!(!message(&err).contains("rollback failed"), "{failure:?}: {err:#}");
        assert!(
            env.engine().calls.iter().any(|args| args.ends_with(&[
                ORIGINAL_IMAGE_ID.to_owned(),
                "private-workspace".into(),
                "provision-controls".into()
            ])),
            "restore controls from the exact original image"
        );
        // No separate recover or retry. The canonical name resolves to the same usable seat.
        assert_eq!(env.engine().containers.len(), 1, "{failure:?}");
        let seat = status(env.workspace.path(), "alice").unwrap();
        assert_eq!(seat.container_id.as_deref(), Some(CONTAINER_ID));
        assert_eq!(seat.image.as_deref(), Some(LEGACY_LATEST));
        assert!(seat.running);
        docker::setup(&env.config).unwrap();
        docker::control(&env.config, CONTAINER_ID).unwrap();
        assert_eq!(std::fs::read(env.dir.join("workspace.json")).unwrap(), record);
        assert!(env.config.profile.join("auth.json").is_file());
    }
}

/// The private-clone seat is the session container live on fleet hosts, and it
/// lives for days: it is created with the same `--memory`/`--memory-swap` pair
/// as every other session container (#16274), from the one containment rule.
#[test]
#[serial]
fn the_private_clone_seat_is_created_with_the_session_memory_cap() {
    let env = setup();
    env.seed_volume();
    docker::create(&env.config, IMAGE).unwrap();
    let run = env
        .engine()
        .calls
        .iter()
        .find(|c| c[0] == "run" && !c.contains(&"--rm".to_owned()))
        .cloned()
        .unwrap();
    let expected = super::super::session_lifecycle::session_memory_limit(&env.config.profile)
        .expect("a session is always capped");
    let at = run
        .iter()
        .position(|a| a == "--memory")
        .expect("the seat carries a memory cap");
    assert_eq!(run[at + 1], expected);
    assert_eq!(run[at + 2], "--memory-swap", "swap pinned to the cap: {run:?}");
    assert_eq!(run[at + 3], expected);
    let image_at = run.iter().position(|a| a == IMAGE).unwrap();
    assert!(at < image_at, "the cap precedes the image: {run:?}");
}

#[test]
#[serial]
fn a_roll_can_only_share_mounts_with_its_exact_stopped_original() {
    let env = setup();
    env.seed_volume();
    env.seed_container_on(CONTAINER_ID, true, LEGACY_LATEST);
    docker::command(&["rename", CONTAINER_ID, "old"]).unwrap();
    let create = |retained| docker::create_replacing(&env.config, &release(), retained);
    assert!(create(Some(CONTAINER_ID)).is_err(), "original is running");
    docker::command(&["stop", CONTAINER_ID]).unwrap();
    assert!(create(None).is_err(), "ordinary create still refuses a stopped peer");
    assert!(create(Some(OTHER_ID)).is_err(), "a different stopped peer");
    assert_eq!(env.engine().containers.len(), 1);
    create(Some(CONTAINER_ID)).unwrap();
}

/// Leave the seat as a roll that died after renaming its stopped original
/// (`replacement: false`), or after its replacement started (`true`).
fn interrupt_roll(env: &Env, replacement: bool) -> String {
    let backup = format!("{}-previous-{CONTAINER_ID}", env.config.container);
    docker::command(&["stop", CONTAINER_ID]).unwrap();
    docker::command(&["rename", CONTAINER_ID, &backup]).unwrap();
    if replacement {
        docker::provision_controls(&env.config, &release()).unwrap();
        docker::create_replacing(&env.config, &release(), Some(CONTAINER_ID)).unwrap();
    }
    backup
}

/// Exactly one container owns the volume and profile, and it is usable.
fn assert_sole_usable_owner(env: &Env) -> Value {
    let engine = env.engine();
    assert_eq!(engine.containers.len(), 1, "{:?}", engine.names());
    let state = engine.containers[&env.config.container].clone();
    assert_eq!(state["State"]["Running"], true);
    docker::validate_settings(&env.config, &state).unwrap();
    state
}

#[test]
#[serial]
#[serial(loom_config_env)]
fn a_changed_seat_secret_survives_interruption_on_both_sides_of_backup_removal() {
    use crate::env_test_support::EnvGuard;
    use crate::seat_env::{SecretBind, DIR_ENV};
    use std::os::unix::fs::PermissionsExt;
    use ReplacementFailure::*;

    if cfg!(target_os = "linux") && unsafe { libc::geteuid() } != 1000 {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().canonicalize().unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let source = dir.join("codex.key");
    std::fs::write(&source, "fixture").unwrap();
    std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o600)).unwrap();
    let _dir = EnvGuard::set(DIR_ENV, &dir);
    let bind = SecretBind {
        source,
        variable: "NEW_KEY_FILE".into(),
    };
    for failure in [
        CrashAfterCreate,
        CrashBeforeRemove,
        CrashAfterRemove,
        RemoveOriginal,
    ] {
        let mut env = setup();
        if failure != CrashAfterRemove {
            // A variable-only change leaves the exact same mount.
            env.config.seat_secret = Some(SecretBind {
                variable: "OLD_KEY_FILE".into(),
                ..bind.clone()
            });
            save(&env.dir.join("workspace.json"), &env.config).unwrap();
        }
        let defaults = env.workspace.path().join("defaults.json");
        let _tier = EnvGuard::set("LOOM_CONFIG_DEFAULTS_FILE", &defaults);
        std::fs::write(
            &defaults,
            json!({"accounts":{"session":{"seatEnv":{"secretFile":{
                "variable": bind.variable, "classes":{"codex": bind.source}
            }}}}})
            .to_string(),
        )
        .unwrap();
        env.seed_volume();
        env.seed_container_on(CONTAINER_ID, true, LEGACY_LATEST);
        env.with(|e| e.replacement_failure = Some(failure));
        if failure == RemoveOriginal {
            let error = env.roll_to(&release()).unwrap_err();
            assert!(message(&error).contains("Docker rm failed"), "{error:#}");
            assert_eq!(recorded(&env), env.config);
            assert_eq!(assert_sole_usable_owner(&env)["Id"], CONTAINER_ID);
            continue;
        }
        let lost =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| env.roll_to(&release())));
        assert!(lost.is_err());
        env.with(|e| e.replacement_failure = None);
        assert_eq!(env.engine().containers.len(), if failure == CrashAfterRemove { 1 } else { 2 });
        if failure == CrashAfterCreate {
            assert_eq!(recorded(&env), env.config);
        } else {
            assert_eq!(recorded(&env).seat_secret.as_ref(), Some(&bind));
        }
        // Defaults may have changed since the crash. Recover the actual
        // replacement and its planned settings, without consulting them.
        std::fs::write(&defaults, "{}").unwrap();
        assert!(env.recover(None).unwrap().running);
        env.config.seat_secret = Some(bind.clone());
        assert_eq!(recorded(&env), env.config);
        assert_ne!(assert_sole_usable_owner(&env)["Id"], CONTAINER_ID);
        assert!(status(env.workspace.path(), "alice").unwrap().running);
        assert!(operator_start(&env, None).unwrap().running);
        assert!(!stop(env.workspace.path(), "alice", true).unwrap().running);
    }
}

#[test]
#[serial]
fn a_missing_seat_variable_refuses_recovery_and_supervised_jobs() {
    use crate::seat_env::{SecretBind, DIR_ENV};
    use std::os::unix::fs::PermissionsExt;

    if cfg!(target_os = "linux") && unsafe { libc::geteuid() } != 1000 {
        return;
    }
    let mut env = setup();
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().canonicalize().unwrap();
    let _dir = crate::env_test_support::EnvGuard::set(DIR_ENV, &dir);
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let source = dir.join("codex.key");
    std::fs::write(&source, "fixture").unwrap();
    std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o600)).unwrap();
    env.config.seat_secret = Some(SecretBind {
        source,
        variable: "EXAMPLE_KEY_FILE".into(),
    });
    save(&env.dir.join("workspace.json"), &env.config).unwrap();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    env.with(|e| {
        e.containers.get_mut(&env.config.container).unwrap()["Config"]["Env"] =
            json!(["EXAMPLE_KEY_FILE=/missing"]);
    });
    let job = JobArgs {
        name: "alice".into(),
        kind: JobKind::Role,
        owner: "test".into(),
        issue: Some(42),
        branch: None,
        repository: None,
        command: vec!["true".into()],
    };
    for error in [
        env.recover(None).unwrap_err(),
        lifecycle::run_job_with(env.workspace.path(), job, |_| panic!("admitted drifted seat"))
            .unwrap_err(),
    ] {
        assert!(message(&error).contains("seat secret variable"), "{error:#}");
    }
    assert!(env.mutations().is_empty());
}

/// Leave the seat as a journaled roll onto the release image left it when its
/// process died at `failure`.
fn crash_roll(env: &Env, failure: ReplacementFailure) {
    env.seed_volume();
    env.seed_container_on(CONTAINER_ID, true, LEGACY_LATEST);
    env.with(|e| e.replacement_failure = Some(failure));
    let lost = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| env.roll_to(&release())));
    assert!(lost.is_err());
    env.with(|e| e.replacement_failure = None);
    assert_eq!(env.engine().containers.len(), 2);
}

/// Mark alice's seat as following the pin. A git fork in another test can
/// hold the lease a moment past its release (the transient `Env::recover`
/// retries for), which the mark reports as busy without changing anything.
fn mark_followed() {
    let mut attempt = 0;
    loop {
        let marked = follow_all().unwrap();
        if attempt < 20 && marked == vec![seat("alice", FollowOutcome::Busy)] {
            attempt += 1;
            std::thread::sleep(std::time::Duration::from_millis(5));
            continue;
        }
        assert_eq!(marked, vec![seat("alice", FollowOutcome::Marked)]);
        return;
    }
}

/// Marking a seat as following the pin rewrites its record under the lease
/// without looking for an interrupted roll. The record then equals neither
/// side of the roll's journal, and recovery must still finish the roll and
/// keep the mark.
#[test]
#[serial]
fn a_seat_marked_between_a_crash_and_its_recovery_still_recovers_and_keeps_the_mark() {
    use ReplacementFailure::*;
    for failure in [CrashAfterCreate, CrashBeforeRemove] {
        let mut env = setup();
        crash_roll(&env, failure);
        assert_eq!(recorded(&env).image_choice, None);
        mark_followed();
        assert!(env.recover(None).unwrap().running);
        env.config.image_choice = Some(ImageChoice::Pin);
        assert_eq!(recorded(&env), env.config);
        assert_ne!(assert_sole_usable_owner(&env)["Id"], CONTAINER_ID);
    }
    // The same when recovery undoes the roll: the replacement is gone.
    let mut env = setup();
    crash_roll(&env, CrashAfterCreate);
    env.with(|e| {
        e.containers.remove(&env.config.container);
        e.processes.remove(&env.config.container);
    });
    mark_followed();
    assert!(env.recover(None).unwrap().running);
    env.config.image_choice = Some(ImageChoice::Pin);
    assert_eq!(recorded(&env), env.config);
    assert_eq!(assert_sole_usable_owner(&env)["Id"], CONTAINER_ID);
}

/// An operator start that finds the session name free recomputes the record
/// before it creates a container. While an interrupted roll's original waits
/// under its backup name that record would match neither side of the roll,
/// so the start changes nothing but the hold and recovery still works.
#[test]
#[serial]
fn an_operator_start_leaves_the_record_to_an_interrupted_rolls_recovery() {
    let env = setup();
    crash_roll(&env, ReplacementFailure::CrashAfterCreate);
    env.with(|e| {
        e.containers.remove(&env.config.container);
        e.processes.remove(&env.config.container);
    });
    session_hold::write_hold(&env.config.profile, session_hold::now_unix_ms()).unwrap();
    let before = recorded(&env);
    let mutations = env.mutations();
    // An explicit image would otherwise be recorded as the operator's choice.
    let refused = || operator_start(&env, Some(&release())).unwrap_err();
    let mut error = refused();
    // The lease the crashed roll dropped can read as busy for a moment.
    for _ in 0..20 {
        if !message(&error).contains("busy") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
        error = refused();
    }
    assert!(message(&error).contains("interrupted image roll"), "{error:#}");
    assert_eq!(recorded(&env), before);
    assert_eq!(env.mutations(), mutations);
    assert!(!env.held(), "the start still lifts the hold, so the reconcile pass can recover");
    assert!(env.recover(None).unwrap().running);
    assert_eq!(recorded(&env), before);
    assert_eq!(assert_sole_usable_owner(&env)["Id"], CONTAINER_ID);
    assert!(operator_start(&env, None).unwrap().running);
}

#[test]
#[serial]
fn a_fresh_reconciler_restores_the_original_when_a_roll_died_before_its_replacement() {
    let env = setup();
    env.seed_volume();
    env.seed_container_on(CONTAINER_ID, true, LEGACY_LATEST);
    interrupt_roll(&env, false);
    assert!(env.engine().find(&env.config.container).is_none());
    // The reconcile pass reaches a stopped or missing seat through `recover`.
    assert!(env.recover(None).unwrap().running);
    let state = assert_sole_usable_owner(&env);
    assert_eq!(state["Id"], CONTAINER_ID, "the original, by its immutable identity");
    // And an unattended roll behaves the same from the same wreckage.
    let env = setup();
    env.seed_volume();
    env.seed_container_on(CONTAINER_ID, true, LEGACY_LATEST);
    interrupt_roll(&env, false);
    env.roll_to(&release()).unwrap();
    assert_sole_usable_owner(&env);
}

#[test]
#[serial]
fn a_fresh_reconciler_finishes_a_verified_replacement_and_removes_the_original() {
    let env = setup();
    env.seed_volume();
    env.seed_container_on(CONTAINER_ID, true, LEGACY_LATEST);
    interrupt_roll(&env, true);
    // The ownership check still refuses the stopped original as a peer.
    let named = env.engine().containers[&env.config.container].clone();
    assert!(docker::validate(&env.config, &named).is_err());
    assert_eq!(env.roll_to(&release()).unwrap(), Rolled::Unchanged);
    let state = assert_sole_usable_owner(&env);
    assert_ne!(state["Id"], CONTAINER_ID);
    assert_eq!(state["Config"]["Image"], release().as_str());
    assert!(env
        .engine()
        .find(&format!("{}-previous-{CONTAINER_ID}", env.config.container))
        .is_none());
}

#[test]
#[serial]
fn an_unverified_replacement_is_discarded_and_the_original_restored() {
    let env = setup();
    env.seed_volume();
    env.seed_container_on(CONTAINER_ID, true, LEGACY_LATEST);
    interrupt_roll(&env, true);
    env.with(|e| {
        let key = env.config.container.clone();
        e.containers.get_mut(&key).unwrap()["State"]["Running"] = json!(false);
    });
    env.recover(None).unwrap();
    let state = assert_sole_usable_owner(&env);
    assert_eq!(state["Id"], CONTAINER_ID);
}

#[test]
#[serial]
fn an_unrelated_occupant_of_the_session_name_keeps_the_ownership_refusal() {
    let env = setup();
    env.seed_volume();
    env.seed_container_on(CONTAINER_ID, true, LEGACY_LATEST);
    let backup = interrupt_roll(&env, false);
    env.seed_container_on(OTHER_ID, true, release().as_str());
    let before = env.mutations().len();
    assert!(env.roll_to(&release()).is_err());
    assert_eq!(env.mutations().len(), before, "nothing was touched");
    assert!(env.engine().find(&backup).is_some());
    assert_eq!(env.engine().containers[&env.config.container]["Id"], OTHER_ID);
}

/// The backup name is the reconcile pass's evidence of an interrupted roll
/// (#16053): exactly `<container>-previous-<64 hex>`, of this container only.
#[test]
fn a_backup_is_this_containers_original_under_a_64_hex_id() {
    let container = container_name("alice");
    assert_eq!(
        super::backup_id(&format!("{container}-previous-{CONTAINER_ID}"), &container),
        Some(CONTAINER_ID)
    );
    for name in [
        container.clone(),
        format!("{container}-previous-{}", CONTAINER_ID.replace('a', "g")),
        format!("{container}-previous-{CONTAINER_ID}-copy"),
        format!("{container}-previous-{}", &CONTAINER_ID[..63]),
        format!("{container}-other-{CONTAINER_ID}"),
        format!("{}-previous-{CONTAINER_ID}", container_name("bob")),
        format!("{}-previous-{CONTAINER_ID}", container_name("alice-extra")),
    ] {
        assert_eq!(super::backup_id(&name, &container), None, "{name}");
    }
}

#[test]
#[serial]
fn the_locked_roll_keeps_a_newer_stock_release() {
    let env = setup();
    env.seed_volume();
    let newer = format!("ghcr.io/2amlogic/loom-worker-session:0.20.43@sha256:{}", "a".repeat(64));
    env.seed_container_on(OTHER_ID, true, &newer);
    assert_eq!(
        env.roll_to("ghcr.io/2amlogic/loom-worker-session:0.20.42")
            .unwrap(),
        Rolled::Kept
    );
    assert!(env.mutations().is_empty());
    assert_eq!(env.engine().containers[&env.config.container]["Id"], OTHER_ID);
}

// ---------------------------------------------------------------------------
// Issue #17632: a seat follows the configured pin once it is recorded as doing so.
// ---------------------------------------------------------------------------

/// A seat whose record is `record`'s, running `image` in place of whatever
/// the fixture seeded.
fn seat_on(env: &Env, record: &Config, image: &str) {
    save(&env.dir.join("workspace.json"), record).unwrap();
    env.with(|e| e.containers.clear());
    env.seed_container_on(CONTAINER_ID, true, image);
}

#[test]
#[serial]
fn a_new_seat_records_how_its_image_was_chosen() {
    use crate::tokens_pool::session_image::bundle_probe_script;

    // Inherited from the configured pin: the seat follows it.
    let env = setup();
    env.seed_volume();
    configure(&env, Some(DERIVED), &[]);
    env.with(|e| e.probe_output = Some(intact_probe()));
    operator_start(&env, None).unwrap();
    let saved = recorded(&env);
    assert_eq!(saved.session_image.as_deref(), Some(DERIVED));
    assert_eq!(saved.image_choice, Some(ImageChoice::Pin));
    let shown = status(env.workspace.path(), "alice").unwrap();
    assert!(shown.follows_pin);
    assert_eq!(shown.expected_image.as_deref(), Some(DERIVED));
    assert_eq!(shown.image_difference(), None);

    // An explicit `--image` that equals the pin was chosen, not inherited.
    let env = setup();
    env.seed_volume();
    configure(&env, Some(DERIVED), &[]);
    env.with(|e| e.probe_output = Some(intact_probe()));
    operator_start(&env, Some(DERIVED)).unwrap();
    let saved = recorded(&env);
    assert_eq!(saved.image_choice, Some(ImageChoice::Explicit));
    assert_eq!(
        saved.session_image.as_deref(),
        Some(DERIVED),
        "still the recorded image a recovery re-verifies"
    );
    let shown = status(env.workspace.path(), "alice").unwrap();
    assert!(!shown.follows_pin);
    assert_eq!(shown.expected_image.as_deref(), Some(DERIVED));

    // An explicit `--image` of any other image.
    let env = setup();
    env.seed_volume();
    configure(&env, Some(DERIVED), &[]);
    operator_start(&env, Some(IMAGE)).unwrap();
    assert_eq!(recorded(&env).image_choice, Some(ImageChoice::Explicit));
    assert_eq!(recorded(&env).session_image, None);

    // No pin and no `--image`: a stock seat, as before the record existed.
    let env = setup();
    env.seed_volume();
    configure(&env, None, &[]);
    operator_start(&env, None).unwrap();
    assert_eq!(recorded(&env).image_choice, None);
    assert!(!status(env.workspace.path(), "alice").unwrap().follows_pin);
    let text = std::fs::read_to_string(env.dir.join("workspace.json")).unwrap();
    assert!(!text.contains("image_choice"), "{text}");

    // The record survives an interrupted first start. The creation fails
    // after the record is written, the pin changes while the seat is down,
    // and the unattended resume still knows the seat follows the pin: it is
    // created from the image its start chose, then rolled onto the new pin.
    let env = setup();
    std::fs::remove_file(env.dir.join("workspace.json")).unwrap();
    let mirrors = tempfile::tempdir().unwrap();
    let _root = MirrorRoot::set(mirrors.path());
    let (_refreshed, _mirror) = record_mirrors();
    configure(&env, Some(DERIVED), &[]);
    env.with(|e| {
        e.probe_output = Some(intact_probe());
        e.provision_fails = true;
    });
    assert!(batch(&env, &[NEW_REPO]).iter().all(Result::is_err));
    assert!(env.dir.join("first-start.json").exists());
    assert_eq!(recorded(&env).image_choice, Some(ImageChoice::Pin));
    assert_eq!(recorded(&env).session_image.as_deref(), Some(DERIVED));
    configure(&env, Some(OTHER_DERIVED), &[]);
    env.with(|e| e.provision_fails = false);
    let resumed = batch(&env, &[NEW_REPO]);
    assert!(matches!(resumed.as_slice(), [Ok(Converged::Registered)]), "{resumed:?}");
    assert_eq!(created_runs(&env)[0].image, DERIVED);
    let resumed = recorded(&env);
    assert_eq!(resumed.image_choice, Some(ImageChoice::Pin));
    assert_eq!(resumed.session_image.as_deref(), Some(DERIVED));
    assert_eq!(env.roll_to(OTHER_DERIVED).unwrap(), Rolled::Recreated);
    let calls = env.engine().calls.clone();
    let probe_at = calls
        .iter()
        .rposition(|c| c.last() == Some(&bundle_probe_script()))
        .unwrap();
    let stop_at = calls
        .iter()
        .position(|c| c[0] == "stop")
        .expect("the roll stopped the seat");
    assert!(probe_at < stop_at, "the pin is proven before the stop: {calls:?}");
    assert_eq!(recorded(&env).session_image.as_deref(), Some(OTHER_DERIVED));
}

/// An existing record without provenance keeps today's rules until it is
/// marked: its recorded pin is kept, a stock seat follows the release, and
/// neither is moved onto the configured pin.
#[test]
#[serial]
fn an_unmarked_record_keeps_todays_rules_whatever_the_pin_is() {
    // A recorded pin without provenance.
    let env = setup();
    env.seed_volume();
    env.with(|e| e.images.push(DERIVED.into()));
    let mut config = env.config.clone();
    config.session_image = Some(DERIVED.into());
    seat_on(&env, &config, DERIVED);
    configure(&env, Some(OTHER_DERIVED), &[]);
    let shown = status(env.workspace.path(), "alice").unwrap();
    assert!(!shown.follows_pin);
    assert_eq!(shown.expected_image.as_deref(), Some(DERIVED));
    assert_eq!(shown.image_difference(), None);
    assert_eq!(env.roll_to(OTHER_DERIVED).unwrap(), Rolled::Kept);
    assert_eq!(env.roll_to(&release()).unwrap(), Rolled::Kept);
    assert_eq!(env.mutations(), Vec::<String>::new());
    assert_eq!(recorded(&env), config);

    // A legacy stock seat.
    let env = setup();
    env.seed_volume();
    env.seed_container_on(CONTAINER_ID, true, LEGACY_LATEST);
    configure(&env, Some(OTHER_DERIVED), &[]);
    let shown = status(env.workspace.path(), "alice").unwrap();
    assert!(!shown.follows_pin);
    assert_eq!(shown.expected_image.as_deref(), Some(release().as_str()));
    assert_eq!(env.roll_to(&release()).unwrap(), Rolled::Recreated);
    assert_eq!(recorded(&env).image_choice, None);
}

/// An unreadable `accounts.session` block changes nothing: a following seat
/// keeps its recorded image as the one expected of it, and no pin replaces it.
#[test]
#[serial]
fn an_unreadable_session_config_changes_nothing() {
    let env = setup();
    env.seed_volume();
    env.with(|e| e.images.push(DERIVED.into()));
    let mut config = env.config.clone();
    config.session_image = Some(DERIVED.into());
    config.image_choice = Some(ImageChoice::Pin);
    seat_on(&env, &config, DERIVED);
    let dir = env.workspace.path().join(".loom");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.json"),
        r#"{"accounts":{"session":{"image":"ghcr.io/example/derived:latest"}}}"#,
    )
    .unwrap();
    let shown = status(env.workspace.path(), "alice").unwrap();
    assert!(shown.follows_pin);
    assert_eq!(shown.expected_image.as_deref(), Some(DERIVED));
    assert_eq!(shown.image_difference(), None);
    assert_eq!(env.roll_to(OTHER_DERIVED).unwrap(), Rolled::Kept);
    assert_eq!(env.mutations(), Vec::<String>::new());
    assert_eq!(recorded(&env), config);
}

#[test]
#[serial]
fn a_following_seat_moves_from_one_digest_of_the_pin_to_the_next_and_keeps_everything() {
    use crate::tokens_pool::session_image::bundle_probe_script;
    let env = setup();
    env.seed_volume();
    env.with(|e| {
        e.images.push(DERIVED.into());
        e.probe_output = Some(intact_probe());
    });
    let mut config = env.config.clone();
    config.session_image = Some(DERIVED.into());
    config.image_choice = Some(ImageChoice::Pin);
    seat_on(&env, &config, DERIVED);
    configure(&env, Some(OTHER_DERIVED), &[]);
    let profile = env.config.profile.clone();
    let before = (
        std::fs::read_to_string(profile.join("auth.json")).unwrap(),
        env.engine().volumes.clone(),
    );
    // A/B before the roll.
    let shown = status(env.workspace.path(), "alice").unwrap();
    assert!(shown.follows_pin);
    assert_eq!(shown.image.as_deref(), Some(DERIVED));
    assert_eq!(shown.expected_image.as_deref(), Some(OTHER_DERIVED));
    assert_eq!(shown.image_difference(), Some((DERIVED, OTHER_DERIVED)));

    assert_eq!(env.roll_to(OTHER_DERIVED).unwrap(), Rolled::Recreated);
    let calls = env.engine().calls.clone();
    let first = |wanted: &str| {
        calls
            .iter()
            .position(|call| call.first().is_some_and(|arg| arg == wanted))
            .unwrap_or_else(|| panic!("no `{wanted}` call in {calls:?}"))
    };
    let probe_at = calls
        .iter()
        .position(|c| c.last() == Some(&bundle_probe_script()))
        .unwrap();
    // Pulled, then its sealed bundle proven, and only then is A stopped.
    assert!(first("pull") < probe_at, "{calls:?}");
    assert!(probe_at < first("stop"), "{calls:?}");
    assert!(first("stop") < first("rename") && first("rename") < first("rm"), "{calls:?}");
    assert_eq!(
        env.mutations(),
        [
            format!("run --rm {}", bundle_probe_script()),
            format!("stop {CONTAINER_ID}"),
            format!("rename {CONTAINER_ID} {}-previous-{CONTAINER_ID}", env.config.container),
            "run --rm provision-controls".into(),
            format!("run {OTHER_DERIVED}"),
            "exec setup".into(),
            "exec control".into(),
            format!("rm {CONTAINER_ID}"),
        ]
    );
    // The account volume, the credentials, the clones (no `prepare` ran) and
    // everything else the seat is are exactly as they were.
    assert_eq!(
        (
            std::fs::read_to_string(profile.join("auth.json")).unwrap(),
            env.engine().volumes.clone(),
        ),
        before
    );
    assert!(calls.iter().all(|c| !c.iter().any(|a| a == "prepare")));
    let saved = recorded(&env);
    assert_eq!(saved.image_choice, Some(ImageChoice::Pin));
    assert_eq!(saved.session_image.as_deref(), Some(OTHER_DERIVED));
    let mut apart = saved.clone();
    apart.session_image = Some(DERIVED.into());
    assert_eq!(apart, config, "nothing but the recorded image changed");
    // B/B after the roll, and the next pass has nothing to do.
    let shown = status(env.workspace.path(), "alice").unwrap();
    assert!(shown.follows_pin);
    assert_eq!(shown.image.as_deref(), Some(OTHER_DERIVED));
    assert_eq!(shown.expected_image.as_deref(), Some(OTHER_DERIVED));
    assert_eq!(shown.image_difference(), None);
    let done = env.mutations().len();
    assert_eq!(env.roll_to(OTHER_DERIVED).unwrap(), Rolled::Unchanged);
    assert_eq!(env.mutations().len(), done);
    // A later loss of the container recovers the seat on B, bundle and all.
    env.with(|e| {
        e.containers.clear();
        e.processes.clear();
    });
    assert!(env.recover(None).unwrap().running);
    assert_eq!(created_runs(&env).last().unwrap().image, OTHER_DERIVED);
    assert_eq!(probes(&env), 2, "proven once for the roll, once for the recovery");
    // A seat that follows the pin follows the next one too.
    let third = "ghcr.io/example/derived@sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    configure(&env, Some(third), &[]);
    assert_eq!(env.roll_to(third).unwrap(), Rolled::Recreated);
    assert_eq!(recorded(&env).session_image.as_deref(), Some(third));
}

#[test]
#[serial]
fn a_following_seat_that_is_busy_is_deferred_and_never_interrupted() {
    // Another holder of the exclusive account lease.
    let env = setup();
    env.seed_volume();
    let mut config = env.config.clone();
    config.session_image = Some(DERIVED.into());
    config.image_choice = Some(ImageChoice::Pin);
    seat_on(&env, &config, DERIVED);
    configure(&env, Some(OTHER_DERIVED), &[]);
    let holder = lease::Lease::acquire(&env.dir).unwrap();
    let error = env.roll_to(OTHER_DERIVED).unwrap_err();
    assert!(error.downcast_ref::<AccountBusy>().is_some(), "{error:#}");
    drop(holder);

    // A worker is alive inside the seat.
    env.with(|e| e.busy(&env.config.container));
    let error = env.roll_to(OTHER_DERIVED).unwrap_err();
    assert!(error.downcast_ref::<AccountBusy>().is_some(), "{error:#}");
    assert_eq!(env.mutations(), Vec::<String>::new(), "{:?}", env.engine().calls);
    assert!(!env.engine().calls.iter().any(|c| c[0] == "pull"));
    let state = env.engine().containers[&env.config.container].clone();
    assert_eq!(state["Id"], CONTAINER_ID);
    assert_eq!(state["Config"]["Image"], DERIVED);
    assert_eq!(state["State"]["Running"], true);
    assert_eq!(recorded(&env), config);
    // Idle at last: rolled.
    env.with(|e| e.idle(&env.config.container));
    env.with(|e| e.probe_output = Some(intact_probe()));
    assert_eq!(env.roll_to(OTHER_DERIVED).unwrap(), Rolled::Recreated);
}

#[test]
#[serial]
fn a_pin_that_cannot_be_pulled_or_proven_leaves_the_seat_on_its_image() {
    // The pull fails: nothing to move onto, retried on a backoff.
    let env = setup();
    env.seed_volume();
    env.with(|e| {
        e.images.push(DERIVED.into());
        e.pull_fails = true;
        e.probe_output = Some(intact_probe());
    });
    let mut config = env.config.clone();
    config.session_image = Some(DERIVED.into());
    config.image_choice = Some(ImageChoice::Pin);
    seat_on(&env, &config, DERIVED);
    configure(&env, Some(OTHER_DERIVED), &[]);
    let error = env.roll_to(OTHER_DERIVED).unwrap_err();
    assert!(error.downcast_ref::<ImageUnavailable>().is_some(), "{error:#}");
    assert_eq!(env.mutations(), Vec::<String>::new());
    assert_eq!(recorded(&env), config);
    assert_eq!(env.engine().containers[&env.config.container]["State"]["Running"], true);

    // Pulled, but its sealed control bundle does not match this daemon: the
    // seat is left running and its record untouched, before any stop.
    let env = setup();
    env.seed_volume();
    env.with(|e| {
        e.images.push(DERIVED.into());
        e.probe_output = None;
    });
    let mut config = env.config.clone();
    config.session_image = Some(DERIVED.into());
    config.image_choice = Some(ImageChoice::Pin);
    seat_on(&env, &config, DERIVED);
    configure(&env, Some(OTHER_DERIVED), &[]);
    let error = env.roll_to(OTHER_DERIVED).unwrap_err();
    assert!(error.downcast_ref::<TargetRefused>().is_some(), "{error:#}");
    assert!(message(&error).contains("override image"), "{error:#}");
    // The throwaway probe is the only container the engine was asked to run:
    // the seat itself was neither stopped nor replaced.
    assert!(
        env.mutations()
            .iter()
            .all(|call| call.starts_with("run --rm ")),
        "{:?}",
        env.engine().calls
    );
    assert!(
        env.engine()
            .calls
            .iter()
            .any(|c| c[0] == "pull" && c[1] == OTHER_DERIVED),
        "the image was obtained before it was proven"
    );
    assert_eq!(probes(&env), 1);
    let state = env.engine().containers[&env.config.container].clone();
    assert_eq!(state["Id"], CONTAINER_ID);
    assert_eq!(state["Config"]["Image"], DERIVED);
    assert_eq!(state["State"]["Running"], true);
    assert_eq!(recorded(&env), config);
    assert!(status(env.workspace.path(), "alice").unwrap().running);
    // Rebuilt on the right base: the same pair now moves.
    env.with(|e| e.probe_output = Some(intact_probe()));
    assert_eq!(env.roll_to(OTHER_DERIVED).unwrap(), Rolled::Recreated);
}

#[test]
#[serial]
fn a_failed_replacement_restores_the_seat_and_its_record() {
    use ReplacementFailure::{Control, Create, RemoveOriginal, Start};
    let third = "ghcr.io/example/derived@sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    for (failure, expected) in [
        (Create, "Docker run failed"),
        (Start, "Docker run failed"),
        (Control, "replacement control probe failed"),
        (RemoveOriginal, "Docker rm failed"),
    ] {
        let env = setup();
        env.seed_volume();
        env.with(|e| {
            e.images.push(DERIVED.into());
            e.probe_output = Some(intact_probe());
            e.replacement_failure = Some(failure);
        });
        let mut config = env.config.clone();
        config.session_image = Some(DERIVED.into());
        config.image_choice = Some(ImageChoice::Pin);
        seat_on(&env, &config, DERIVED);
        configure(&env, Some(third), &[]);
        let error = env.roll_to(third).unwrap_err();
        assert!(message(&error).contains(expected), "{failure:?}: {error:#}");
        assert!(!message(&error).contains("rollback failed"), "{failure:?}: {error:#}");
        assert!(error.is::<RollAttempted>(), "{failure:?}: {error:#}");
        // A is back under the session name, running, and its record is A's.
        let shown = status(env.workspace.path(), "alice").unwrap();
        assert_eq!(shown.container_id.as_deref(), Some(CONTAINER_ID));
        assert_eq!(shown.image.as_deref(), Some(DERIVED));
        assert!(shown.running);
        assert!(shown.follows_pin);
        assert_eq!(shown.expected_image.as_deref(), Some(third));
        assert_eq!(env.engine().containers.len(), 1, "{failure:?}");
        assert_eq!(recorded(&env), config);
        docker::setup(&env.config).unwrap();
        docker::control(&env.config, CONTAINER_ID).unwrap();
    }
}

#[test]
#[serial]
fn a_seat_recorded_as_explicitly_chosen_is_kept_while_a_pin_is_configured() {
    let env = setup();
    env.seed_volume();
    let mut config = env.config.clone();
    config.image_choice = Some(ImageChoice::Explicit);
    seat_on(&env, &config, IMAGE);
    configure(&env, Some(DERIVED), &[]);
    let shown = status(env.workspace.path(), "alice").unwrap();
    assert!(!shown.follows_pin);
    assert_eq!(shown.expected_image.as_deref(), Some(IMAGE));
    assert_eq!(shown.image_difference(), None);
    assert_eq!(env.roll_to(DERIVED).unwrap(), Rolled::Kept);
    assert_eq!(env.roll_to(&release()).unwrap(), Rolled::Kept);
    assert_eq!(env.mutations(), Vec::<String>::new());
    assert_eq!(env.engine().containers[&env.config.container]["Config"]["Image"], IMAGE);
    // Nor does the mark convert it.
    assert_eq!(
        follow_all().unwrap(),
        vec![SeatFollow {
            account: "alice".into(),
            outcome: FollowOutcome::Explicit,
            error: None,
        }]
    );
    assert_eq!(recorded(&env), config);
}

/// A second private seat on this host: account `name`, its state directory
/// and a stock record of its own.
fn add_seat(env: &Env, name: &str) -> PathBuf {
    let service = AccountLifecycle::new(env.workspace.path(), ProcessCodexRunner).unwrap();
    let source_dir = tempfile::tempdir().unwrap();
    let source = source_dir.path().join("auth.json");
    std::fs::write(&source, "fake-secret").unwrap();
    service.import_with_email(name, &source, None).unwrap();
    let account = account_inventory(env.workspace.path(), AccountProvider::Codex)
        .unwrap()
        .into_iter()
        .find(|a| a.id.name == name)
        .unwrap();
    let profile = account.credential_reference.canonicalize().unwrap();
    let config = Config {
        account: name.into(),
        container: container_name(name),
        profile: profile.clone(),
        volume: format!("loom-codex-workspace-{name}"),
        ..env.config.clone()
    };
    let dir = profile
        .parent()
        .unwrap()
        .join(".private-sessions")
        .join(profile.file_name().unwrap());
    std::fs::create_dir_all(&dir).unwrap();
    save(&dir.join("workspace.json"), &config).unwrap();
    dir
}

fn seat(account: &str, outcome: FollowOutcome) -> SeatFollow {
    SeatFollow {
        account: account.into(),
        outcome,
        error: None,
    }
}

#[test]
#[serial]
fn follow_pin_marks_every_unmarked_seat_on_the_host_once_and_touches_no_container() {
    let env = setup();
    let mut alice = env.config.clone();
    alice.session_image = Some(DERIVED.into());
    save(&env.dir.join("workspace.json"), &alice).unwrap();

    let bob = add_seat(&env, "bob");
    let mut record_bob = load(&bob).unwrap();
    record_bob.image_choice = Some(ImageChoice::Explicit);
    save(&bob.join("workspace.json"), &record_bob).unwrap();

    let carol = add_seat(&env, "carol");
    let mut record_carol = load(&carol).unwrap();
    record_carol.image_choice = Some(ImageChoice::Pin);
    save(&carol.join("workspace.json"), &record_carol).unwrap();

    // Not a seat: no record beside the profile.
    std::fs::create_dir_all(env.dir.parent().unwrap().join("dave")).unwrap();
    // A link is never followed.
    std::os::unix::fs::symlink(&env.dir, env.dir.parent().unwrap().join("erin")).unwrap();

    assert_eq!(
        follow_all().unwrap(),
        vec![
            seat("alice", FollowOutcome::Marked),
            seat("bob", FollowOutcome::Explicit),
            seat("carol", FollowOutcome::AlreadyFollowed),
        ]
    );
    // Only the provenance changed, no container was asked anything, and a
    // second run finds nothing to do.
    alice.image_choice = Some(ImageChoice::Pin);
    assert_eq!(load(&env.dir).unwrap(), alice);
    assert_eq!(load(&bob).unwrap(), record_bob);
    assert_eq!(load(&carol).unwrap(), record_carol);
    assert!(env.engine().calls.is_empty(), "{:?}", env.engine().calls);
    assert!(env.engine().containers.is_empty());
    assert_eq!(
        follow_all().unwrap(),
        vec![
            seat("alice", FollowOutcome::AlreadyFollowed),
            seat("bob", FollowOutcome::Explicit),
            seat("carol", FollowOutcome::AlreadyFollowed),
        ]
    );
    assert_eq!(load(&env.dir).unwrap(), alice);
}

/// The mark and a concurrent change to the same record lose neither: a
/// writer that holds the account lease is reported busy and left alone, and
/// the next run marks the record that writer left behind.
#[test]
#[serial]
fn a_concurrent_write_to_the_record_loses_neither_the_mark_nor_its_own_change() {
    let env = setup();
    let mut alice = env.config.clone();
    alice.session_image = Some(DERIVED.into());
    save(&env.dir.join("workspace.json"), &alice).unwrap();
    let busy = add_seat(&env, "bob");
    let holder = lease::Lease::acquire(&busy).unwrap();
    assert_eq!(
        follow_all().unwrap(),
        vec![
            seat("alice", FollowOutcome::Marked),
            seat("bob", FollowOutcome::Busy),
        ]
    );
    assert_eq!(load(&busy).unwrap().image_choice, None, "a busy seat is not written");
    drop(holder);

    // Another writer holds alice's lease across the command's attempt, then
    // changes the record its own way.
    let mut alice = env.config.clone();
    alice.image_choice = None;
    save(&env.dir.join("workspace.json"), &alice).unwrap();
    let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let dir = env.dir.clone();
    let writer = std::thread::spawn(move || {
        let lease = lease::Lease::acquire(&dir).unwrap();
        held_tx.send(()).unwrap();
        go_rx.recv().unwrap();
        let mut config = load(&dir).unwrap();
        config.repositories.push(Registered {
            repository: NEW_REPO.into(),
            base: "main".into(),
            slug: identify(NEW_REPO).unwrap().slug,
        });
        save(&dir.join("workspace.json"), &config).unwrap();
        drop(lease);
    });
    held_rx.recv().unwrap();
    assert_eq!(
        follow_all().unwrap(),
        vec![
            seat("alice", FollowOutcome::Busy),
            seat("bob", FollowOutcome::Marked),
        ]
    );
    assert_eq!(load(&env.dir).unwrap(), alice, "nothing was written under the lease");
    go_tx.send(()).unwrap();
    writer.join().unwrap();
    let written = load(&env.dir).unwrap();
    assert_eq!(written.repositories.len(), 1, "the writer's own change stands");
    assert_eq!(written.image_choice, None);
    // The next run marks exactly what the writer left behind.
    assert_eq!(
        follow_all().unwrap(),
        vec![
            seat("alice", FollowOutcome::Marked),
            seat("bob", FollowOutcome::AlreadyFollowed),
        ]
    );
    let marked = load(&env.dir).unwrap();
    assert_eq!(marked.image_choice, Some(ImageChoice::Pin));
    assert_eq!(marked.repositories, written.repositories);
    assert_eq!(marked.session_image, written.session_image);
    assert!(env.engine().calls.is_empty(), "{:?}", env.engine().calls);
}

#[test]
#[serial]
fn a_record_that_cannot_be_read_is_reported_and_left_alone() {
    let env = setup();
    let bob = add_seat(&env, "bob");
    std::fs::write(bob.join("workspace.json"), b"{not json").unwrap();
    // A record that belongs to another profile's directory is not this seat's.
    let carol = add_seat(&env, "carol");
    let mut moved = env.config.clone();
    moved.account = "carol".into();
    save(&carol.join("workspace.json"), &moved).unwrap();
    let seats = follow_all().unwrap();
    assert_eq!(seats.len(), 3, "{seats:?}");
    assert_eq!(seats[0], seat("alice", FollowOutcome::Marked));
    assert_eq!(seats[1].outcome, FollowOutcome::Unreadable);
    assert!(
        seats[1]
            .error
            .as_deref()
            .is_some_and(|e| e.contains("invalid private workspace identity")),
        "{seats:?}"
    );
    assert_eq!(seats[2].outcome, FollowOutcome::Unreadable);
    assert!(
        seats[2]
            .error
            .as_deref()
            .is_some_and(|e| e.contains("not this directory")),
        "{seats:?}"
    );
    assert_eq!(std::fs::read(bob.join("workspace.json")).unwrap(), b"{not json");
    assert_eq!(load(&carol).unwrap(), moved);
    // Nothing else on the host has a seat.
    let _ = env;
}
/// Give a disposable workspace the same Codex provider manifest as a launch.
fn install_codex_dispatch_manifest(root: &Path) {
    let shipped = Path::new(env!("CARGO_MANIFEST_DIR")).join("../defaults/runtimes/codex.json");
    let dest = root.join(".loom/runtimes/codex.json");
    std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
    std::fs::copy(shipped, dest).unwrap();
}

#[test]
#[serial]
fn idle_refusal_uses_the_draw_snapshot_when_inventory_changes() {
    use crate::tokens_pool::health::{self, TerminalClassification};
    use crate::tokens_pool::session_lifecycle::liveness::test_support::set_selector_docker;

    // Crate-wide `LOOM_CODEX_HOME` lock (#15174): the clear-list below takes it
    // so it cannot race the `codex_home_env`-keyed tests that pin the variable.
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let _environment = crate::env_test_support::EnvGuard::clear(&[
        "CODEX_HOME",
        "LOOM_CODEX_HOME",
        "LOOM_CODEX_PROFILE",
        "LOOM_CODEX_NO_EXEC",
        "LOOM_SPAWN_NO_EXPORT",
    ]);
    let _probe = crate::env_test_support::EnvGuard::set("LOOM_CODEX_SESSION_PROBE", "0");
    let env = setup();
    let root = env.workspace.path();
    install_codex_dispatch_manifest(root);
    crate::test_git_helpers::run(root, &["init", "-q"]);
    crate::test_git_helpers::run(root, &["remote", "add", "origin", &env.config.repository]);
    super::super::session_lifecycle::mark_session_managed(
        &env.config.profile,
        &env.config.container,
    )
    .unwrap();
    health::record_terminal(root, &env.account.id, TerminalClassification::TokenExpired, "fixture")
        .unwrap();

    let registry = crate::tokens_pool::paths::per_repo_accounts_file(root);
    let profile = env.dir.join("workspace.json");
    let mut unrelated = env.config.clone();
    unrelated.repository = "https://forge.example/unrelated/repo".into();
    let changed_profile = serde_json::to_vec(&unrelated).unwrap();
    for (file, changed) in [
        (registry.as_path(), b"invalid fixture registry".as_slice()),
        (profile.as_path(), changed_profile.as_slice()),
    ] {
        let original = std::fs::read(file).unwrap();
        let replacement = root.join("replacement-data");
        std::fs::write(&replacement, changed).unwrap();
        let fake_docker = root.join("selection-snapshot");
        // Liveness is observed only after the selector collected its
        // inventory and evaluated its repository predicate.
        crate::exec_test_support::write_executable(
            &fake_docker,
            format!(
                "#!/bin/sh\n[ \"$1\" = ps ] || exit 88\ncp '{}' '{}'\n",
                replacement.display(),
                file.display(),
            ),
        );
        let _liveness = set_selector_docker(fake_docker.to_str().unwrap(), false);

        let result = dispatch::Selection::prepare_idle(
            root,
            None,
            JobKind::Sweep,
            None,
            "fixture",
            "curator",
            dispatch::ForgeNeed::Writer,
            None,
            false,
        );
        assert_eq!(std::fs::read(file).unwrap(), changed, "snapshot must have run");
        let error = result.err().expect("the matching account is not healthy");
        assert!(error.is::<health::NoHealthyAccountError>(), "{error:#}");
        assert_eq!(error.to_string(), dispatch::NO_IDLE_SEAT);
        std::fs::write(file, original).unwrap();
    }
    assert!(env.engine().calls.is_empty(), "health filtering made no target calls");
}

#[test]
#[serial]
fn legacy_sweep_prepares_one_target_and_hands_its_selection_to_launch() {
    use crate::sweep_registry::{
        private_dispatch, DispatchModel, SweepRegistry, SweepRegistryConfig,
    };
    use crate::types::SweepKind;

    // Crate-wide `LOOM_CODEX_HOME` lock (#15174): the clear-list below takes it
    // so it cannot race the `codex_home_env`-keyed tests that pin the variable.
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let _environment = crate::env_test_support::EnvGuard::clear(&[
        "CODEX_HOME",
        "LOOM_CODEX_HOME",
        "LOOM_CODEX_PROFILE",
        "LOOM_CODEX_NO_EXEC",
        "LOOM_RUNTIME",
        "LOOM_RUNTIME_BUILDER",
        "LOOM_RUNTIME_SWEEP_LIFECYCLE",
        "LOOM_SPAWN_NO_EXPORT",
    ]);
    let _probe = crate::env_test_support::EnvGuard::set("LOOM_CODEX_SESSION_PROBE", "0");
    let _defaults = crate::env_test_support::EnvGuard::set("LOOM_CONFIG_DEFAULTS_FILE", "");
    // The write-scope fixture uses a synthetic GitHub origin and gh; do
    // not give private preparation a matching forge credential host.
    let _forge_host = crate::env_test_support::EnvGuard::set("GH_HOST", "fixture.invalid");
    let mut env = setup();
    let root = env.workspace.path();
    // #17963: preparation reads each issue's declaration; 17-20 are trusted
    // empty bodies, and any other call still fails.
    let forge = tempfile::tempdir().unwrap();
    let inner = forge.path().join("gh");
    // The registry also asks `repo view` which repository it is in.
    let answers = "case \"$2\" in */issues/1[789]|*/issues/20) echo '{\"body\":\"\",\
                   \"user\":{\"login\":\"loom-fleet-dispatch[bot]\",\"type\":\"Bot\"},\
                   \"author_association\":\"OWNER\"}';; *) exit 1;; esac";
    crate::exec_test_support::write_executable(
        &inner,
        format!(
            "#!/bin/sh\nif [ \"$1 $2\" = 'repo view' ]; then git -C '{}' remote get-url origin \
             | sed -e 's#^https://github.com/##' -e 's#\\.git$##'; exit; fi\n{answers}\n",
            root.display()
        ),
    );
    let scope = crate::write_scope_test_support::WritableRoot::register_with_gh(root, &inner);
    env.config.repository = format!("https://github.com/{}.git", scope.repo);
    save(&env.dir.join("workspace.json"), &env.config).unwrap();
    super::super::session_lifecycle::mark_session_managed(
        &env.config.profile,
        &env.config.container,
    )
    .unwrap();
    env.seed_container(CONTAINER_ID, true);
    env.seed_volume();
    install_codex_dispatch_manifest(root);
    let shipped = Path::new(env!("CARGO_MANIFEST_DIR")).join("../defaults");
    std::fs::copy(shipped.join("runtimes/claude.json"), root.join(".loom/runtimes/claude.json"))
        .unwrap();
    let (_tokens_dir, _tokens) = token_pool();
    let mut config = SweepRegistryConfig::new(root.to_owned());
    config.gh_bin = Some(scope.gh.clone());
    config.journal_path = Some(root.join("test-sweeps-journal.json"));
    let registry = SweepRegistry::shared(config);
    let roles = root.join(".loom/roles");
    std::fs::create_dir_all(&roles).unwrap();
    for runtime in ["codex", "claude"] {
        crate::exec_test_support::write_executable(
            &root.join(format!(".loom/scripts/spawn-{runtime}.sh")),
            "#!/bin/sh\nexit 0\n",
        );
    }
    let controls = tempfile::tempdir().unwrap();
    let trusted = super::containment_tests::profile(controls.path(), Some(&[]), &["fresh"]);
    for name in bundle::PROFILE_CONTROLS {
        std::fs::copy(trusted.join(name), env.config.profile.join(name)).unwrap();
    }

    for (issue, runtime, capabilities, contained, preference_walk) in [
        (17_u32, "codex", &[][..], false, true),
        (18, "codex", &["worktreeIsolation"][..], true, true),
        (19, "claude", &[][..], false, true),
        (20, "codex", &[][..], false, false),
    ] {
        let runtimes = if preference_walk {
            json!({"preference": [runtime]})
        } else {
            json!({"default": runtime})
        };
        save(&root.join(".loom/config.json"), &json!({"runtimes": runtimes})).unwrap();
        save(&roles.join("builder.json"), &json!({"runtimeRequirements": capabilities})).unwrap();
        env.with(|engine| engine.calls.clear());
        let launch = private_dispatch::prepare(
            &registry,
            &SweepKind::Issue(issue),
            None,
            DispatchModel::Request(Some("fixture-model")),
        )
        .unwrap()
        .unwrap();
        let admitted = launch.admission.admitted.as_ref().unwrap();
        assert_eq!(admitted.runtime, runtime);
        assert_eq!(admitted.preference.is_some(), preference_walk);
        if let Some(preference) = &admitted.preference {
            assert_eq!(preference.tap, runtime);
            assert_eq!(preference.tier, 0);
        }
        assert_eq!(admitted.execution.is_some(), contained);
        assert_eq!(launch.model.as_deref(), Some("fixture-model"));
        let prepare_count = env
            .engine()
            .calls
            .iter()
            .filter(|args| {
                args.first().is_some_and(|arg| arg == "exec")
                    && args
                        .windows(2)
                        .any(|pair| pair[0] == "private-workspace" && pair[1] == "prepare")
            })
            .count();
        if runtime == "codex" {
            assert_eq!(prepare_count, 1, "legacy sweep #{issue} prepares its target once");
            let selection = launch
                .selection
                .as_ref()
                .expect("the launch owns the prepared seat");
            assert_eq!(selection.name, "alice");
            let lease = selection
                .lease()
                .expect("the original lease reaches launch");
            assert_eq!(lease.dir, env.dir);
            let job = lease::read(&lease.dir).unwrap().unwrap();
            assert_eq!(job.container_id, CONTAINER_ID);
            assert_eq!(job.issue, Some(u64::from(issue)));
            assert!(matches!(job.kind, JobKind::Sweep));
            assert_eq!(job.base_revision, "a".repeat(40));
            assert!(lease::Lease::acquire(&env.dir)
                .err()
                .unwrap()
                .is::<AccountBusy>());
        } else {
            assert_eq!(prepare_count, 0, "non-Codex fallback performs no target work");
            assert!(launch.selection.is_none());
        }
    }
}

#[test]
#[serial]
fn idle_reservation_retries_a_busy_weekly_favorite_and_hands_off_the_next_lease() {
    use crate::env_test_support::EnvGuard;
    use crate::tokens_pool::{paths::SHARED_ACCOUNTS_ROOT_ENV, session_lifecycle};
    use std::ffi::OsStr;
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    let _fork = super::tests::fork_guard();
    let home = tempfile::tempdir().unwrap();
    // Crate-wide `LOOM_CODEX_HOME` lock (#15174): the clear-list below takes it
    // so it cannot race the `codex_home_env`-keyed tests that pin the variable.
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let _runtime_env = EnvGuard::clear(&[
        "CODEX_HOME",
        "LOOM_CODEX_HOME",
        "LOOM_CODEX_PROFILE",
        "LOOM_CODEX_NO_EXEC",
        "LOOM_CODEX_SESSION_EXEC",
        "LOOM_PRIVATE_LEASE_FD",
        "LOOM_SPAWN_NO_EXPORT",
        "GH_TOKEN",
        "GITHUB_TOKEN",
    ])
    .and_set("HOME", Some(home.path().as_os_str()))
    .and_set("GH_HOST", Some(OsStr::new("fixture.invalid")))
    .and_set(SHARED_ACCOUNTS_ROOT_ENV, Some(OsStr::new("")))
    .and_set("LOOM_CODEX_DEFAULT_HOME", Some(OsStr::new("")))
    .and_set("LOOM_CODEX_SESSION_PROBE", Some(OsStr::new("0")));
    let mut env = setup();
    let root = env.workspace.path().to_path_buf();
    let alice = env.config.clone();
    let alice_dir = env.dir.clone();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    session_lifecycle::mark_session_managed(&alice.profile, &alice.container).unwrap();

    let service = AccountLifecycle::new(&root, ProcessCodexRunner).unwrap();
    service
        .import_with_email("bob", &alice.profile.join("auth.json"), None)
        .unwrap();
    env.account = account_inventory(&root, AccountProvider::Codex)
        .unwrap()
        .into_iter()
        .find(|a| a.id.name == "bob")
        .unwrap();
    env.config.account = "bob".into();
    env.config.container = container_name("bob");
    env.config.volume = "loom-codex-workspace-bob".into();
    env.config.profile = env.account.credential_reference.canonicalize().unwrap();
    env.dir = state_dir(&env.config.profile).unwrap();
    std::fs::create_dir_all(&env.dir).unwrap();
    save(&env.dir.join("workspace.json"), &env.config).unwrap();
    session_lifecycle::mark_session_managed(&env.config.profile, &env.config.container).unwrap();
    for name in bundle::PROFILE_CONTROLS {
        std::fs::copy(alice.profile.join(name), env.config.profile.join(name)).unwrap();
    }
    env.seed_volume();
    env.seed_container(OTHER_ID, true);

    for (profile, weekly) in [(&alice.profile, 5), (&env.config.profile, 30)] {
        let sessions = profile.join("sessions");
        std::fs::create_dir(&sessions).unwrap();
        let line = json!({"rate_limits": {"secondary": {
            "used_percent": weekly, "window_minutes": 10_080, "resets_in_seconds": 400_000,
        }}});
        std::fs::write(sessions.join("rollout-fixture.jsonl"), format!("{line}\n")).unwrap();
    }
    crate::test_git_helpers::run(&root, &["init", "-q"]);
    crate::test_git_helpers::run(&root, &["remote", "add", "origin", &alice.repository]);
    let runtimes = root.join(".loom/runtimes");
    std::fs::create_dir_all(&runtimes).unwrap();
    save(&runtimes.join("codex.json"), &json!({"accountProvider": "codex"})).unwrap();

    let reserve = |issue, owner| {
        dispatch::Selection::prepare_idle(
            &root,
            None,
            JobKind::Sweep,
            Some(issue),
            owner,
            "curator",
            dispatch::ForgeNeed::Writer,
            None,
            false,
        )
        .unwrap()
        .unwrap()
    };
    // Advance the cursor past Alice with a real locked draw. The next draw
    // would still favor Alice on usage, independent of the cursor.
    let preferred = reserve(6, "unheld-control");
    assert_eq!(preferred.name, "alice");
    drop(preferred);
    let busy = super::tests::reacquire(&alice_dir);

    env.with(|e| e.profile = env.config.profile.clone());
    let next = reserve(7, "busy-favorite");
    assert_eq!(next.name, "bob");
    assert_eq!(next.lease().unwrap().dir, env.dir);
    let job = lease::read(&env.dir).unwrap().unwrap();
    assert_eq!(job.owner, "busy-favorite");
    assert_eq!(job.issue, Some(7));
    assert_eq!(job.container_id, OTHER_ID);
    assert_eq!(job.base_revision, "a".repeat(40));

    let mut command = Command::new("/bin/sh");
    command
        .env_clear()
        .arg("-c")
        .arg(concat!(
            "test -e \"/dev/fd/${LOOM_PRIVATE_LEASE_FD:?}\" || exit 3; ",
            "printf '%s\\n' \"$LOOM_ACCOUNT_NAME\"; read -r release || :",
        ))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    next.apply(&mut command);
    let mut child = command.spawn().unwrap();
    next.spawned();
    drop(next);
    let mut name = String::new();
    let read = BufReader::new(child.stdout.take().unwrap()).read_line(&mut name);
    let held_by_child = lease::Lease::acquire(&env.dir)
        .err()
        .is_some_and(|error| error.is::<lease::AccountBusy>());
    drop(child.stdin.take());
    let exit = child.wait().unwrap();
    assert!(read.is_ok() && exit.success());
    assert_eq!(name.trim_end(), "bob");
    assert!(held_by_child, "the child must retain Bob's lease");
    drop(super::tests::reacquire(&env.dir));
    drop(busy);
}

/// Give the fixture's disposable workspace what a role draw reads: a Git
/// origin, the shipped manifest for `role` plus both runtime manifests,
/// executable launcher stubs, and a first-attempt draw table weighted
/// `codex` 1000 : `claude` 1.
fn install_role_draw_fixture(env: &Env, role: &str) {
    use std::os::unix::fs::PermissionsExt;
    let root = env.workspace.path();
    crate::test_git_helpers::run(root, &["init", "-q"]);
    crate::test_git_helpers::run(root, &["remote", "add", "origin", &env.config.repository]);
    let shipped = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("defaults");
    let command = Path::new(".claude/commands/loom").join(format!("{role}.md"));
    std::fs::create_dir_all(root.join(command.parent().unwrap())).unwrap();
    std::fs::copy(shipped.join(&command), root.join(command)).unwrap();
    for file in [
        format!("roles/{role}.json"),
        "runtimes/codex.json".to_owned(),
        "runtimes/claude.json".to_owned(),
    ] {
        let dest = root.join(".loom").join(&file);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::copy(shipped.join(&file), dest).unwrap();
    }
    for runtime in ["codex", "claude"] {
        let dest = root.join(format!(".loom/scripts/spawn-{runtime}.sh"));
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(&dest, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(dest, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    save(
        &root.join(".loom/config.json"),
        &json!({"runtimes":{"roleDraw":{role:{"1":{"codex":1000,"claude":1}}}}}),
    )
    .unwrap();
}

/// Champion has no worktreeIsolation requirement. Its ordinary admission
/// reserves a Codex seat, including on the static (pinned runtime) path.
#[test]
#[serial]
#[serial(loom_shared_tokens_dir_env)]
fn a_broker_required_champion_reserves_only_host_seats() {
    use crate::env_test_support::EnvGuard;
    use crate::forge_merge_queue::status_route::BROKER_UNAVAILABLE_REASON;
    use crate::step_role::StepRole;
    use crate::sweep_registry::{SweepRegistry, SweepRegistryConfig};
    use crate::tokens_pool::codex_hooks::test_support::guard_ready_in_workspace;

    let _home = crate::tokens_pool::codex_home_env::lock();
    let _runtime = builder_runtime_env();
    let env = setup();
    let root = env.workspace.path();
    let _config = EnvGuard::clear(&["LOOM_RUNTIME_CHAMPION", "LOOM_MERGE_MODE"])
        .and_set("GH_HOST", Some("forge.example".as_ref()))
        .and_set("LOOM_CODEX_SESSION_PROBE", Some("0".as_ref()))
        .and_set("LOOM_CONFIG_DEFAULTS_FILE", Some(root.join("defaults.json").as_os_str()))
        .and_set(
            crate::workspace_registry::REGISTRY_PATH_ENV,
            Some(root.join("registry.json").as_os_str()),
        );
    install_role_draw_fixture(&env, "champion");
    super::super::session_lifecycle::mark_session_managed(
        &env.config.profile,
        &env.config.container,
    )
    .unwrap();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    let controls = tempfile::tempdir().unwrap();
    let recorded = super::containment_tests::profile(controls.path(), Some(&[]), &["fresh"]);
    for file in bundle::PROFILE_CONTROLS {
        std::fs::copy(recorded.join(file), env.config.profile.join(file)).unwrap();
    }
    let (tokens, _pool) = token_pool();
    let config = SweepRegistryConfig::new(root.to_owned());
    let role = StepRole::ChampionMerge;
    let launch_with = |mode: &str, order: &[&str], host_checkout: bool| {
        save(
            &root.join(".loom/config.json"),
            &json!({
                "champion": {"mergeMode": mode},
                "forge": {"mergeQueue": {"statusCommand": ["true"]}},
                "runtimes": {"rolePreference": {"champion": order}}
            }),
        )
        .unwrap();
        SweepRegistry::resolve_step_launch(
            &config,
            &crate::sweep_registry::step_spawn::StepSpawnRequest {
                host_checkout,
                ..crate::sweep_registry::step_spawn::StepSpawnRequest::new(7, role)
            },
            None,
        )
    };
    let launch = |mode: &str, order: &[&str]| launch_with(mode, order, false);
    // The same healthy private seat can serve this role in direct mode.
    let direct = launch("direct", &["codex"]).unwrap();
    assert!(direct.selection.unwrap().lease().is_some());
    let before = env.engine().calls.len();

    let fallback = launch("queue", &["codex", "claude"]).unwrap();
    assert_eq!(fallback.admission.admitted.unwrap().runtime, "claude");
    assert!(fallback.selection.is_none());

    // #16710: in the direct-mode repository whose ordinary merges that seat
    // just served, a protected merge goes to the host checkout.
    let protected = launch_with("direct", &["codex", "claude"], true).unwrap();
    assert_eq!(protected.admission.admitted.unwrap().runtime, "claude");
    assert!(protected.selection.is_none(), "no private seat is reserved");

    // An unlisted, unprovisioned static Claude default must not mask why
    // the only listed runtime was refused.
    std::fs::remove_file(tokens.path().join("fixture.token")).unwrap();
    let check_refused = || {
        let refusal = launch("queue", &["codex"])
            .err()
            .expect("only a private seat");
        assert_eq!(refusal.reason, BROKER_UNAVAILABLE_REASON, "{refusal}");
        assert!(!refusal.seat_unavailable);
        // #16710: with only a private seat left, the protected merge is
        // refused by its own name.
        let refusal = launch_with("direct", &["codex"], true)
            .err()
            .expect("only a private seat");
        assert_eq!(
            refusal.reason,
            crate::main_ci_watch::placement::HOST_CHECKOUT_REQUIRED_REASON,
            "{refusal}"
        );
        assert!(!refusal.seat_unavailable);
    };
    check_refused();
    {
        let _pin = EnvGuard::set("LOOM_RUNTIME_CHAMPION", "codex");
        let _profile = EnvGuard::set("LOOM_CODEX_HOME", &env.config.profile);
        check_refused();
    }
    {
        let _skip = EnvGuard::set("LOOM_SPAWN_NO_EXPORT", "1");
        check_refused();
    }

    // A mixed inventory can keep Codex and pin its actual shared profile.
    let service = AccountLifecycle::new(root, ProcessCodexRunner).unwrap();
    service
        .import_with_email("host", &env.config.profile.join("auth.json"), None)
        .unwrap();
    let profile = env.config.profile.parent().unwrap().join("host");
    guard_ready_in_workspace(root, &profile);
    let host = launch("queue", &["codex"]).unwrap();
    assert_eq!(host.admission.admitted.unwrap().runtime, "codex");
    let selection = host.selection.expect("a host profile pinned through spawn");
    assert_eq!(selection.name, "host");
    assert!(selection.lease().is_none());
    assert_eq!(env.engine().calls.len(), before, "broker-bound launches never prepared a clone");
}

#[test]
#[serial]
fn concurrent_judge_draws_share_one_idle_seat() {
    use crate::runtime_preference::{
        resolve_runtime_contained, role_draw, Decision, DispatchContext, Intent,
    };
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Barrier;

    // Crate-wide `LOOM_CODEX_HOME` lock (#15174): the clear-list below takes it
    // so it cannot race the `codex_home_env`-keyed tests that pin the variable.
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let _runtime_env = crate::env_test_support::EnvGuard::clear(&[
        "CODEX_HOME",
        "LOOM_CODEX_HOME",
        "LOOM_CODEX_PROFILE",
        "LOOM_CODEX_NO_EXEC",
        "LOOM_CODEX_SESSION_EXEC",
        "LOOM_RUNTIME",
        "LOOM_RUNTIME_JUDGE",
        "LOOM_SPAWN_NO_EXPORT",
    ]);
    let _probe = crate::env_test_support::EnvGuard::set("LOOM_CODEX_SESSION_PROBE", "0");
    let env = setup();
    super::super::session_lifecycle::mark_session_managed(
        &env.config.profile,
        &env.config.container,
    )
    .unwrap();
    env.seed_container(CONTAINER_ID, true);
    env.seed_volume();
    let root = env.workspace.path();
    install_role_draw_fixture(&env, "judge");
    let (_tokens_dir, _tokens) = token_pool();

    let draw = |owner: String| {
        let mut preparer =
            containment::Preparer::new(root, JobKind::Role, None, owner, Box::new(|_, _| None));
        let result = role_draw::with_seed(1, || {
            resolve_runtime_contained(
                root,
                "judge",
                None,
                1_800_000_000,
                DispatchContext {
                    intent: Intent::Dispatch,
                    role_tick: true,
                    ..Default::default()
                },
                &mut preparer,
            )
        });
        let Decision::Preference {
            resolution, draw, ..
        } = result.unwrap()
        else {
            panic!("expected the role draw");
        };
        // The launch consumes the held reservation as `private_dispatch`
        // does for a host-admitted Codex candidate (#14512): it is handed
        // over whole, so nothing is re-prepared.
        let held = crate::sweep_registry::private_dispatch::take_held(&mut preparer, false)
            .unwrap()
            .map(|(selection, _)| selection);
        (resolution.chosen.unwrap().admitted.runtime, draw.unwrap(), held)
    };
    let assert_falls_through_with = |case: &str, reason: &str| {
        let (runtime, record, selection) = draw(case.to_owned());
        assert_eq!(runtime, "claude", "{case}: {record:?}");
        assert!(selection.is_none(), "{case}");
        assert!(
            record
                .passed_over
                .iter()
                .any(|passed| passed == &format!("codex: not-admitted({reason})")),
            "{case}: {record:?}"
        );
    };
    // #15397: junk profile controls are neither recorded nor sealable, so
    // the seat is `missing` and excluded from the guarded draw before any
    // Docker work — the pool itself reports the unproven hook trust, not a
    // launch that fails in-container seconds later.
    let assert_falls_through_unavailable = |case: &str| {
        let (runtime, record, selection) = draw(case.to_owned());
        assert_eq!(runtime, "claude", "{case}: {record:?}");
        assert!(selection.is_none(), "{case}");
        let passed = record
            .passed_over
            .iter()
            .find(|reason| reason.starts_with("codex: unavailable(codex_accounts"))
            .expect("the pool names the unproven hook trust");
        assert!(
            passed.contains("guard hook not ready on Codex profile(s) alice"),
            "{case}: {passed}"
        );
    };
    assert_falls_through_unavailable("hook trust unproven");
    let controls = tempfile::tempdir().unwrap();
    let trusted = super::containment_tests::profile(controls.path(), Some(&[]), &["fresh"]);
    for name in bundle::PROFILE_CONTROLS {
        std::fs::copy(trusted.join(name), env.config.profile.join(name)).unwrap();
    }

    crate::test_git_helpers::run(
        root,
        &[
            "remote",
            "set-url",
            "origin",
            "https://forge.example/other/repo",
        ],
    );
    // No inventoried account serves the resolved repository: a routing miss,
    // reported apart from contention (#14512).
    assert_falls_through_with("repository unregistered", "no seat serves this repository");
    crate::test_git_helpers::run(root, &["remote", "set-url", "origin", &env.config.repository]);

    env.seed_container(CONTAINER_ID, false);
    // A stopped session is a failed seat, not contention: the walk reports
    // its own refusal (#15397) instead of masking it as "no idle seat".
    let (runtime, record, selection) = draw("container stopped".into());
    assert_eq!(runtime, "claude");
    assert!(selection.is_none());
    assert!(
        record.passed_over.iter().any(|passed| passed.starts_with(
            "codex: not-admitted(no eligible seat could be prepared (1 of 1 eligible \
                 seats idle): alice failed: private account session is not running"
        )),
        "{record:?}"
    );
    env.seed_container(CONTAINER_ID, true);

    let barrier = Barrier::new(2);
    let results = std::thread::scope(|scope| {
        let handles = (0..2)
            .map(|index| {
                let mut engine = env.engine().clone();
                let barrier = &barrier;
                let draw = &draw;
                scope.spawn(move || {
                    let _docker = docker::fake::install(Box::new(move |args| engine.handle(args)));
                    barrier.wait();
                    let (runtime, draw, selection) = draw(format!("judge-fixture-{index}"));
                    // Keep the winning reservation open until both draws finish.
                    barrier.wait();
                    (runtime, draw, selection.is_some())
                })
            })
            .collect::<Vec<_>>();
        handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect::<Vec<_>>()
    });

    assert_eq!(
        results
            .iter()
            .filter(|(runtime, _, _)| runtime == "codex")
            .count(),
        1,
        "{results:?}"
    );
    for (runtime, draw, reserved) in &results {
        match runtime.as_str() {
            "codex" => assert!(reserved),
            "claude" => {
                assert!(!reserved);
                assert!(
                    draw.passed_over
                        .iter()
                        .any(|reason| reason == "codex: not-admitted(no idle seat)"),
                    "{draw:?}"
                );
            }
            other => panic!("unexpected runtime {other}"),
        }
    }
    // With no fallback and the same sole seat busy, the step spawn returns its
    // captain grant before taking a local lock or calling the forge.
    use crate::fleet_dispatch::{proto, test_server::TestServer, worker};
    use crate::step_role::StepRole;
    use crate::sweep_registry::step_spawn::{StepRefusal, StepSpawnRequest};
    use crate::sweep_registry::{SweepRegistry, SweepRegistryConfig};
    use std::sync::{Arc, Mutex};

    worker::reset_for_test();
    let captain = TestServer::start(|path, _| match path {
        proto::CLAIM_PATH => (
            200,
            json!({"server_epoch":"offline","granted":true,
                                         "assignment_id":"judge-7","ttl_s":1200}),
        ),
        proto::REFUSE_PATH => (200, json!({"server_epoch":"offline","known":true})),
        _ => panic!("unexpected fleet call: {path}"),
    });
    save(
        &root.join(".loom/config.json"),
        &json!({
            "runtimes": {"rolePreference": {"judge": ["codex"]}},
            "fleetDispatch": {"enabled": true, "url": captain.url()},
        }),
    )
    .unwrap();
    let forbid_forge = root.join("forge-should-not-run");
    let forge_marker = root.join("forge-contacted");
    std::fs::write(
        &forbid_forge,
        format!("#!/bin/sh\ntouch '{}'\nexit 1\n", forge_marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&forbid_forge, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut config = SweepRegistryConfig::new(root.to_path_buf());
    config.gh_bin = Some(forbid_forge);
    let command = config.role_command_path(StepRole::Judge);
    std::fs::create_dir_all(command.parent().unwrap()).unwrap();
    std::fs::write(&command, "# Fixture Judge\n").unwrap();
    let locks = config.locks_dir();
    let registry = Arc::new(Mutex::new(SweepRegistry::new(config)));
    let held = super::tests::reacquire(&env.dir);
    let request = StepSpawnRequest::new(7, StepRole::Judge);
    let refusal = SweepRegistry::spawn_step_unlocked(&registry, &request)
        .unwrap_err()
        .downcast::<StepRefusal>()
        .unwrap();
    assert_eq!(refusal.reason, "runtime_rejected");
    assert!(refusal.detail.contains("no idle seat"), "{refusal}");
    assert_eq!(refusal.assignment_id.as_deref(), Some("judge-7"));
    let refusals = captain.wait_for(proto::REFUSE_PATH, 1);
    assert_eq!(refusals.len(), 1);
    for sent in refusals {
        assert_eq!(sent["assignment_id"], "judge-7");
        assert_eq!(sent["reason"], crate::session_exec::refusal::SEAT_BUSY_REASON);
    }
    assert!(!locks.join("pr-7").exists());
    assert!(!forge_marker.exists());
    drop(held);
    worker::reset_for_test();
}

// ---------------------------------------------------------------------------
// #14578: a Builder draw passes a busy seat over instead of refusing — the
// bounded walk admits any eligible idle seat whose containment can be proven.
// ---------------------------------------------------------------------------

/// A second private-clone seat for the SAME repository as alice's (`setup()`),
/// with its own container, volume, profile control files and registry entry,
/// so a draw can pass a busy seat over (#14578).
struct Seat {
    dir: PathBuf,
    /// The seat's account profile, so a test can reshape its trust state
    /// after seeding (#15397).
    profile: PathBuf,
}

fn seed_seat(env: &Env, name: &str, id: &str, trusted: bool) -> Seat {
    let workspace = env.workspace.path().to_path_buf();
    let service = AccountLifecycle::new(&workspace, ProcessCodexRunner).unwrap();
    let source_dir = tempfile::tempdir().unwrap();
    let source = source_dir.path().join("auth.json");
    std::fs::write(&source, "fake-secret").unwrap();
    service.import_with_email(name, &source, None).unwrap();
    let account = account_inventory(&workspace, AccountProvider::Codex)
        .unwrap()
        .into_iter()
        .find(|a| a.id.name == name)
        .unwrap();
    let profile = account.credential_reference.canonicalize().unwrap();
    if trusted {
        let controls = tempfile::tempdir().unwrap();
        let trusted_profile =
            super::containment_tests::profile(controls.path(), Some(&[]), &["fresh"]);
        for file in bundle::PROFILE_CONTROLS {
            std::fs::copy(trusted_profile.join(file), profile.join(file)).unwrap();
        }
    } else {
        // A valid managed registration with NO established trust: the proof
        // fails on hook trust, the failure mode the field report shows.
        let controls = tempfile::tempdir().unwrap();
        let untrusted = super::containment_tests::profile(controls.path(), Some(&[]), &[]);
        for file in bundle::PROFILE_CONTROLS {
            std::fs::copy(untrusted.join(file), profile.join(file)).unwrap();
        }
        // The seal now admits a sealable registration without recorded trust,
        // so the proof fails only for one the seal refuses (#14181).
        super::containment_tests::unsealable(&profile);
    }
    let config = Config {
        schema_version: 1,
        account: name.into(),
        container: container_name(name),
        engine: ENGINE.into(),
        docker_desktop: false,
        repository: env.config.repository.clone(),
        base: "main".into(),
        repositories: vec![],
        volume: format!("loom-codex-workspace-{name}"),
        profile: profile.clone(),
        gh_config: None,
        gh_gateway: None,
        seat_secret: None,
        session_image: None,
        extra_mounts: Vec::new(),
        mirror_binds: Vec::new(),
        image_choice: None,
    };
    let dir = state_dir(&account.credential_reference).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    save(&dir.join("workspace.json"), &config).unwrap();
    // An adopted session: `adapter::check` refuses a private profile without
    // its marker before any seat is drawn.
    crate::tokens_pool::session_lifecycle::mark_session_managed(&profile, &config.container)
        .unwrap();
    env.with(|e| {
        // The control report must be measured against THIS container's own
        // profile, not the fixture's primary one.
        e.profiles.insert(config.container.clone(), profile.clone());
        e.containers
            .insert(config.container.clone(), session_container(&config, id, true, IMAGE));
        e.processes
            .insert(config.container.clone(), idle_processes());
        let mut labels = BTreeMap::new();
        labels.insert("loom.account".to_owned(), name.to_owned());
        labels.insert("loom.repository".to_owned(), config.repository.clone());
        labels.insert("loom.profile".to_owned(), profile.to_string_lossy().into_owned());
        e.volumes
            .insert(config.volume.clone(), volume_json(&config.volume, &labels));
    });
    Seat { dir, profile }
}

/// Exercise Alice's stale seat or see her refusal before the diagnostic cap.
/// Use a fixture origin that selects index zero in [alice, bob] without
/// overriding the identity of unrelated workspaces in parallel tests.
fn setup_alice_first() -> Env {
    setup_for_repository("https://forge.example/a/c")
}

/// The `concurrent_judge_draws_share_one_idle_seat` fixture, with a Builder
/// draw table and a second seat whose controls are (`trusted`) or are not
/// (`!trusted`) hook-trusted.
fn builder_draw_env(env: &Env, trusted: bool) -> Seat {
    // The fixture's own seat is an adopted session too.
    crate::tokens_pool::session_lifecycle::mark_session_managed(
        &env.config.profile,
        &env.config.container,
    )
    .unwrap();
    // A healthy primary seat: recorded trust, so the draw offers it (a
    // private profile whose trust is `missing` is excluded before the walk
    // walks at all, #15397) and its containment needs no image probe.
    let controls = tempfile::tempdir().unwrap();
    let recorded = super::containment_tests::profile(controls.path(), Some(&[]), &["fresh"]);
    for file in bundle::PROFILE_CONTROLS {
        std::fs::copy(recorded.join(file), env.config.profile.join(file)).unwrap();
    }
    let bob = seed_seat(env, "bob", OTHER_ID, trusted);
    install_role_draw_fixture(env, "builder");
    bob
}

/// The shared two-seat test fixture: environment guards, the codex credential
/// pool, and the Builder draw over the fixture's Builder table.
fn builder_draw(
    root: &Path,
) -> impl FnMut(
    String,
) -> (
    String,
    std::boxed::Box<crate::runtime_preference::role_draw::RoleDrawRecord>,
    Option<crate::tokens_pool::private_workspace::dispatch::Selection>,
    bool,
) + '_ {
    let draw = |owner: String| {
        let mut preparer =
            containment::Preparer::new(root, JobKind::Role, None, owner, Box::new(|_, _| None));
        let result = crate::runtime_preference::role_draw::with_seed(1, || {
            crate::runtime_preference::resolve_runtime_contained(
                root,
                "builder",
                None,
                1_800_000_000,
                crate::runtime_preference::DispatchContext {
                    intent: crate::runtime_preference::Intent::Dispatch,
                    role_tick: true,
                    ..Default::default()
                },
                &mut preparer,
            )
        });
        let crate::runtime_preference::Decision::Preference {
            resolution, draw, ..
        } = result.unwrap()
        else {
            panic!("expected the role draw");
        };
        let seat_unavailable = preparer.seat_unavailable();
        (
            resolution.chosen.unwrap().admitted.runtime,
            draw.unwrap(),
            preparer.take().map(|(selection, _)| selection),
            seat_unavailable,
        )
    };
    move |owner| draw(owner)
}

fn builder_stage_of(doc: &serde_json::Value) -> &serde_json::Value {
    doc["stages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|stage| stage["stage"] == "builder")
        .unwrap()
}

#[test]
#[serial]
fn a_builder_draw_admits_the_idle_seat_while_another_seat_is_busy() {
    use crate::runtime_preference::role_draw;
    // Crate-wide `LOOM_CODEX_HOME` lock (#15174): the clear-list below takes it
    // so it cannot race the `codex_home_env`-keyed tests that pin the variable.
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let _runtime_env = crate::env_test_support::EnvGuard::clear(&[
        "CODEX_HOME",
        "LOOM_CODEX_HOME",
        "LOOM_CODEX_PROFILE",
        "LOOM_CODEX_NO_EXEC",
        "LOOM_CODEX_SESSION_EXEC",
        "LOOM_RUNTIME",
        "LOOM_RUNTIME_BUILDER",
        "LOOM_SPAWN_NO_EXPORT",
    ]);
    let _probe = crate::env_test_support::EnvGuard::set("LOOM_CODEX_SESSION_PROBE", "0");
    let env = setup();
    let bob = builder_draw_env(&env, true);
    let (_tokens_dir, _tokens) = token_pool();
    let root = env.workspace.path();

    // Alice's seat is exclusively held by another step; Bob's is idle.
    let held = lease::Lease::acquire(&env.dir).unwrap();

    let mut draw = builder_draw(root);
    let (runtime, _, selection, seat_unavailable) = draw("builder-7".into());
    assert_eq!(runtime, "codex");
    // The busy seat never won: the draw admitted the idle one.
    assert_eq!(selection.as_ref().unwrap().name, "bob");
    assert!(!seat_unavailable, "an admitted draw has no unavailable seat");
    // The winning seat stays exclusively leased through the handoff, and the
    // busy seat's lease is untouched by the draw.
    assert!(lease::Lease::acquire(&bob.dir).is_err());
    assert!(lease::Lease::acquire(&env.dir).is_err());
    // The containment provenance records the seat the launch would run on.
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(bob.dir.join(lease::ADMISSION)).unwrap()).unwrap();
    assert_eq!(record["role"], "builder");
    assert_eq!(record["runtime"], "codex");
    assert_eq!(record["execution"]["account"], "bob");
    drop(selection);
    drop(super::tests::reacquire(&bob.dir));

    // `roles draw` names the account it measured, and releases the temporary
    // lease before returning (#14578).
    let doc = role_draw::explain::explain_json(root);
    let codex = &builder_stage_of(&doc)["roleDraw"][0]["candidates"][0];
    assert_eq!(codex["candidate"], "codex");
    assert_eq!(codex["admitted"], true);
    assert_eq!(codex["account"], "bob");
    drop(super::tests::reacquire(&bob.dir));
    drop(held);
    drop(super::tests::reacquire(&env.dir));
}

/// #14626: one contained admission takes the winning seat's containment proof
/// ONCE. The bounded walk already proves the winner; that same proof is what
/// admission runs against, instead of a second `contain()` on the identical
/// seat microseconds later. The fake engine therefore records exactly two
/// in-container control observations per admission — the prepare-time binding
/// of the control identity, and the single proof — both against the winning
/// seat's own container.
#[test]
#[serial]
fn a_contained_admission_proves_the_winning_seat_once() {
    let _runtime_env = crate::env_test_support::EnvGuard::clear(&[
        "CODEX_HOME",
        "LOOM_CODEX_HOME",
        "LOOM_CODEX_PROFILE",
        "LOOM_CODEX_NO_EXEC",
        "LOOM_CODEX_SESSION_EXEC",
        "LOOM_RUNTIME",
        "LOOM_RUNTIME_BUILDER",
        "LOOM_SPAWN_NO_EXEC",
        "LOOM_SPAWN_NO_EXPORT",
    ]);
    let _probe = crate::env_test_support::EnvGuard::set("LOOM_CODEX_SESSION_PROBE", "0");
    let env = setup();
    let root = env.workspace.path();
    let bob = builder_draw_env(&env, true);
    let (_tokens_dir, _tokens) = token_pool();
    env.with(|engine| engine.calls.clear());

    let mut draw = builder_draw(root);
    let (runtime, _, selection, _) = draw("admit-once".into());
    assert_eq!(runtime, "codex");
    let selection = selection.expect("the draw admitted a seat");
    let winner = selection.name.clone();
    let lease = selection.lease().expect("the winning seat is held");
    let container = lease::read(&lease.dir).unwrap().unwrap().container_id;
    drop(selection);
    let seat_dir = if winner == "bob" {
        bob.dir
    } else {
        env.dir.clone()
    };
    drop(super::tests::reacquire(&seat_dir));

    let control_probes: Vec<String> = env
        .engine()
        .calls
        .iter()
        .filter(|args| {
            args.first().is_some_and(|arg| arg == "exec")
                && args.ends_with(&["private-workspace".to_owned(), "control".to_owned()])
        })
        .map(|args| args[1].clone())
        .collect();
    assert_eq!(
        control_probes,
        vec![container.clone(), container],
        "one admission = the prepare-time control binding + the single carried proof, \
         both against the winning seat's own container; calls:\n{}",
        env.engine()
            .calls
            .iter()
            .map(|call| call.join(" "))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
#[serial]
fn a_builder_draw_names_every_tried_seat_when_all_are_busy() {
    use crate::runtime_preference::role_draw;
    // Crate-wide `LOOM_CODEX_HOME` lock (#15174): the clear-list below takes it
    // so it cannot race the `codex_home_env`-keyed tests that pin the variable.
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let _runtime_env = crate::env_test_support::EnvGuard::clear(&[
        "CODEX_HOME",
        "LOOM_CODEX_HOME",
        "LOOM_CODEX_PROFILE",
        "LOOM_CODEX_NO_EXEC",
        "LOOM_CODEX_SESSION_EXEC",
        "LOOM_RUNTIME",
        "LOOM_RUNTIME_BUILDER",
        "LOOM_SPAWN_NO_EXEC",
        "LOOM_SPAWN_NO_EXPORT",
    ]);
    let _probe = crate::env_test_support::EnvGuard::set("LOOM_CODEX_SESSION_PROBE", "0");
    let env = setup();
    let bob = builder_draw_env(&env, true);
    let (_tokens_dir, _tokens) = token_pool();
    let root = env.workspace.path();
    let held_a = lease::Lease::acquire(&env.dir).unwrap();
    let held_b = lease::Lease::acquire(&bob.dir).unwrap();

    // The real dispatch falls through to the configured fallback with the
    // walk's per-seat report.
    let mut draw = builder_draw(root);
    let (runtime, record, selection, seat_unavailable) = draw("builder-8".into());
    assert_eq!(runtime, "claude");
    assert!(selection.is_none());
    assert!(seat_unavailable, "every seat was busy");
    let passed = record
        .passed_over
        .iter()
        .find(|reason| reason.contains("no eligible seat could be prepared"))
        .expect("the codex refusal names the walk");
    assert!(passed.contains("busy"), "{passed}");
    assert!(passed.contains("0 of 2 eligible seats idle"), "{passed}");

    // The explain row reads the same: both seats named, zero idle.
    let doc = role_draw::explain::explain_json(root);
    let attempt = &builder_stage_of(&doc)["roleDraw"][0];
    let codex = &attempt["candidates"][0];
    assert_eq!(codex["candidate"], "codex");
    assert_eq!(codex["admitted"], false);
    let reason = codex["reason"].as_str().unwrap();
    assert!(
        reason.starts_with(
            "not-admitted(worktreeIsolation: verified private-clone containment could not \
             satisfy it: no eligible seat could be prepared (0 of 2 eligible seats idle): "
        ),
        "{reason}"
    );
    assert!(reason.contains("alice busy"), "{reason}");
    assert!(reason.contains("bob busy"), "{reason}");
    assert!(!reason.contains("failed"), "{reason}");
    // Claude was never refused, and the effective table renormalises to it.
    assert_eq!(attempt["candidates"][1]["candidate"], "claude");
    assert_eq!(attempt["candidates"][1]["admitted"], true);
    assert_eq!(attempt["effective"]["candidates"][0]["candidate"], "claude");
    // The probe never kept a seat: both leases are still only the test's.
    drop(reacquire_probe(&env.dir, held_a));
    drop(reacquire_probe(&bob.dir, held_b));
}

/// A marked Builder can retry private containment once a healthy account appears.
/// The launch alone discovers a busy lease, so its refusal must cool the item.
#[test]
#[serial]
#[serial(loom_shared_tokens_dir_env)]
fn builder_pool_recovery_backs_off_busy_seats_and_excludes_exhausted_accounts() {
    use crate::step_dispatch::{driver::probe_exhausted_roles, step_end::record_refusal};
    use crate::step_role::StepRole;
    use crate::sweep_registry::{
        step_spawn::StepSpawnRequest, test_support::open_pr_guard_registry, SweepRegistry,
    };
    use crate::tokens_pool::health::{record_terminal_at, TerminalClassification};
    use std::sync::{Arc, Mutex};

    let _home = crate::tokens_pool::codex_home_env::lock();
    let _runtime = crate::env_test_support::EnvGuard::clear(&[
        "CODEX_HOME",
        "LOOM_CODEX_HOME",
        "LOOM_CODEX_PROFILE",
        "LOOM_CODEX_NO_EXEC",
        "LOOM_CODEX_SESSION_EXEC",
        "LOOM_RUNTIME",
        "LOOM_RUNTIME_BUILDER",
        "LOOM_SPAWN_NO_EXEC",
        "LOOM_SPAWN_NO_EXPORT",
    ])
    .and_set("LOOM_CODEX_SESSION_PROBE", Some(std::ffi::OsStr::new("0")));
    let env = setup();
    let root = env.workspace.path();
    let (mut reg, _) = open_pr_guard_registry(root, "", 0, false);
    let bob = builder_draw_env(&env, true);
    let claude = crate::write_scope_test_support::SharedTokenPool::one_account();
    crate::tokens_pool::bad_tokens::mark_bad_in_dir(claude.path(), "fake", "exhausted").unwrap();
    let _alice_lease = lease::Lease::acquire(&env.dir).unwrap();
    let _bob_lease = lease::Lease::acquire(&bob.dir).unwrap();

    let role = StepRole::Builder;
    let item = 8715;
    let request = StepSpawnRequest::new(item, role);
    let refusal = SweepRegistry::resolve_step_launch(reg.config(), &request, None)
        .err()
        .unwrap();
    assert_eq!(refusal.reason, "pool_exhausted", "{refusal}");
    assert!(refusal.seat_unavailable, "{refusal}");
    reg.record_role_tick_pool_exhausted("builder");
    let registry = Arc::new(Mutex::new(reg));
    let now = chrono::Utc::now();
    // A busy-seat refusal cools even the first launch, before any probe.
    record_refusal(root, &registry, &request, Some(&refusal), false);
    let cooldowns = registry.lock().unwrap().step_cooldowns(now);
    assert!(cooldowns.is_cooling(item, role, now));
    assert!(!cooldowns.is_cooling(item + 1, role, now));
    let (excluded, retryable) = probe_exhausted_roles(root, &registry, now);
    assert!(!excluded.contains("builder") && retryable.contains("builder"));

    // Pool exhaustion can be observed without attempting either lease.
    for account in account_inventory(root, AccountProvider::Codex).unwrap() {
        record_terminal_at(
            root,
            &account.id,
            TerminalClassification::TokenExhausted,
            "test",
            now.timestamp().try_into().unwrap(),
        )
        .unwrap();
    }
    let (excluded, retryable) = probe_exhausted_roles(root, &registry, now);
    assert!(excluded.contains("builder") && !retryable.contains("builder"));
}

/// A held lease this test owns is re-acquirable only by dropping the holder;
/// the bounded retry waits out unrelated forks (#9409) without hiding a leak.
fn reacquire_probe(dir: &Path, holder: lease::Lease) -> lease::Lease {
    drop(holder);
    super::tests::reacquire(dir)
}

#[test]
#[serial]
fn an_explicit_profile_pin_keeps_binding_while_its_seat_is_busy() {
    // Crate-wide `LOOM_CODEX_HOME` lock (#15174): the clear-list below takes it
    // so it cannot race the `codex_home_env`-keyed tests that pin the variable.
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let _runtime_env = crate::env_test_support::EnvGuard::clear(&[
        "CODEX_HOME",
        "LOOM_CODEX_HOME",
        "LOOM_CODEX_NO_EXEC",
        "LOOM_CODEX_SESSION_EXEC",
        "LOOM_RUNTIME",
        "LOOM_RUNTIME_BUILDER",
        "LOOM_SPAWN_NO_EXPORT",
    ]);
    let _probe = crate::env_test_support::EnvGuard::set("LOOM_CODEX_SESSION_PROBE", "0");
    let _pin = crate::env_test_support::EnvGuard::set("LOOM_CODEX_PROFILE", "alice");
    let env = setup();
    let bob = builder_draw_env(&env, true);
    let (_tokens_dir, _tokens) = token_pool();
    let root = env.workspace.path();
    let held = lease::Lease::acquire(&env.dir).unwrap();

    let mut draw = builder_draw(root);
    let (_, record, selection, _) = draw("builder-9".into());
    assert!(selection.is_none(), "a pinned seat never walks to another");
    let passed = record
        .passed_over
        .iter()
        .find(|reason| reason.contains("busy"))
        .expect("the pin's busy refusal is reported");
    assert!(
        passed.contains(
            "role, sweep, interactive and lifecycle operations share one exclusive lease"
        ),
        "{passed}"
    );
    // The pinned draw never touched the idle seat.
    drop(super::tests::reacquire(&bob.dir));
    drop(held);
    drop(super::tests::reacquire(&env.dir));
}

/// A saved session is only a preference. Exercise both the contained Builder
/// and the host-admitted Judge through the production step admission walk.
#[test]
#[serial]
#[serial(loom_shared_tokens_dir_env)]
fn step_resume_cannot_bypass_a_busy_operator_pin() {
    use crate::env_test_support::EnvGuard;
    use crate::step_dispatch::session_ledger::{self, Ledger, SessionRecord};
    use crate::step_role::StepRole;
    use crate::sweep_registry::{step_spawn::StepSpawnRequest, SweepRegistry, SweepRegistryConfig};

    let _home = crate::tokens_pool::codex_home_env::lock();
    let _runtime = builder_runtime_env()
        .and_set("LOOM_RUNTIME", Some("codex".as_ref()))
        .and_set("LOOM_RUNTIME_JUDGE", None)
        .and_set("LOOM_CODEX_SESSION_PROBE", Some("0".as_ref()))
        .and_set("LOOM_CODEX_SANDBOX", None)
        .and_set("LOOM_CODEX_CONTAINER_SANDBOX", None)
        .and_set(session_ledger::ENABLED_ENV, Some("1".as_ref()));
    let (_tokens_dir, _tokens) = token_pool();
    for role in [StepRole::Builder, StepRole::Judge] {
        let env = setup();
        let bob = if role == StepRole::Builder {
            builder_draw_env(&env, true)
        } else {
            judge_draw_env(&env);
            seed_seat(&env, "bob", OTHER_ID, true)
        };
        let root = env.workspace.path();
        let config = SweepRegistryConfig::new(root.to_owned());
        let request = StepSpawnRequest::new(8715, role);
        let launch = || SweepRegistry::resolve_step_launch(&config, &request, None);
        let busy_alice = lease::Lease::acquire(&env.dir).unwrap();
        let session_id = uuid::Uuid::new_v4().to_string();
        let sessions = bob.profile.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(sessions.join(format!("rollout-test-{session_id}.jsonl")), "{}").unwrap();
        session_ledger::save(
            root,
            &Ledger {
                records: vec![SessionRecord {
                    item: request.item,
                    role,
                    host: crate::host_identity::lease_host_identity(),
                    runtime: "codex".into(),
                    session_id,
                    account: Some("bob".into()),
                    session_store: Some(bob.profile.display().to_string()),
                    container: Some(container_name("bob")),
                    sandbox: Some("danger-full-access".into()),
                    ended_at: chrono::Utc::now(),
                    context_size: 2,
                }],
            },
        )
        .unwrap();
        assert!(matches!(
            session_ledger::decide_for(root, request.item, role),
            session_ledger::Decision::Resume(_)
        ));
        {
            let _matching = EnvGuard::set("LOOM_CODEX_PROFILE", "bob");
            env.with(|engine| engine.calls.clear());
            let step = launch().unwrap();
            assert_eq!(step.resume().unwrap().account.as_deref(), Some("bob"));
            let selection = step
                .selection
                .as_ref()
                .expect("pinned seat must stay leased");
            assert_eq!(selection.name, "bob");
            assert_eq!(selection.lease().unwrap().dir, bob.dir);
            assert!(lease::Lease::acquire(&bob.dir).is_err());
            if role == StepRole::Builder {
                use crate::runtime_preference::ContainmentPreparer;
                let admitted = step.admission.admitted.as_ref().unwrap();
                assert_eq!(admitted.execution.as_ref().unwrap().account, selection.name);
                // An earlier static admission cannot stand in for a lost lease.
                let mut empty = containment::Preparer::new(
                    root,
                    JobKind::Sweep,
                    Some(8715),
                    "lost".into(),
                    Box::new(|_, _| None),
                );
                assert!(empty.reserve_seat(admitted, None).is_err());
            }
            assert_eq!(prepared_seats(&env), ["bob"], "{role} prepared its seat twice");
        }
        drop(super::tests::reacquire(&bob.dir));
        for (key, pin) in [
            ("LOOM_CODEX_PROFILE", std::ffi::OsStr::new("alice")),
            ("LOOM_CODEX_HOME", env.config.profile.as_os_str()),
            ("CODEX_HOME", env.config.profile.as_os_str()),
        ] {
            let _pin = EnvGuard::set(key, pin);
            assert!(launch().is_err(), "{role} must honor {key} even when Alice is busy");
            drop(super::tests::reacquire(&bob.dir));
        }
        drop(busy_alice);
        if role == StepRole::Builder {
            env.seed_volume();
            env.seed_container(CONTAINER_ID, true);
            env.with(|engine| engine.calls.clear());
            let _busy_bob = super::tests::reacquire(&bob.dir);
            let step = launch().unwrap();
            assert!(step.resume().is_none(), "Alice cannot inherit Bob's session");
            assert_eq!(step.selection.as_ref().unwrap().name, "alice");
            assert_eq!(prepared_seats(&env), ["alice"]);
        }
        // A private container bind-mounts this profile. A missing tree is
        // just as conclusive as a missing rollout within the tree.
        std::fs::rename(&sessions, bob.profile.join("moved")).unwrap();
        assert!(matches!(
            session_ledger::decide_for(root, request.item, role),
            session_ledger::Decision::Fresh {
                reason: session_ledger::FreshReason::StoreUnreachable,
                handoff: Some(_)
            }
        ));
    }
}

#[test]
#[serial]
fn an_idle_seat_that_cannot_prove_containment_is_never_counted_as_busy() {
    // Crate-wide `LOOM_CODEX_HOME` lock (#15174): the clear-list below takes it
    // so it cannot race the `codex_home_env`-keyed tests that pin the variable.
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let _runtime_env = crate::env_test_support::EnvGuard::clear(&[
        "CODEX_HOME",
        "LOOM_CODEX_HOME",
        "LOOM_CODEX_PROFILE",
        "LOOM_CODEX_NO_EXEC",
        "LOOM_CODEX_SESSION_EXEC",
        "LOOM_RUNTIME",
        "LOOM_RUNTIME_BUILDER",
        "LOOM_SPAWN_NO_EXPORT",
    ]);
    let _probe = crate::env_test_support::EnvGuard::set("LOOM_CODEX_SESSION_PROBE", "0");
    let _identity = crate::tokens_pool::repo_affinity::clear_overrides();
    let env = setup_alice_first();
    let bob = builder_draw_env(&env, true);
    // Bob is idle but his proof fails: a sealed registration on an image
    // without sealed support (#15397) — the modern shape of an idle seat
    // that cannot prove containment. A merely-unsealable profile is now
    // `missing`, excluded from the draw before the walk ever runs.
    let controls = tempfile::tempdir().unwrap();
    let sealed = super::containment_tests::profile(controls.path(), Some(&[]), &[]);
    for file in bundle::PROFILE_CONTROLS {
        std::fs::copy(sealed.join(file), bob.profile.join(file)).unwrap();
    }
    env.with(|e| {
        e.sealed_trust.insert(container_name("bob"), false);
    });
    let (_tokens_dir, _tokens) = token_pool();
    let root = env.workspace.path();
    let held = lease::Lease::acquire(&env.dir).unwrap();

    // Bob is idle but unprovable: the walk reports his own containment
    // refusal, never "busy", and counts his seat idle (#14578).
    let mut draw = builder_draw(root);
    let (_, record, selection, seat_unavailable) = draw("builder-10".into());
    assert!(selection.is_none());
    assert!(!seat_unavailable, "a proof failure is not a busy pool");
    let passed = record
        .passed_over
        .iter()
        .find(|reason| reason.contains("no eligible seat could be prepared"))
        .expect("the codex refusal names the walk");
    assert!(
        passed.contains("no eligible seat could be prepared (1 of 2 eligible seats idle): "),
        "{passed}"
    );
    assert!(passed.contains("alice busy"), "{passed}");
    assert!(passed.contains("bob failed: "), "{passed}");
    // The draw record's wording is capped at SUMMARY_DETAIL_MAX, so the
    // stale-image refusal is named by its opening words.
    assert!(passed.contains("bob failed: sealed regist"), "{passed}");
    assert!(!passed.contains("bob busy"), "{passed}");
    drop(super::tests::reacquire(&bob.dir));
    drop(held);
    drop(super::tests::reacquire(&env.dir));
}

// ---------------------------------------------------------------------------
// #17684: a repository no seat can read ends the walk after a few seats, and
// every other refusal still lets it reach the last eligible one.
// ---------------------------------------------------------------------------

/// The text session images already in service answer a failed fetch with.
const FETCH_FAILED: &str =
    "workspace Git fetch failed (exit status: 128); work is retained for recovery";

const WALK_SEATS: [&str; 5] = ["alice", "bob", "carol", "dave", "erin"];

/// [`builder_draw_env`] widened to the first `count` of [`WALK_SEATS`], all
/// idle, running and hook-trusted. Returns each seat's state directory.
fn walk_env(env: &Env, count: usize) -> BTreeMap<&'static str, PathBuf> {
    let bob = builder_draw_env(env, true);
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    let mut dirs = BTreeMap::from([("alice", env.dir.clone()), ("bob", bob.dir)]);
    for (name, digit) in WALK_SEATS.iter().zip(["a", "b", "c", "d", "e"]).skip(2) {
        if dirs.len() < count {
            dirs.insert(name, seed_seat(env, name, &digit.repeat(64), true).dir);
        }
    }
    dirs
}

/// The seats whose clone the engine was asked to prepare, in call order.
fn prepared_seats(env: &Env) -> Vec<&'static str> {
    env.engine()
        .calls
        .iter()
        .filter(|call| call[0] == "exec" && call.iter().any(|arg| arg == "prepare"))
        .map(|call| {
            WALK_SEATS
                .into_iter()
                .find(|name| call.contains(&container_name(name)))
                .expect("a prepare exec names its container")
        })
        .collect()
}

/// [`remembering_walk`] with every seat's dirty-clone record dropped first,
/// for the tests of what one walk does on its own.
fn contained_walk(
    env: &Env,
    refusals: &[(&str, &str)],
) -> (Result<Option<dispatch::Selection>>, Vec<&'static str>) {
    for seat in std::fs::read_dir(env.dir.parent().unwrap()).unwrap() {
        dirty_seats::forget_all(&seat.unwrap().path());
    }
    remembering_walk(env, refusals)
}

/// One contained walk in which each seat of `refusals` refuses preparation
/// with its text. Returns the walk's result and the seats it prepared. The
/// selector's rotation is reset first, so every walk offers one same order.
fn remembering_walk(
    env: &Env,
    refusals: &[(&str, &str)],
) -> (Result<Option<dispatch::Selection>>, Vec<&'static str>) {
    let rotation = env.workspace.path().join(".loom/account-health.json");
    if rotation.exists() {
        std::fs::remove_file(rotation).unwrap();
    }
    env.with(|e| {
        e.calls.clear();
        e.prepare_refusals = refusals
            .iter()
            .map(|(name, text)| (container_name(name), (*text).to_owned()))
            .collect();
    });
    let result = dispatch::Selection::prepare_contained(
        env.workspace.path(),
        None,
        JobKind::Role,
        None,
        "walk",
        "builder",
        dispatch::ForgeNeed::of_role("builder"),
        false,
    );
    (result, prepared_seats(env))
}

fn walk_runtime_env() -> crate::env_test_support::EnvGuard {
    crate::env_test_support::EnvGuard::clear(&[
        "CODEX_HOME",
        "LOOM_CODEX_HOME",
        "LOOM_CODEX_PROFILE",
        "LOOM_CODEX_NO_EXEC",
        "LOOM_CODEX_SESSION_EXEC",
        "LOOM_RUNTIME",
        "LOOM_RUNTIME_BUILDER",
        "LOOM_SPAWN_NO_EXEC",
        "LOOM_SPAWN_NO_EXPORT",
    ])
}

#[test]
#[serial]
fn a_draw_stops_after_three_seats_when_none_can_read_the_repository() {
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let _runtime_env = walk_runtime_env();
    let _probe = crate::env_test_support::EnvGuard::set("LOOM_CODEX_SESSION_PROBE", "0");
    let env = setup();
    walk_env(&env, 5);
    let (_tokens_dir, _tokens) = token_pool();
    env.with(|e| {
        e.prepare_refusals = WALK_SEATS
            .iter()
            .map(|name| (container_name(name), FETCH_FAILED.to_owned()))
            .collect();
    });

    let mut draw = builder_draw(env.workspace.path());
    let mut drawn = None;
    let logs = crate::test_log_capture::capture_logs(|| drawn = Some(draw("walk".into())));
    let (runtime, record, selection, seat_unavailable) = drawn.unwrap();
    let tried = prepared_seats(&env);
    assert_eq!(tried.len(), 3, "the walk asked {tried:?}");
    assert_eq!(runtime, "claude", "the draw falls through to the next runtime");
    assert!(selection.is_none());
    assert!(!seat_unavailable, "an unreadable repository is not a busy pool");
    let passed = record
        .passed_over
        .iter()
        .find(|reason| reason.contains("no eligible seat could be prepared"))
        .expect("the codex refusal names the walk");
    assert!(
        passed.contains(
            "no eligible seat could be prepared (stopped: 3 seats could not read the \
             repository, others untried): "
        ),
        "{passed}"
    );

    // One INFO line per failed preparation, with the reason in full.
    for name in WALK_SEATS {
        let lines: Vec<_> = logs
            .iter()
            .filter(|(_, line)| line.starts_with(&format!("Codex seat {name}: ")))
            .collect();
        if !tried.contains(&name) {
            assert!(lines.is_empty(), "{name} was never tried: {lines:?}");
            continue;
        }
        let [(level, line)] = lines.as_slice() else {
            panic!("expected one line for {name}: {lines:?}");
        };
        assert_eq!(*level, log::Level::Info);
        let detail = line
            .strip_prefix(&format!(
                "Codex seat {name}: preparing https://forge.example/a/b failed after "
            ))
            .unwrap_or_else(|| panic!("{line}"));
        let (seconds, reason) = detail.split_once("s: ").unwrap();
        assert!(seconds.parse::<f64>().is_ok(), "{line}");
        assert_eq!(reason, format!("private workspace preparation refused: {FETCH_FAILED}"));
    }
}

/// Clone failures and relay refusals are the same repository read as a fetch,
/// and seats of one pool can fail it in different ways.
#[test]
#[serial]
fn every_failed_repository_read_bounds_the_walk_and_names_only_tried_seats() {
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let _runtime_env = walk_runtime_env();
    let _probe = crate::env_test_support::EnvGuard::set("LOOM_CODEX_SESSION_PROBE", "0");
    let env = setup();
    walk_env(&env, 5);
    let (_tokens_dir, _tokens) = token_pool();
    let clone = "workspace Git clone failed (exit status: 128); work is retained for recovery";
    let relay = "relay relay.example refused the Git read (HTTP 403 Forbidden): not listed";
    for texts in [
        [clone; 5],
        [relay; 5],
        [FETCH_FAILED, clone, relay, clone, FETCH_FAILED],
    ] {
        let refusals: Vec<_> = WALK_SEATS.into_iter().zip(texts).collect();
        let (result, tried) = contained_walk(&env, &refusals);
        let error = result.err().expect("no seat can read the repository");
        assert_eq!(tried.len(), 3, "{texts:?}: the walk asked {tried:?}");
        let walk = error.downcast_ref::<dispatch::NoEligibleSeat>().unwrap();
        assert!(!walk.all_busy);
        let text = error.to_string();
        assert!(text.starts_with("no eligible seat could be prepared (stopped: "), "{text}");
        assert!(!text.contains("eligible seats idle"), "no pool size is claimed: {text}");
        for name in WALK_SEATS {
            assert_eq!(text.contains(&format!("{name} failed: ")), tried.contains(&name), "{text}");
        }
    }
}

/// The order [`contained_walk`] offers `seats` in, learnt from a walk they all
/// refuse for a reason of their own.
fn walk_order(env: &Env, seats: &[&'static str]) -> Vec<&'static str> {
    let refusals: Vec<_> = seats.iter().map(|name| (*name, "seat_dirty")).collect();
    let (result, order) = contained_walk(env, &refusals);
    assert!(result.is_err());
    assert_eq!(order.len(), seats.len(), "a local failure never ends the walk: {order:?}");
    order
}

/// Two seats that cannot read the repository prove nothing about the third,
/// and a pool the walk did exhaust is still reported as exhausted.
#[test]
#[serial]
fn one_or_two_failed_repository_reads_do_not_end_the_walk() {
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let _runtime_env = walk_runtime_env();
    let _probe = crate::env_test_support::EnvGuard::set("LOOM_CODEX_SESSION_PROBE", "0");
    let env = setup();
    let dirs = walk_env(&env, 3);
    let (_tokens_dir, _tokens) = token_pool();
    let order = walk_order(&env, &WALK_SEATS[..3]);

    for failing in [1, 2] {
        let refusals: Vec<_> = order[..failing]
            .iter()
            .map(|name| (*name, FETCH_FAILED))
            .collect();
        let (result, tried) = contained_walk(&env, &refusals);
        let selection = result.unwrap().expect("the next seat is selected");
        assert_eq!(selection.name, order[failing]);
        assert_eq!(tried, order[..=failing]);
        drop(selection);
        drop(super::tests::reacquire(&dirs[order[failing]]));
    }

    let refusals: Vec<_> = order.iter().map(|name| (*name, FETCH_FAILED)).collect();
    let (result, tried) = contained_walk(&env, &refusals);
    assert_eq!(tried, order);
    let text = result.err().unwrap().to_string();
    assert!(
        text.starts_with("no eligible seat could be prepared (3 of 3 eligible seats idle): "),
        "{text}"
    );
}

#[test]
#[serial]
fn seat_local_failures_and_busy_seats_never_end_the_walk_early() {
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let _runtime_env = walk_runtime_env();
    let _probe = crate::env_test_support::EnvGuard::set("LOOM_CODEX_SESSION_PROBE", "0");
    let env = setup();
    let dirs = walk_env(&env, 5);
    let (_tokens_dir, _tokens) = token_pool();
    let order = walk_order(&env, &WALK_SEATS);
    let (last, others) = order.split_last().unwrap();
    // The healthy seat is the last one offered, behind four that are not.
    let reaches_last = |refusals: &[(&str, &str)], prepared: &[&str], case: &str| {
        let (result, tried) = contained_walk(&env, refusals);
        let selection = result.unwrap().expect("the healthy seat is selected");
        assert_eq!(selection.name, *last, "{case}");
        assert_eq!(tried, prepared, "{case}");
        drop(selection);
        drop(super::tests::reacquire(&dirs[last]));
    };

    for text in [
        "seat_dirty: the private clone has uncommitted work",
        "No space left on device (os error 28)",
    ] {
        let refusals: Vec<_> = others.iter().map(|name| (*name, text)).collect();
        reaches_last(&refusals, &order, text);
    }

    // Two seats that cannot read the repository, among two dirty ones.
    let mixed: Vec<_> = others
        .iter()
        .copied()
        .zip([FETCH_FAILED, "seat_dirty", FETCH_FAILED, "seat_dirty"])
        .collect();
    reaches_last(&mixed, &order, "mixed");

    // A busy seat is passed over before its clone is prepared.
    let held: Vec<_> = others
        .iter()
        .map(|name| lease::Lease::acquire(&dirs[name]).unwrap())
        .collect();
    reaches_last(&[], &[*last], "busy");
    drop(held);

    // A job a dead launch left behind, with its worker still in the container.
    for name in others {
        let id = env.engine().containers[&container_name(name)]["Id"].clone();
        let lease = super::tests::reacquire(&dirs[name]);
        lease.begin(&stale_job(id.as_str().unwrap())).unwrap();
        env.with(|e| e.busy(&container_name(name)));
    }
    reaches_last(&[], &[*last], "stale lease");
    for name in others {
        env.with(|e| e.idle(&container_name(name)));
    }

    // Containment that cannot be proven fails after the clone was prepared.
    let controls = tempfile::tempdir().unwrap();
    let sealed = super::containment_tests::profile(controls.path(), Some(&[]), &[]);
    for name in others {
        let profile = env.engine().profiles.get(&container_name(name)).cloned();
        let profile = profile.unwrap_or_else(|| env.config.profile.clone());
        for file in bundle::PROFILE_CONTROLS {
            std::fs::copy(sealed.join(file), profile.join(file)).unwrap();
        }
        env.with(|e| {
            e.sealed_trust.insert(container_name(name), false);
        });
    }
    reaches_last(&[], &order, "unprovable containment");
}

/// The walk reads the failure from text, because the worker that wrote it can
/// be an older image. This ties the current worker's wording to that reading.
#[test]
fn the_workers_own_repository_read_failures_are_recognised() {
    let refused = |error: &str| {
        dispatch::repository_read_failed(&format!("private workspace preparation refused: {error}"))
    };
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing").display().to_string();
    crate::test_git_helpers::run(dir.path(), &["init", "-q"]);
    crate::test_git_helpers::run(dir.path(), &["remote", "add", "origin", &missing]);
    let fetch = repository::git(dir.path(), &["fetch", "--prune", "origin"]).unwrap_err();
    assert!(refused(&fetch.to_string()), "{fetch}");
    let clone = repository::git(dir.path(), &["clone", "--", &missing, "copy"]).unwrap_err();
    assert!(refused(&clone.to_string()), "{clone}");
    assert!(refused(&format!(
        "borrower: its objects could not be staged from origin ({clone}); recreate the seat"
    )));
    assert!(refused("relay relay.example is unreachable: error sending request"));
    assert!(refused(
        "relay relay.example answered HTTP 502 where the Git read endpoint was expected"
    ));

    let status = repository::git(dir.path(), &["rev-parse", "nothing"]).unwrap_err();
    assert!(!refused(&status.to_string()), "{status}");
    assert!(!refused("seat_dirty"));
    assert!(!refused("relay Git reads need both variables; update the session image"));
    // Only a preparation the worker refused counts, whatever else it quotes.
    assert!(!dispatch::repository_read_failed(FETCH_FAILED));
}

// ---------------------------------------------------------------------------
// #15397: a sealed seat on a session image that predates sealed support is
// skipped in the bounded walk — the host refuses it before launching, and a
// recorded seat is selected instead.
// ---------------------------------------------------------------------------

/// Make the fixture's own seat (`alice`) the incident's shape: a sealable
/// registration on a container whose image predates sealed support.
fn seal_alice_on_a_stale_image(env: &Env) {
    let controls = tempfile::tempdir().unwrap();
    let sealed = super::containment_tests::profile(controls.path(), Some(&[]), &[]);
    for file in bundle::PROFILE_CONTROLS {
        std::fs::copy(sealed.join(file), env.config.profile.join(file)).unwrap();
    }
    env.with(|e| {
        e.sealed_trust.insert(env.config.container.clone(), false);
    });
}

/// Whether the engine saw a capabilities probe for one specific container id.
fn probed_capabilities(engine: &Engine, id: &str) -> bool {
    engine.calls.iter().any(|call| {
        let call: Vec<&str> = call.iter().map(String::as_str).collect();
        call.as_slice()
            == [
                "exec",
                id,
                "loom-daemon",
                "private-workspace",
                "capabilities",
            ]
    })
}

/// The bounded Contained walk (Builder/Doctor) skips a `sealed` seat whose
/// container reports no sealed support and admits the recorded seat instead
/// — and the recorded seat is never probed at all.
#[test]
#[serial]
fn a_builder_walk_skips_a_stale_image_seat_and_admits_the_recorded_one() {
    // Crate-wide `LOOM_CODEX_HOME` lock (#15174): the clear-list below takes it
    // so it cannot race the `codex_home_env`-keyed tests that pin the variable.
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let _runtime_env = crate::env_test_support::EnvGuard::clear(&[
        "CODEX_HOME",
        "LOOM_CODEX_HOME",
        "LOOM_CODEX_PROFILE",
        "LOOM_CODEX_NO_EXEC",
        "LOOM_CODEX_SESSION_EXEC",
        "LOOM_RUNTIME",
        "LOOM_RUNTIME_BUILDER",
        "LOOM_SPAWN_NO_EXPORT",
    ]);
    let _probe = crate::env_test_support::EnvGuard::set("LOOM_CODEX_SESSION_PROBE", "0");
    let _identity = crate::tokens_pool::repo_affinity::clear_overrides();
    let env = setup_alice_first();
    let bob = builder_draw_env(&env, true);
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    seal_alice_on_a_stale_image(&env);
    let (_tokens_dir, _tokens) = token_pool();
    let root = env.workspace.path();

    let mut draw = builder_draw(root);
    let (runtime, _, selection, seat_unavailable) = draw("builder-12".into());
    assert_eq!(runtime, "codex");
    assert!(!seat_unavailable, "a stale image is not a busy pool");
    assert_eq!(selection.as_ref().unwrap().name, "bob");
    // The stale seat was probed for sealed support by its container id; the
    // recorded seat spent zero extra Docker execs.
    assert!(
        probed_capabilities(&env.engine(), CONTAINER_ID),
        "the sealed seat was asked for its image's capabilities"
    );
    assert!(!probed_capabilities(&env.engine(), OTHER_ID), "a recorded seat is never probed");
    drop(selection);
    drop(super::tests::reacquire(&bob.dir));
    drop(super::tests::reacquire(&env.dir));
}

/// The fixture for the guarded Idle walk (Champion/Judge): a Judge draw table
/// over the fixture's own seat, plus the same environment guards the other
/// draw tests use.
fn judge_draw_env(env: &Env) {
    crate::tokens_pool::session_lifecycle::mark_session_managed(
        &env.config.profile,
        &env.config.container,
    )
    .unwrap();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    install_role_draw_fixture(env, "judge");
}

/// One Judge draw over [`judge_draw_env`]'s table, reporting the runtime it
/// chose, the draw record, the held selection and the preparer's
/// seat-availability verdict.
fn judge_draw(
    root: &Path,
) -> impl FnMut(
    String,
) -> (
    String,
    std::boxed::Box<crate::runtime_preference::role_draw::RoleDrawRecord>,
    Option<dispatch::Selection>,
    bool,
) + '_ {
    let draw = |owner: String| {
        let mut preparer =
            containment::Preparer::new(root, JobKind::Role, None, owner, Box::new(|_, _| None));
        let result = crate::runtime_preference::role_draw::with_seed(1, || {
            crate::runtime_preference::resolve_runtime_contained(
                root,
                "judge",
                None,
                1_800_000_000,
                crate::runtime_preference::DispatchContext {
                    intent: crate::runtime_preference::Intent::Dispatch,
                    role_tick: true,
                    ..Default::default()
                },
                &mut preparer,
            )
        });
        let crate::runtime_preference::Decision::Preference {
            resolution, draw, ..
        } = result.unwrap()
        else {
            panic!("expected the role draw");
        };
        let held = preparer.take().map(|(selection, _)| selection);
        (
            resolution.chosen.unwrap().admitted.runtime,
            draw.unwrap(),
            held,
            preparer.seat_unavailable(),
        )
    };
    move |owner| draw(owner)
}

/// The guarded Idle walk (Champion/Judge) skips a `sealed` seat on a stale
/// image and reserves the recorded one instead.
#[test]
#[serial]
fn a_judge_draw_skips_a_stale_image_seat_and_reserves_the_recorded_one() {
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let _runtime_env = crate::env_test_support::EnvGuard::clear(&[
        "CODEX_HOME",
        "LOOM_CODEX_HOME",
        "LOOM_CODEX_PROFILE",
        "LOOM_CODEX_NO_EXEC",
        "LOOM_CODEX_SESSION_EXEC",
        "LOOM_RUNTIME",
        "LOOM_RUNTIME_JUDGE",
        "LOOM_SPAWN_NO_EXPORT",
    ]);
    let _probe = crate::env_test_support::EnvGuard::set("LOOM_CODEX_SESSION_PROBE", "0");
    let _identity = crate::tokens_pool::repo_affinity::clear_overrides();
    let env = setup_alice_first();
    judge_draw_env(&env);
    let bob = seed_seat(&env, "bob", OTHER_ID, true);
    seal_alice_on_a_stale_image(&env);
    let (_tokens_dir, _tokens) = token_pool();
    let root = env.workspace.path();

    let mut draw = judge_draw(root);
    let (runtime, _, selection, seat_unavailable) = draw("judge-12".into());
    assert_eq!(runtime, "codex");
    assert!(!seat_unavailable, "a stale image is not a busy pool");
    assert_eq!(selection.as_ref().unwrap().name, "bob");
    assert!(
        probed_capabilities(&env.engine(), CONTAINER_ID),
        "the sealed seat was asked for its image's capabilities"
    );
    assert!(!probed_capabilities(&env.engine(), OTHER_ID), "a recorded seat is never probed");
    drop(selection);
    drop(super::tests::reacquire(&bob.dir));
    drop(super::tests::reacquire(&env.dir));
}

/// #17695: a seat whose image answers `champion.standingAuthorizations` from
/// the clone's committed config takes no Champion job, before any work in it,
/// while every other role still runs there.
#[test]
#[serial]
fn champion_passes_over_a_seat_that_cannot_read_the_dispatched_authorizations() {
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let _runtime_env = crate::env_test_support::EnvGuard::clear(&[
        "CODEX_HOME",
        "LOOM_CODEX_HOME",
        "LOOM_CODEX_PROFILE",
        "LOOM_CODEX_NO_EXEC",
        "LOOM_CODEX_SESSION_EXEC",
        "LOOM_RUNTIME",
        "LOOM_SPAWN_NO_EXPORT",
    ]);
    let _probe = crate::env_test_support::EnvGuard::set("LOOM_CODEX_SESSION_PROBE", "0");
    let env = setup();
    judge_draw_env(&env);
    // Both guarded roles need recorded hook trust to be offered the seat.
    let controls = tempfile::tempdir().unwrap();
    let trusted = super::containment_tests::profile(controls.path(), Some(&[]), &["fresh"]);
    for file in bundle::PROFILE_CONTROLS {
        std::fs::copy(trusted.join(file), env.config.profile.join(file)).unwrap();
    }
    env.with(|e| {
        e.stale_standing_auth.insert(env.config.container.clone());
    });
    let (_tokens_dir, _tokens) = token_pool();
    let root = env.workspace.path();
    let reserve = |role: &str| {
        dispatch::Selection::prepare_idle(
            root,
            None,
            JobKind::Role,
            None,
            "champion-17695",
            role,
            dispatch::ForgeNeed::of_role(role),
            None,
            false,
        )
    };
    let prepared = |env: &Env| {
        env.engine()
            .calls
            .iter()
            .any(|call| call.iter().any(|arg| arg == "prepare"))
    };

    let Err(error) = reserve("champion") else {
        panic!("Champion must not start on an image that reads the committed set");
    };
    assert!(
        error
            .to_string()
            .contains("alice failed: seat image too old for Champion"),
        "{error}"
    );
    assert!(!prepared(&env), "refused before the clone was touched");

    let judge = reserve("judge").unwrap().unwrap();
    assert_eq!(judge.name, "alice", "the image still serves other roles");
    drop(judge);
    drop(super::tests::reacquire(&env.dir));

    let bob = seed_seat(&env, "bob", OTHER_ID, true);
    let champion = reserve("champion").unwrap().unwrap();
    assert_eq!(champion.name, "bob");
    drop(champion);
    drop(super::tests::reacquire(&bob.dir));
    drop(super::tests::reacquire(&env.dir));
}

/// When every seat a guarded Idle role could use fails its own preparation —
/// the incident's all-`sealed`-on-stale-images fleet — the walk reports each
/// refusal by name instead of masking them as "no idle seat", the draw falls
/// through to the next tap, and the pool is never counted as busy.
#[test]
#[serial]
fn a_judge_draw_with_only_stale_image_seats_names_each_refusal() {
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let _runtime_env = crate::env_test_support::EnvGuard::clear(&[
        "CODEX_HOME",
        "LOOM_CODEX_HOME",
        "LOOM_CODEX_PROFILE",
        "LOOM_CODEX_NO_EXEC",
        "LOOM_CODEX_SESSION_EXEC",
        "LOOM_RUNTIME",
        "LOOM_RUNTIME_JUDGE",
        "LOOM_SPAWN_NO_EXPORT",
    ]);
    let _probe = crate::env_test_support::EnvGuard::set("LOOM_CODEX_SESSION_PROBE", "0");
    let env = setup();
    judge_draw_env(&env);
    seal_alice_on_a_stale_image(&env);
    let (_tokens_dir, _tokens) = token_pool();
    let root = env.workspace.path();

    // The walk itself: a NoEligibleSeat naming the stale image, never the
    // pool-level "no idle seat".
    let error = match dispatch::Selection::prepare_idle(
        root,
        None,
        JobKind::Role,
        None,
        "judge-13",
        "judge",
        dispatch::ForgeNeed::of_role("judge"),
        None,
        false,
    ) {
        Ok(_) => panic!("a walk with only stale-image seats must refuse"),
        Err(error) => error,
    };
    let exhausted = error
        .downcast_ref::<dispatch::NoEligibleSeat>()
        .expect("the walk's own refusal, not the pool's");
    assert!(!exhausted.all_busy);
    assert!(!error.to_string().contains(dispatch::NO_IDLE_SEAT), "{error}");
    assert!(
        error
            .to_string()
            .contains("no eligible seat could be prepared (1 of 1 eligible seats idle)"),
        "{error}"
    );
    assert!(
        error
            .to_string()
            .contains("alice failed: sealed registration is unsupported"),
        "{error}"
    );

    // The draw falls through to the next tap with the same diagnosis, and
    // never counts the failed seat as a busy pool.
    let mut draw = judge_draw(root);
    let (runtime, record, selection, seat_unavailable) = draw("judge-14".into());
    assert_eq!(runtime, "claude");
    assert!(selection.is_none());
    assert!(!seat_unavailable, "a proof failure is not a busy pool");
    assert!(
        record.passed_over.iter().any(|passed| passed.starts_with(
            "codex: not-admitted(no eligible seat could be prepared (1 of 1 eligible \
                 seats idle): alice failed: sealed registration is unsupported"
        )),
        "{record:?}"
    );
    drop(super::tests::reacquire(&env.dir));
}

#[test]
#[serial]
fn a_blocking_exec_is_named_by_the_admission_refusal_and_the_explain_view() {
    use crate::runtime_preference::role_draw;
    // Crate-wide `LOOM_CODEX_HOME` lock (#15174): the clear-list below takes it
    // so it cannot race the `codex_home_env`-keyed tests that pin the variable.
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let _runtime_env = crate::env_test_support::EnvGuard::clear(&[
        "CODEX_HOME",
        "LOOM_CODEX_HOME",
        "LOOM_CODEX_PROFILE",
        "LOOM_CODEX_NO_EXEC",
        "LOOM_CODEX_SESSION_EXEC",
        "LOOM_RUNTIME",
        "LOOM_RUNTIME_BUILDER",
        "LOOM_SPAWN_NO_EXPORT",
    ]);
    let _probe = crate::env_test_support::EnvGuard::set("LOOM_CODEX_SESSION_PROBE", "0");
    let _identity = crate::tokens_pool::repo_affinity::clear_overrides();
    let env = setup_alice_first();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    let bob = builder_draw_env(&env, true);
    let (_tokens_dir, _tokens) = token_pool();
    let root = env.workspace.path();

    // Both seats carry the incident's shape (#14943): a stale job plus a
    // stranded never-started snapshot exec next to one live exec. The live
    // one holds the seat; the stranded one is named nowhere. Exec ids are
    // engine-global, so each seat gets its own pair.
    let stranded = exec_id(1);
    let live = exec_id(2);
    let bob_stranded = exec_id(3);
    let bob_live = exec_id(4);
    save(&env.dir.join("job.json"), &stale_job(CONTAINER_ID)).unwrap();
    env.seed_exec(&stranded, exec_record(&stranded, CONTAINER_ID, false, json!(null), 0));
    env.seed_exec(&live, exec_record(&live, CONTAINER_ID, true, json!(null), 9));
    let bob_container = container_name("bob");
    save(&bob.dir.join("job.json"), &stale_job(OTHER_ID)).unwrap();
    env.seed_exec_for(
        &bob_container,
        &bob_stranded,
        exec_record(&bob_stranded, OTHER_ID, false, json!(null), 0),
    );
    env.seed_exec_for(
        &bob_container,
        &bob_live,
        exec_record(&bob_live, OTHER_ID, true, json!(null), 9),
    );

    // The real dispatch falls through to the configured fallback. The walk's
    // one-line marker names the seat and the stale-lease refusal (its
    // wording is capped by design, resolve.rs `SUMMARY_DETAIL_MAX`).
    let mut draw = builder_draw(root);
    let (runtime, record, selection, seat_unavailable) = draw("builder-11".into());
    assert_eq!(runtime, "claude");
    assert!(selection.is_none());
    assert!(!seat_unavailable, "a proof failure is not a busy pool");
    let passed = record
        .passed_over
        .iter()
        .find(|reason| reason.contains("no eligible seat could be prepared"))
        .expect("the codex refusal names the walk");
    assert!(passed.contains("alice failed: stale lease"), "{passed}");
    assert!(!passed.contains(&stranded), "{passed}");
    assert!(!passed.contains("arguments"), "{passed}");

    // `roles draw --explain` reads the same refusal through the real
    // admission probe, uncapped: the exec id and its known state, and
    // nothing of the record's payload (#14943).
    let doc = role_draw::explain::explain_json(root);
    let codex = &builder_stage_of(&doc)["roleDraw"][0]["candidates"][0];
    assert_eq!(codex["candidate"], "codex");
    assert_eq!(codex["admitted"], false);
    let reason = codex["reason"].as_str().unwrap();
    assert!(
        reason.contains(&format!(
            "alice failed: stale lease still has a surviving or unverified container worker \
             (container exec {live} is running); retain lease and workspace"
        )),
        "{reason}"
    );
    assert!(
        reason.contains(&format!(
            "bob failed: stale lease still has a surviving or unverified container worker \
             (container exec {bob_live} is running); retain lease and workspace"
        )),
        "{reason}"
    );
    assert!(!reason.contains(&stranded), "{reason}");
    assert!(!reason.contains(&bob_stranded), "{reason}");
    assert!(!reason.contains("arguments"), "{reason}");
}

// ---------------------------------------------------------------------------
// #14936: a GitHub job that needs a writer is refused before the lease when
// the writer is missing or expired.
// ---------------------------------------------------------------------------

const GITHUB_REPO: &str = "https://github.com/acme-14936/widget";
const MISSING_WRITER: &str =
    "no GitHub write credential for https://github.com/acme-14936/widget: \
                              no writer was published for the repository owner and no GH_TOKEN is \
                              in the environment; the seat was not leased";
const EXPIRED_WRITER: &str = "private workspace forge credential for \
                              https://github.com/acme-14936/widget is expired and no fresher one \
                              is published; the credential refresh has not renewed it";

/// The Builder-draw fixture over a GitHub repository: both seats clone it and
/// the workspace origin names it, so a seat's forge credential is looked up.
fn github_builder_env(env: &mut Env) -> Seat {
    env.config.repository = GITHUB_REPO.into();
    save(&env.dir.join("workspace.json"), &env.config).unwrap();
    builder_draw_env(env, true)
}

/// The environment a daemon-dispatched Builder step runs in: the daemon's
/// primary root pinned into the child's env, and no ambient token.
fn writer_env(primary: &Path) -> crate::env_test_support::EnvGuard {
    crate::env_test_support::EnvGuard::set("LOOM_MACHINE_CHECKOUT", primary)
        .and_set("GH_HOST", Some("github.com".as_ref()))
        .and_set("GH_TOKEN", None)
        .and_set("GITHUB_TOKEN", None)
}

fn builder_runtime_env() -> crate::env_test_support::EnvGuard {
    crate::env_test_support::EnvGuard::clear(&[
        "CODEX_HOME",
        "LOOM_CODEX_HOME",
        "LOOM_CODEX_PROFILE",
        "LOOM_CODEX_NO_EXEC",
        "LOOM_CODEX_SESSION_EXEC",
        "LOOM_RUNTIME",
        "LOOM_RUNTIME_BUILDER",
        "LOOM_SPAWN_NO_EXEC",
        "LOOM_SPAWN_NO_EXPORT",
    ])
}

/// The codex credential pool the draw's fallback runtime draws from. The
/// directory is returned too: it must outlive the guard that names it.
fn token_pool() -> (tempfile::TempDir, crate::env_test_support::EnvGuard) {
    let tokens = tempfile::tempdir().unwrap();
    std::fs::write(tokens.path().join("fixture.token"), "sk-ant-oat-fixture\n").unwrap();
    let guard = crate::env_test_support::EnvGuard::set(
        crate::tokens_pool::paths::SHARED_TOKENS_DIR_ENV,
        tokens.path(),
    );
    (tokens, guard)
}

/// Publish a writer for the fixture owner under `root`, with `expires_at`.
fn publish_writer(root: &Path, expires_at: &str) -> PathBuf {
    let dir = crate::credential_preflight::github_app_gh_config_dir_for_owner(root, "acme-14936");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("hosts.yml"), "github.com: {}\n").unwrap();
    std::fs::write(
        dir.join("identity.json"),
        format!(
            r#"{{"appId":"1","slug":null,"installationId":"2","owner":"acme-14936","role":"writer","expiresAt":"{expires_at}"}}"#
        ),
    )
    .unwrap();
    dir
}

fn walk_report(record: &crate::runtime_preference::role_draw::RoleDrawRecord) -> String {
    record
        .passed_over
        .iter()
        .find(|reason| reason.contains("no eligible seat could be prepared"))
        .expect("the codex refusal names the walk")
        .to_string()
}

/// #14936: a Builder draw on a GitHub repository with no writer published
/// anywhere. Before, only a provably expired credential stopped here, so
/// this draw leased a seat, began its job and failed on a credential-less
/// `git fetch` — the 2026-11-21 loom-crew-7 report.
#[test]
#[serial]
fn a_builder_draw_with_no_published_writer_is_refused_before_the_lease() {
    use crate::runtime_preference::role_draw;
    let _runtime_env = builder_runtime_env();
    let _probe = crate::env_test_support::EnvGuard::set("LOOM_CODEX_SESSION_PROBE", "0");
    let mut env = setup();
    let bob = github_builder_env(&mut env);
    let (_tokens_dir, _tokens) = token_pool();
    let primary = tempfile::tempdir().unwrap();
    let _writer = writer_env(primary.path());
    let root = env.workspace.path();

    let mut draw = builder_draw(root);
    let (runtime, record, selection, seat_unavailable) = draw("builder-writer-1".into());
    assert_eq!(runtime, "claude", "the draw falls through to a runtime that can serve it");
    assert!(selection.is_none());
    assert!(!seat_unavailable, "a missing writer is not a busy pool");
    // The walk's record is capped by design (resolve.rs `SUMMARY_DETAIL_MAX`),
    // so it carries only the refusal's own opening words; the explain row
    // below carries all of it.
    let passed = walk_report(&record);
    assert!(passed.contains("2 of 2 eligible seats idle"), "{passed}");
    assert!(passed.contains("alice failed: no GitHub write"), "{passed}");
    // Before the lease and before any Docker work: both seats are free and
    // nothing was prepared on either.
    assert!(
        env.engine()
            .calls
            .iter()
            .all(|call| !call.iter().any(|a| a == "exec")),
        "{:?}",
        env.engine().calls
    );
    drop(lease::Lease::acquire(&env.dir).unwrap());
    drop(lease::Lease::acquire(&bob.dir).unwrap());
    assert!(!env.dir.join("job.json").exists());
    assert!(!bob.dir.join("job.json").exists());

    // `roles draw --explain` reads the same refusal and names the workspace's
    // writer state: no writer for the owner, under the root it looked in.
    let doc = role_draw::explain::explain_json(root);
    let codex = &builder_stage_of(&doc)["roleDraw"][0]["candidates"][0];
    assert_eq!(codex["candidate"], "codex");
    assert_eq!(codex["admitted"], false);
    let reason = codex["reason"].as_str().unwrap();
    assert!(reason.contains(&format!("alice failed: {MISSING_WRITER}")), "{reason}");
    assert!(reason.contains(&format!("bob failed: {MISSING_WRITER}")), "{reason}");
    let writer = &doc["writer"];
    assert_eq!(writer["state"], "missing");
    assert_eq!(writer["admitted"], false);
    assert_eq!(writer["owner"], "acme-14936");
    assert_eq!(writer["repository"], GITHUB_REPO);
    assert_eq!(writer["primaryRoot"], primary.path().display().to_string());
    assert_eq!(writer["primaryRootSource"], "LOOM_MACHINE_CHECKOUT");
    let text = role_draw::explain::explain_text(root);
    assert!(
        text.contains(&format!(
            "writer for {GITHUB_REPO} (owner acme-14936): no writer was published for owner \
             acme-14936 under the primary root or this workspace, and no GH_TOKEN is in this \
             process; primary root {} (from LOOM_MACHINE_CHECKOUT)",
            primary.path().display()
        )),
        "{text}"
    );
    assert!(
        text.contains("a Builder or Doctor seat cannot be admitted until this is resolved"),
        "{text}"
    );
    drop(super::tests::reacquire(&env.dir));
    drop(super::tests::reacquire(&bob.dir));
}

/// #14936: an expired-only writer is refused as expired, apart from a missing
/// one, and just as early.
#[test]
#[serial]
fn a_builder_draw_with_only_an_expired_writer_is_refused_as_expired() {
    use crate::runtime_preference::role_draw;
    let _runtime_env = builder_runtime_env();
    let _probe = crate::env_test_support::EnvGuard::set("LOOM_CODEX_SESSION_PROBE", "0");
    let mut env = setup();
    let bob = github_builder_env(&mut env);
    let (_tokens_dir, _tokens) = token_pool();
    let primary = tempfile::tempdir().unwrap();
    let expired = publish_writer(primary.path(), "2020-01-01T00:00:00Z");
    let _writer = writer_env(primary.path());
    let root = env.workspace.path();

    let mut draw = builder_draw(root);
    let (runtime, record, selection, seat_unavailable) = draw("builder-writer-2".into());
    assert_eq!(runtime, "claude");
    assert!(selection.is_none());
    assert!(!seat_unavailable);
    let passed = walk_report(&record);
    assert!(passed.contains("2 of 2 eligible seats idle"), "{passed}");
    assert!(passed.contains("alice failed: private workspace forge"), "{passed}");
    assert!(!passed.contains("no GitHub write"), "{passed}");
    assert!(
        env.engine()
            .calls
            .iter()
            .all(|call| !call.iter().any(|a| a == "exec")),
        "{:?}",
        env.engine().calls
    );
    drop(lease::Lease::acquire(&env.dir).unwrap());
    drop(lease::Lease::acquire(&bob.dir).unwrap());

    let doc = role_draw::explain::explain_json(root);
    let reason = builder_stage_of(&doc)["roleDraw"][0]["candidates"][0]["reason"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(reason.contains(&format!("bob failed: {EXPIRED_WRITER}")), "{reason}");
    assert!(!reason.contains("no GitHub write credential"), "{reason}");
    let writer = &doc["writer"];
    assert_eq!(writer["state"], "expired");
    assert_eq!(writer["admitted"], false);
    assert_eq!(writer["passedOver"][0]["dir"], expired.display().to_string());
    assert!(
        writer["passedOver"][0]["credential"]["lifetime"]["expiredSecondsAgo"]
            .as_u64()
            .is_some(),
        "{writer}"
    );
    let text = role_draw::explain::explain_text(root);
    assert!(
        text.contains(&format!("every published writer is expired ({})", expired.display())),
        "{text}"
    );
    drop(super::tests::reacquire(&env.dir));
    drop(super::tests::reacquire(&bob.dir));
}

/// #14936: a valid ambient writer keeps admitting the draw exactly as before.
#[test]
#[serial]
fn a_builder_draw_with_an_ambient_writer_admits_the_idle_seat() {
    use crate::runtime_preference::role_draw;
    let _runtime_env = builder_runtime_env();
    let _probe = crate::env_test_support::EnvGuard::set("LOOM_CODEX_SESSION_PROBE", "0");
    let mut env = setup();
    let bob = github_builder_env(&mut env);
    let (_tokens_dir, _tokens) = token_pool();
    let primary = tempfile::tempdir().unwrap();
    let _writer = writer_env(primary.path());
    let _token = crate::env_test_support::EnvGuard::set("GH_TOKEN", "ghs_TESTONLY_14936");
    let root = env.workspace.path();
    let held = lease::Lease::acquire(&env.dir).unwrap();

    let mut draw = builder_draw(root);
    let (runtime, _, selection, seat_unavailable) = draw("builder-writer-3".into());
    assert_eq!(runtime, "codex");
    assert_eq!(selection.as_ref().unwrap().name, "bob");
    assert!(!seat_unavailable);
    drop(selection);
    drop(super::tests::reacquire(&bob.dir));

    let doc = role_draw::explain::explain_json(root);
    let codex = &builder_stage_of(&doc)["roleDraw"][0]["candidates"][0];
    assert_eq!(codex["admitted"], true, "{codex}");
    assert_eq!(doc["writer"]["state"], "ambient");
    assert_eq!(doc["writer"]["admitted"], true);
    assert!(role_draw::explain::explain_text(root).contains("a writer job can be admitted"),);
    drop(super::tests::reacquire(&bob.dir));
    drop(held);
    drop(super::tests::reacquire(&env.dir));
}

/// #14936: a launch with no push of its own keeps its earlier path — a Judge
/// draw on the same credential-less workspace still reserves the seat, only
/// a provably expired credential refusing it.
#[test]
#[serial]
fn a_judge_draw_on_a_workspace_without_a_writer_keeps_its_earlier_path() {
    use crate::runtime_preference::{
        resolve_runtime_contained, role_draw, Decision, DispatchContext, Intent,
    };
    let _runtime_env = builder_runtime_env();
    let _probe = crate::env_test_support::EnvGuard::set("LOOM_CODEX_SESSION_PROBE", "0");
    let mut env = setup();
    let bob = github_builder_env(&mut env);
    let (_tokens_dir, _tokens) = token_pool();
    let primary = tempfile::tempdir().unwrap();
    let _writer = writer_env(primary.path());
    let root = env.workspace.path();
    crate::tokens_pool::session_lifecycle::mark_session_managed(
        &env.config.profile,
        &env.config.container,
    )
    .unwrap();
    env.seed_container(CONTAINER_ID, true);
    env.seed_volume();
    let shipped = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("defaults");
    let judge = root.join(".loom").join("roles/judge.json");
    std::fs::copy(shipped.join("roles/judge.json"), &judge).unwrap();
    save(
        &root.join(".loom/config.json"),
        &json!({"runtimes":{"roleDraw":{"judge":{"1":{"codex":1000,"claude":1}}}}}),
    )
    .unwrap();

    let draw = |owner: String| {
        let mut preparer =
            containment::Preparer::new(root, JobKind::Role, None, owner, Box::new(|_, _| None));
        let result = role_draw::with_seed(1, || {
            resolve_runtime_contained(
                root,
                "judge",
                None,
                1_800_000_000,
                DispatchContext {
                    intent: Intent::Dispatch,
                    role_tick: true,
                    ..Default::default()
                },
                &mut preparer,
            )
        });
        let Decision::Preference { resolution, .. } = result.unwrap() else {
            panic!("expected the role draw");
        };
        (
            resolution.chosen.unwrap().admitted.runtime,
            crate::sweep_registry::private_dispatch::take_held(&mut preparer, false)
                .unwrap()
                .map(|(selection, _)| selection),
        )
    };

    // No writer anywhere: the Judge draw reserves the seat as before.
    let (runtime, reserved) = draw("judge-writer-1".into());
    assert_eq!(runtime, "codex");
    assert!(reserved.is_some(), "a launch with no push keeps its earlier path");
    drop(reserved);
    drop(super::tests::reacquire(&bob.dir));
    drop(super::tests::reacquire(&env.dir));

    // The explain view reports the same writer state for both stages, and
    // only the stage that pushes is refused for it.
    let doc = role_draw::explain::explain_json(root);
    assert_eq!(doc["writer"]["state"], "missing");
    let judge_stage = doc["stages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|stage| stage["stage"] == "judge")
        .unwrap();
    assert_eq!(judge_stage["roleDraw"][0]["candidates"][0]["candidate"], "codex");
    assert_eq!(judge_stage["roleDraw"][0]["candidates"][0]["admitted"], true);

    // Expired: every job is refused, as before (#14435).
    publish_writer(primary.path(), "2020-01-01T00:00:00Z");
    let (runtime, reserved) = draw("judge-writer-2".into());
    assert_eq!(runtime, "claude");
    assert!(reserved.is_none());
    drop(super::tests::reacquire(&env.dir));
}

#[test]
#[serial]
fn a_failed_or_timed_out_snapshot_records_an_operation_diagnostic() {
    // The stub `docker`s spawn, and the stripped PATH must not leak into a
    // concurrently forking `git` fixture (mirror tests hold their own lock).
    let _fork = super::tests::fork_guard();
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    let root = env.workspace.path().to_path_buf();
    let job = lease::Job {
        issue: Some(31),
        branch: Some("feature/issue-31".into()),
        ..stale_job(CONTAINER_ID)
    };
    let record = export::record_prepared(&root, &env.config, &job).unwrap();
    drop(record);
    let record_path = root.join(".loom/private-jobs/issue-31.json");
    let read_record = || -> export::Record {
        serde_json::from_slice(&std::fs::read(&record_path).unwrap()).unwrap()
    };

    // A snapshot exec whose start failed, and one that never answered in
    // time — the incident's own shape (#14943) — each record the operation
    // by name, and never the payload. The stub dir is the whole PATH, so
    // nothing external is callable from the stubs.
    for (stub, expected) in [
        ("#!/bin/sh\nexit 1\n", "private-workspace snapshot failed"),
        ("#!/bin/sh\n/bin/sleep 5\n", "private-workspace snapshot timed out after 2s"),
    ] {
        let stubs = tempfile::tempdir().unwrap();
        crate::exec_test_support::write_executable(&stubs.path().join("docker"), stub);
        let _path = crate::env_test_support::EnvGuard::set("PATH", stubs.path().to_str().unwrap());
        export::update(&root, &env.config, &job, "completed").unwrap();
        let record = read_record();
        assert_eq!(record.snapshot_diagnostic.as_deref(), Some(expected));
        // An uncertified completion stays uncertified.
        assert_eq!(record.outcome, "recovery-required");
    }

    // A snapshot that never started at all records the same way. An empty
    // PATH no longer expresses "docker is unreachable" — the shared lookup's
    // absolute fallbacks (`/usr/bin`, …) can still find a host docker (#14885)
    // — so pin `LOOM_DOCKER_BIN` at a path that is not an executable file.
    let empty = tempfile::tempdir().unwrap();
    let _path = crate::env_test_support::EnvGuard::set("PATH", empty.path().to_str().unwrap());
    {
        let _docker = crate::env_test_support::EnvGuard::set(
            crate::docker_bin::DOCKER_BIN_ENV,
            empty.path().join("docker"),
        );
        export::update(&root, &env.config, &job, "running").unwrap();
        assert_eq!(
            read_record().snapshot_diagnostic.as_deref(),
            Some("private-workspace snapshot could not be executed")
        );
    }

    // A fresh snapshot clears the diagnostic and certifies the completion.
    let stubs = tempfile::tempdir().unwrap();
    crate::exec_test_support::write_executable(
        &stubs.path().join("docker"),
        "#!/bin/sh\nprintf '%s\\n' '{\"issue\":31,\"branch\":\"feature/issue-31\",\"revision\":null,\"published\":true,\"dirty\":false,\"checkpoint\":null}'\n",
    );
    let _path = crate::env_test_support::EnvGuard::set("PATH", stubs.path().to_str().unwrap());
    export::update(&root, &env.config, &job, "completed").unwrap();
    let record = read_record();
    assert_eq!(record.snapshot_diagnostic, None);
    assert_eq!(record.outcome, "completed");
    assert!(record.snapshot.is_some());
}

#[test]
#[serial]
fn a_named_manual_exec_refuses_on_its_own_busy_seat_never_another() {
    use crate::env_test_support::EnvGuard;
    use std::ffi::OsStr;
    use std::os::unix::fs::PermissionsExt;

    // Crate-wide `LOOM_CODEX_HOME` lock (#15174): the clear-list below takes it
    // so it cannot race the `codex_home_env`-keyed tests that pin the variable.
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let _runtime_env = EnvGuard::clear(&[
        "CODEX_HOME",
        "LOOM_CODEX_HOME",
        "LOOM_CODEX_PROFILE",
        "LOOM_CODEX_NO_EXEC",
        "LOOM_CODEX_SESSION_EXEC",
        "LOOM_MACHINE_CHECKOUT",
        "LOOM_PRIVATE_LEASE_FD",
        "LOOM_RUNTIME",
        "LOOM_RUNTIME_BUILDER",
        "LOOM_SPAWN_NO_EXPORT",
        "LOOM_WORKSPACE",
    ]);
    let _probe = EnvGuard::set("LOOM_CODEX_SESSION_PROBE", "0");
    let _name = EnvGuard::set("LOOM_ACCOUNT_NAME", "alice");
    let env = setup();
    let bob = builder_draw_env(&env, true);
    let bob_config = load(&bob.dir).unwrap();
    let root = env.workspace.path();
    // Even a regression into the legacy host transport must use no real
    // engine. Preparation itself runs through the fake installed by setup.
    let bin = tempfile::tempdir().unwrap();
    let docker = bin.path().join("docker");
    std::fs::write(&docker, "#!/bin/sh\nexit 91\n").unwrap();
    std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        std::iter::once(bin.path().to_owned()).chain(std::env::split_paths(&path)),
    )
    .unwrap();
    let _path = EnvGuard::set("PATH", path);
    // The named account's seat is exclusively held; Bob's is idle.
    let held = lease::Lease::acquire(&env.dir).unwrap();
    let run = || {
        transport::run(crate::session_exec::HostArgs {
            owner_pid: None,
            container: env.config.container.clone(),
            workdir: REPO.into(),
            env: vec![format!("LOOM_WORKSPACE={}", root.display())],
            child_env: vec![],
            stderr_file: None,
            codex_stdout_id: None,
            command: vec!["true".into()],
        })
        .expect_err("the manual launch must be refused")
    };

    assert!(run().is::<AccountBusy>());
    for (key, matching) in [
        ("LOOM_CODEX_PROFILE", OsStr::new("alice")),
        ("LOOM_CODEX_HOME", env.config.profile.as_os_str()),
        ("CODEX_HOME", env.config.profile.as_os_str()),
    ] {
        let _pin = EnvGuard::set(key, matching);
        let error = run();
        assert!(error.is::<AccountBusy>(), "matching {key}: {error:#}");
    }
    let conflicts = [
        ("LOOM_CODEX_PROFILE", OsStr::new("bob")),
        ("LOOM_CODEX_HOME", bob_config.profile.as_os_str()),
        ("CODEX_HOME", bob_config.profile.as_os_str()),
    ];
    let errors: Vec<_> = conflicts
        .iter()
        .map(|(key, profile)| {
            let _pin = EnvGuard::set(key, profile);
            run().to_string()
        })
        .collect();
    assert_eq!(
        errors,
        ["private dispatch account or profile does not match the named account"; 3]
    );
    assert!(env.engine().calls.iter().flatten().all(|arg| {
        arg != &bob_config.container && arg != &bob_config.volume && arg != OTHER_ID
    }));
    drop(super::tests::reacquire(&bob.dir));
    assert!(lease::read(&bob.dir).unwrap().is_none());
    assert!(!bob.dir.join("last-job.json").exists());
    assert!(!bob.dir.join(lease::ADMISSION).exists());
    drop(held);
    drop(super::tests::reacquire(&env.dir));
}

// ---------------------------------------------------------------------------
// Origin object mirrors (#14680): creation binds, mount validation, and the
// preparation hand-down, all through the fake Docker and mirror seams.
// ---------------------------------------------------------------------------

/// Point the host mirror root at a throwaway directory for one test. The env
/// is process-global, so every test that touches it is `#[serial]`.
struct MirrorRoot(Option<std::ffi::OsString>);

impl MirrorRoot {
    fn set(path: &Path) -> Self {
        let previous = std::env::var_os(mirror::MIRROR_ROOT_ENV);
        std::fs::create_dir_all(path).unwrap();
        std::env::set_var(mirror::MIRROR_ROOT_ENV, path);
        Self(previous)
    }
}

impl Drop for MirrorRoot {
    fn drop(&mut self) {
        match self.0.take() {
            Some(value) => std::env::set_var(mirror::MIRROR_ROOT_ENV, value),
            None => std::env::remove_var(mirror::MIRROR_ROOT_ENV),
        }
    }
}

/// A mirror store populated on disk (its objects directory is all a bind
/// and its borrowers need).
fn seed_mirror(root: &Path, slug: &str) -> PathBuf {
    let objects = mirror::objects_dir(root, slug);
    std::fs::create_dir_all(&objects).unwrap();
    objects
}

/// A mirror store a proof once created for `repository` (#17218): marker,
/// pinned grant and a real objects directory — what a seat finds when the
/// next prove or refresh fails.
fn seed_proved_mirror(root: &Path, repository: &str) -> RepoId {
    let id = identify(repository).unwrap();
    let grant = read_authority::ReadGrant {
        identity: read_authority::RepositoryIdentity {
            provider: read_authority::Provider::Gitea,
            base: read_authority::ForgeBase::of_repository_url(repository).unwrap(),
            repository_id: "42".into(),
        },
        scope: read_authority::ReadScope::GiteaCodeRead,
        principal: read_authority::Principal::GiteaUser {
            user_id: "7".into(),
        },
    };
    mirror::MirrorStore::open(root, &id)
        .unwrap()
        .seed_proved(&grant)
        .unwrap();
    seed_mirror(root, &id.slug);
    id
}

/// A start with `accounts.session.objectMirrors` on binds exactly the
/// repository's own mirror read-only, records the bind, and hands the
/// in-container preparation exactly that objects path.
#[test]
#[serial]
fn a_start_with_mirrors_binds_them_read_only_and_hands_them_down() {
    let env = setup();
    env.seed_volume();
    let mirrors = tempfile::tempdir().unwrap();
    let _root = MirrorRoot::set(mirrors.path());
    let id = identify(&env.config.repository).unwrap();
    seed_mirror(mirrors.path(), &id.slug);
    let planned = Rc::new(RefCell::new(Vec::<String>::new()));
    let recorder = planned.clone();
    let _fake = mirror::fake::install(Box::new(move |repo| {
        recorder.borrow_mut().push(repo.slug.clone());
        Ok(())
    }));
    configure_session(&env, None, &[], true);
    let status = operator_start(&env, None).unwrap();
    assert!(status.running);
    let runs = created_runs(&env);
    let bind = runs[0]
        .mounts
        .iter()
        .find(|m| m["Destination"] == mirror::in_container_objects(&id.slug))
        .expect("the mirror objects bind is created");
    assert_eq!(bind["RW"], json!(false));
    assert_eq!(bind["Source"], json!(mirror::objects_dir(mirrors.path(), &id.slug)));
    assert_eq!(recorded(&env).mirror_binds, vec![id.slug.clone()]);
    assert_eq!(*planned.borrow(), vec![id.slug.clone()]);
    // The in-container prepare verb is told exactly this objects path.
    assert!(env.engine().calls.iter().any(|c| {
        c.contains(&"--mirror-objects".to_owned())
            && c.contains(&mirror::in_container_objects(&id.slug))
    }));
}

/// A mirror that cannot be populated and was never proved is skipped, not
/// fatal: the seat starts with a fully private clone (no bind, no alternate
/// handed down).
#[test]
#[serial]
fn an_unusable_mirror_keeps_the_seat_fully_private() {
    let env = setup();
    env.seed_volume();
    let mirrors = tempfile::tempdir().unwrap();
    let _root = MirrorRoot::set(mirrors.path());
    let _fake = mirror::fake::install(Box::new(|_| bail!("origin unreachable")));
    configure_session(&env, None, &[], true);
    let status = operator_start(&env, None).unwrap();
    assert!(status.running);
    assert!(recorded(&env).mirror_binds.is_empty());
    let runs = created_runs(&env);
    assert!(!runs[0].mounts.iter().any(|m| m["Destination"]
        .as_str()
        .is_some_and(|d| d.starts_with(MIRRORS))));
    assert!(!env
        .engine()
        .calls
        .iter()
        .any(|c| c.contains(&"--mirror-objects".to_owned())));
}

/// #17218: a seat recreated while its repository's mirror cannot be
/// re-established is still created with the read-only bind of the store that
/// repository was proved for once, and preparation is handed that store — so
/// a clone on the surviving volume that already borrows keeps preparing.
#[test]
#[serial]
fn a_start_that_cannot_re_establish_a_proved_mirror_still_binds_it() {
    let env = setup();
    env.seed_volume();
    let mirrors = tempfile::tempdir().unwrap();
    let _root = MirrorRoot::set(mirrors.path());
    let id = seed_proved_mirror(mirrors.path(), &env.config.repository);
    let _fake = mirror::fake::install(Box::new(|_| bail!("origin unreachable")));
    configure_session(&env, None, &[], true);
    let status = operator_start(&env, None).unwrap();
    assert!(status.running);
    let runs = created_runs(&env);
    let bind = runs[0]
        .mounts
        .iter()
        .find(|m| m["Destination"] == mirror::in_container_objects(&id.slug))
        .expect("the retained store is still bound");
    assert_eq!(bind["RW"], json!(false));
    assert_eq!(bind["Source"], json!(mirror::objects_dir(mirrors.path(), &id.slug)));
    assert_eq!(recorded(&env).mirror_binds, vec![id.slug.clone()]);
    assert!(
        prepare_execs(&env).iter().any(|c| {
            c.contains(&"--mirror-objects".to_owned())
                && c.contains(&mirror::in_container_objects(&id.slug))
        }),
        "the in-container prepare verb is told exactly this objects path"
    );
}

/// #17218: the firewall roster outranks a retained store. A repository it
/// marks `firewall: true` is never bound, proved store or not, and its
/// prove+refresh leg never runs.
#[test]
#[serial]
fn a_firewalled_repository_is_not_bound_to_its_retained_store() {
    let env = setup();
    let mirrors = tempfile::tempdir().unwrap();
    let _root = MirrorRoot::set(mirrors.path());
    seed_proved_mirror(mirrors.path(), &env.config.repository);
    let (seen, _fake) = record_mirrors();
    let _roster = seed_firewall_roster(&env.config.repository);
    let (binds, counts) = mirror::plan_binds(env.workspace.path(), &env.config, None);
    assert!(binds.is_empty(), "{binds:?}");
    assert_eq!(counts, mirror::RefreshCounts::default());
    assert!(seen.borrow().is_empty(), "a firewalled repository never reaches the prove leg");
}

/// The recorded binds are checked against Docker's own mount inventory: a
/// wrong source, a writable bind, a missing bind, or a bind for a repository
/// of another account all refuse the session.
#[test]
#[serial]
fn mirror_binds_are_validated_against_the_mount_inventory() {
    let mut env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    let mirrors = tempfile::tempdir().unwrap();
    let _root = MirrorRoot::set(mirrors.path());
    let id = identify(&env.config.repository).unwrap();
    let source = seed_mirror(mirrors.path(), &id.slug);
    let container_name = env.config.container.clone();
    env.config.mirror_binds = vec![id.slug.clone()];
    save(&env.dir.join("workspace.json"), &env.config).unwrap();
    let destination = mirror::in_container_objects(&id.slug);
    let bind = |dst: &str, src: &Path, rw: bool| json!({"Destination": dst, "Type": "bind", "Source": src, "RW": rw});
    let mounts_reset = |e: &mut Engine| {
        let mounts = e.containers.get_mut(&container_name).unwrap()["Mounts"]
            .as_array_mut()
            .unwrap();
        mounts.retain(|m| {
            !m["Destination"]
                .as_str()
                .unwrap_or_default()
                .starts_with(MIRRORS)
        });
    };
    env.with(|e| mounts_reset(e));
    env.with(|e| {
        e.containers.get_mut(&container_name).unwrap()["Mounts"]
            .as_array_mut()
            .unwrap()
            .push(bind(&destination, &source, false));
    });
    assert!(env.recover(None).is_ok(), "the honest bind must validate");

    for tamper in [
        "wrong-source",
        "writable",
        "second-alternate",
        "missing",
        "unauthorized-slug",
    ] {
        if tamper == "unauthorized-slug" {
            env.config.mirror_binds = vec!["other-repo-22222222".into()];
            save(&env.dir.join("workspace.json"), &env.config).unwrap();
        }
        env.with(|e| mounts_reset(e));
        env.with(|e| {
            let mounts = e.containers.get_mut(&container_name).unwrap()["Mounts"]
                .as_array_mut()
                .unwrap();
            match tamper {
                "wrong-source" => {
                    mounts.push(bind(&destination, Path::new("/somewhere/else"), false))
                }
                "writable" => mounts.push(bind(&destination, &source, true)),
                "second-alternate" => {
                    mounts.push(bind(&destination, &source, false));
                    mounts.push(bind(&format!("{MIRRORS}/a-b-11111111/objects"), &source, false));
                }
                "missing" => {}
                "unauthorized-slug" => mounts.push(bind(
                    &mirror::in_container_objects("other-repo-22222222"),
                    &source,
                    false,
                )),
                _ => unreachable!(),
            }
        });
        assert!(env.recover(None).is_err(), "{tamper} must refuse");
        // Restore the recorded binds for the next round.
        env.config.mirror_binds = vec![id.slug.clone()];
        save(&env.dir.join("workspace.json"), &env.config).unwrap();
    }
}

/// A session recreated by recovery gets exactly its recorded binds back —
/// and refuses to come back without them when the store is unusable, rather
/// than leaving borrowed-from clones on a dangling alternate.
#[test]
#[serial]
fn a_recreated_session_needs_its_bound_mirrors_back() {
    let mut env = setup();
    env.seed_volume();
    let mirrors = tempfile::tempdir().unwrap();
    let _root = MirrorRoot::set(mirrors.path());
    let id = identify(&env.config.repository).unwrap();
    seed_mirror(mirrors.path(), &id.slug);
    env.config.mirror_binds = vec![id.slug.clone()];
    save(&env.dir.join("workspace.json"), &env.config).unwrap();
    let _fake = mirror::fake::install(Box::new(|_| Ok(())));
    let status = env.recover(Some(IMAGE)).unwrap();
    assert!(status.running);
    let runs = created_runs(&env);
    assert!(runs[0]
        .mounts
        .iter()
        .any(|m| m["Destination"] == mirror::in_container_objects(&id.slug)));

    // The store gone and origin unreachable: the recreation refuses.
    let mut env = setup();
    env.seed_volume();
    let mirrors = tempfile::tempdir().unwrap();
    let _root = MirrorRoot::set(mirrors.path());
    let id = identify(&env.config.repository).unwrap();
    env.config.mirror_binds = vec![id.slug.clone()];
    save(&env.dir.join("workspace.json"), &env.config).unwrap();
    let _fake = mirror::fake::install(Box::new(|_| bail!("origin unreachable")));
    let error = env.recover(Some(IMAGE)).unwrap_err();
    let text = format!("{error:#}");
    assert!(text.contains("not usable"), "{text}");
    assert!(created_runs(&env).is_empty());
}

/// #17459: a seat whose container carries no mirror bind prepares a clone
/// that already borrows through the normal leased path. The `prepare` exec
/// hands no `--mirror-objects` down, the worker's own `prepare` entry makes
/// the clone self-owned while the account lease is held, and the host gets
/// origin's base back.
#[test]
#[serial]
fn a_seat_without_a_bind_prepares_its_borrowing_clone_self_owned_under_the_lease() {
    use super::unbound_mirror_tests::Layout;
    let env = setup();
    env.seed_container(CONTAINER_ID, true);
    let (seat, work) = super::unbound_mirror_tests::BorrowingSeat::new_for(
        &env.config.repository,
        &env.config.account,
        Layout::Primary,
        false,
    );
    let base = seat.advance_origin("second");
    let engine = env.engine.clone();
    let volume = seat.volume.clone();
    let relay = seat.relay();
    let temp = seat.temp().to_path_buf();
    let lease_dir = env.dir.clone();
    let lease_held = Rc::new(std::cell::Cell::new(true));
    let preparations = Rc::new(std::cell::Cell::new(0));
    let held = lease_held.clone();
    let count = preparations.clone();
    let repository = env.config.repository.clone();
    let _fake = docker::fake::install(Box::new(move |args| {
        if !args.contains(&"prepare") {
            return engine.borrow_mut().handle(args);
        }
        // What a seat created without the bind is asked, nothing more.
        assert!(!args.contains(&"--mirror-objects"), "{args:?}");
        let value = |flag: &str| {
            args.iter()
                .position(|arg| *arg == flag)
                .and_then(|at| args.get(at + 1))
                .expect("the worker's flag")
                .to_string()
        };
        let worker_args = repository::PrepareArgs {
            account: value("--account"),
            repository: value("--repository"),
            base: value("--base"),
            container_id: value("--container-id"),
            branch: None,
            slug: None,
            mirror_objects: None,
        };
        assert_eq!(worker_args.repository, repository);
        assert_eq!(worker_args.account, "alice");
        // The worker runs inside the leased section `run_job` holds.
        held.set(lease::Lease::acquire(&lease_dir).is_err());
        let outcome = repository::prepare_with_relay(
            &volume,
            &worker_args,
            &|_, _, _, _| false,
            &temp,
            Some(&relay),
        );
        count.set(count.get() + 1);
        Ok(repository::prepare_response(outcome).to_string())
    }));

    // `run_job`'s own order: the exclusive account lease, then the prepare
    // exec of a seat with no recorded bind.
    let lease = lease::Lease::acquire(&env.dir).unwrap();
    let auth = forge_auth::ExecAuth::resolve(env.workspace.path(), &env.config.repository);
    let revision =
        docker::prepare_with(&env.config, &env.config.primary(), CONTAINER_ID, None, &auth, None)
            .unwrap();
    lease.finish().unwrap();
    drop(lease);
    drop(super::tests::reacquire(&env.dir));
    assert_eq!(revision, base, "origin's current base came back");
    assert_eq!(preparations.get(), 1);
    assert!(lease_held.get(), "the recovery ran while the account lease was held");
    seat.drop_host_mirror();
    seat.assert_on_base(&base);
    seat.assert_self_owned(&work);
}

// ---------------------------------------------------------------------------
// #16550: converging several bindings of one account in a single leased batch.
// ---------------------------------------------------------------------------

const BATCH_REPOS: [&str; 3] = [
    "https://forge.example/a/c",
    "https://forge.example/a/d",
    "https://forge.example/a/e",
];

fn batch(env: &Env, repositories: &[&str]) -> Vec<Result<Converged>> {
    let pairs: Vec<(&str, &str)> = repositories.iter().map(|r| (*r, "main")).collect();
    converge_batch(env.workspace.path(), "alice", &pairs, &|| Ok(()), None)
}

/// Every `private-workspace prepare` exec the fake engine saw.
fn prepare_execs(env: &Env) -> Vec<Vec<String>> {
    env.engine()
        .calls
        .iter()
        .filter(|c| c.iter().any(|a| a == "prepare"))
        .cloned()
        .collect()
}

/// Script the host mirror seam and record each repository it refreshes.
fn record_mirrors() -> (Rc<RefCell<Vec<String>>>, mirror::fake::Guard) {
    let seen = Rc::new(RefCell::new(Vec::<String>::new()));
    let recorder = seen.clone();
    let guard = mirror::fake::install(Box::new(move |repo| {
        recorder.borrow_mut().push(repo.slug.clone());
        Ok(())
    }));
    (seen, guard)
}

#[test]
#[serial]
fn a_batch_registers_every_missing_repository_in_one_container_cycle() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    let mirrors = tempfile::tempdir().unwrap();
    let _root = MirrorRoot::set(mirrors.path());
    let (refreshed, _fake) = record_mirrors();
    let results = batch(&env, &BATCH_REPOS);
    assert!(
        results
            .iter()
            .all(|r| matches!(r, Ok(Converged::Registered))),
        "{results:?}"
    );
    assert_eq!(registered(&env), BATCH_REPOS);
    // One primary prepare for the account, never a per-repository clone.
    let prepares = prepare_execs(&env);
    assert_eq!(prepares.len(), 1, "{prepares:?}");
    assert!(prepares.iter().all(|c| !c.iter().any(|a| a == "--slug")), "{prepares:?}");
    // One host mirror refresh per NEW repository, none for the primary.
    let slugs: Vec<String> = BATCH_REPOS
        .iter()
        .map(|r| identify(r).unwrap().slug)
        .collect();
    assert_eq!(*refreshed.borrow(), slugs);
    assert_eq!(destructive(&env), Vec::<String>::new());
}

#[test]
#[serial]
fn adding_one_repository_to_an_existing_seat_refreshes_only_that_mirror() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    let mirrors = tempfile::tempdir().unwrap();
    let _root = MirrorRoot::set(mirrors.path());
    let (refreshed, _fake) = record_mirrors();
    batch(&env, &BATCH_REPOS[..2]).into_iter().for_each(|r| {
        r.unwrap();
    });
    refreshed.borrow_mut().clear();
    let before = prepare_execs(&env).len();
    let results = batch(&env, &BATCH_REPOS[..3]);
    assert!(matches!(results[0], Ok(Converged::Present)));
    assert!(matches!(results[1], Ok(Converged::Present)));
    assert!(matches!(results[2], Ok(Converged::Registered)), "{results:?}");
    assert_eq!(*refreshed.borrow(), [identify(BATCH_REPOS[2]).unwrap().slug]);
    assert_eq!(prepare_execs(&env).len() - before, 1);
    assert_eq!(registered(&env), BATCH_REPOS);
}

#[test]
#[serial]
fn a_mirror_already_refreshed_this_pass_is_not_fetched_again() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    let mirrors = tempfile::tempdir().unwrap();
    let _root = MirrorRoot::set(mirrors.path());
    let (refreshed, _fake) = record_mirrors();
    let mut done = std::collections::HashSet::new();
    done.insert((env.workspace.path().to_path_buf(), identify(BATCH_REPOS[0]).unwrap().key));
    let pairs = [(BATCH_REPOS[0], "main"), (BATCH_REPOS[1], "main")];
    let results =
        converge_batch(env.workspace.path(), "alice", &pairs, &|| Ok(()), Some(&mut done));
    assert!(results.iter().all(Result::is_ok), "{results:?}");
    assert_eq!(*refreshed.borrow(), [identify(BATCH_REPOS[1]).unwrap().slug]);
    assert_eq!(done.len(), 2, "a successful refresh joins the pass set");
}

/// A new seat's mirrors are fetched by `plan_binds` before the container
/// exists, so its counts are what the registration log must report — not
/// `RefreshCounts::default()` (#16550).
#[test]
#[serial]
fn planning_a_new_seats_mirrors_reports_the_real_refresh_counts() {
    let env = setup();
    let mirrors = tempfile::tempdir().unwrap();
    let _root = MirrorRoot::set(mirrors.path());
    let (refreshed, _fake) = record_mirrors();
    let (binds, counts) = mirror::plan_binds(env.workspace.path(), &env.config, None);
    assert_eq!(binds.len(), refreshed.borrow().len());
    assert!(!binds.is_empty());
    assert_eq!(counts.refreshed, binds.len());
    assert_eq!(counts.deduplicated, 0);
}

#[test]
#[serial]
fn a_present_batch_costs_no_docker_lease_or_mirror_call() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    batch(&env, &BATCH_REPOS).into_iter().for_each(|r| {
        r.unwrap();
    });
    let (refreshed, _fake) = record_mirrors();
    let calls = env.engine().calls.len();
    let held = lease::Lease::acquire(&env.dir).unwrap();
    let mut all = vec!["https://forge.example/a/b"];
    all.extend(BATCH_REPOS);
    let results = batch(&env, &all);
    drop(held);
    assert!(results.iter().all(|r| matches!(r, Ok(Converged::Present))), "{results:?}");
    assert_eq!(env.engine().calls.len(), calls);
    assert!(refreshed.borrow().is_empty());
}

#[test]
#[serial]
fn a_known_account_that_is_busy_held_or_missing_reports_present_and_the_typed_refusal() {
    let primary = "https://forge.example/a/b";
    let two = [primary, BATCH_REPOS[0], BATCH_REPOS[1]];
    let pairs: Vec<(&str, &str)> = two.iter().map(|r| (*r, "main")).collect();

    // Busy: a worker the lease does not name.
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    env.with(|e| {
        e.processes
            .get_mut(&env.config.container)
            .unwrap()
            .push("codex exec".into());
    });
    let results = converge_batch(env.workspace.path(), "alice", &pairs, &|| Ok(()), None);
    assert!(matches!(results[0], Ok(Converged::Present)));
    for result in &results[1..] {
        assert!(result.as_ref().unwrap_err().is::<AccountBusy>());
    }
    assert_eq!(env.mutations(), Vec::<String>::new());

    // Held by the caller's probe.
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    let results =
        converge_batch(env.workspace.path(), "alice", &pairs, &|| Err(OperatorHeld.into()), None);
    assert!(matches!(results[0], Ok(Converged::Present)));
    for result in &results[1..] {
        assert!(result.as_ref().unwrap_err().is::<OperatorHeld>());
    }
    assert_eq!(env.mutations(), Vec::<String>::new());

    // Container gone: the recorded seat is missing.
    let env = setup();
    env.seed_volume();
    let results = converge_batch(env.workspace.path(), "alice", &pairs, &|| Ok(()), None);
    assert!(matches!(results[0], Ok(Converged::Present)));
    for result in &results[1..] {
        assert!(result.as_ref().unwrap_err().is::<ConfiguredSeatMissing>());
    }
    assert_eq!(env.mutations(), Vec::<String>::new());
    assert!(registered(&env).is_empty(), "nothing was written");

    // An unknown account fails every binding the same way.
    let results = converge_batch(env.workspace.path(), "nobody", &pairs, &|| Ok(()), None);
    assert!(results
        .iter()
        .all(|r| r.as_ref().unwrap_err().is::<AccountAbsent>()));
}

/// #17464: a stale lease retained because a worker is still alive refuses
/// every pending binding of the batch with one typed seat refusal (what the
/// reconciler WARNs once per seat), while the registered primary reports
/// `Present`. The job and the workspace survive the refusal, and the retry
/// registers the batch once the worker is gone.
#[test]
#[serial]
fn a_retained_stale_lease_refuses_the_pending_batch_with_one_seat_refusal() {
    let primary = "https://forge.example/a/b";
    let mut all = vec![primary];
    all.extend(&BATCH_REPOS[..2]);
    let pairs: Vec<(&str, &str)> = all.iter().map(|r| (*r, "main")).collect();

    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    save(&env.dir.join("job.json"), &stale_job(CONTAINER_ID)).unwrap();
    let live = exec_id(2);
    env.seed_exec(&live, exec_record(&live, CONTAINER_ID, true, json!(null), 99));
    let results = converge_batch(env.workspace.path(), "alice", &pairs, &|| Ok(()), None);
    assert!(matches!(results[0], Ok(Converged::Present)), "{results:?}");
    let refusal = SeatRefused(format!(
        "stale lease still has a surviving or unverified container worker \
         (container exec {live} is running); retain lease and workspace"
    ));
    assert!(results.len() == 3);
    for result in &results[1..] {
        let error = result.as_ref().unwrap_err();
        assert_eq!(error.downcast_ref::<SeatRefused>(), Some(&refusal), "{error:#}");
    }
    // The durable lease and the workspace survive the refusal intact.
    assert!(env.dir.join("job.json").exists());
    assert!(!env.dir.join("last-job.json").exists());
    assert!(registered(&env).is_empty(), "nothing was written");
    assert_eq!(env.mutations(), Vec::<String>::new());

    // The worker gone, the same batch converges and archives the stale job.
    let mirrors = tempfile::tempdir().unwrap();
    let _root = MirrorRoot::set(mirrors.path());
    let (_refreshed, _fake) = record_mirrors();
    env.seed_exec(&live, exec_record(&live, CONTAINER_ID, false, json!(0), 99));
    let results = converge_batch(env.workspace.path(), "alice", &pairs, &|| Ok(()), None);
    assert!(matches!(results[0], Ok(Converged::Present)), "{results:?}");
    assert!(
        results[1..]
            .iter()
            .all(|r| matches!(r, Ok(Converged::Registered))),
        "{results:?}"
    );
    assert!(!env.dir.join("job.json").exists());
    assert!(env.dir.join("last-job.json").exists());
    assert_eq!(registered(&env), &BATCH_REPOS[..2]);
}

#[test]
#[serial]
fn a_refused_binding_in_a_batch_never_blocks_its_valid_siblings() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    let pairs = [
        ("http://forge.example/a/x", "main"),
        (BATCH_REPOS[0], "main"),
        ("https://forge.example/a/b", "develop"),
        (BATCH_REPOS[1], "--upload-pack=x"),
        (BATCH_REPOS[2], "main"),
    ];
    let results = converge_batch(env.workspace.path(), "alice", &pairs, &|| Ok(()), None);
    assert!(message(results[0].as_ref().unwrap_err()).contains("HTTPS"));
    assert!(matches!(results[1], Ok(Converged::Registered)));
    assert!(message(results[2].as_ref().unwrap_err()).contains("already configured with base"));
    assert!(message(results[3].as_ref().unwrap_err()).contains("base"));
    assert!(matches!(results[4], Ok(Converged::Registered)));
    assert_eq!(registered(&env), [BATCH_REPOS[0], BATCH_REPOS[2]]);
    assert_eq!(prepare_execs(&env).len(), 1);
}

/// A transient Docker failure after the registrations are computed must not
/// persist them: the retry registers the batch and refreshes every mirror.
#[test]
#[serial]
fn a_control_failure_leaves_the_batch_unregistered_and_the_retry_completes_it() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    let mirrors = tempfile::tempdir().unwrap();
    let _root = MirrorRoot::set(mirrors.path());
    let (refreshed, _fake) = record_mirrors();
    env.with(|e| e.control_fails_once = true);
    let results = batch(&env, &BATCH_REPOS[..2]);
    assert!(results.iter().all(Result::is_err), "{results:?}");
    assert!(registered(&env).is_empty(), "a failed batch persists nothing");
    assert!(refreshed.borrow().is_empty());

    let results = batch(&env, &BATCH_REPOS[..2]);
    assert!(
        results
            .iter()
            .all(|r| matches!(r, Ok(Converged::Registered))),
        "{results:?}"
    );
    assert_eq!(registered(&env), BATCH_REPOS[..2]);
    let slugs: Vec<String> = BATCH_REPOS[..2]
        .iter()
        .map(|r| identify(r).unwrap().slug)
        .collect();
    assert_eq!(*refreshed.borrow(), slugs);
    // Once complete, the all-present fast path takes over.
    let calls = env.engine().calls.len();
    let results = batch(&env, &BATCH_REPOS[..2]);
    assert!(results.iter().all(|r| matches!(r, Ok(Converged::Present))));
    assert_eq!(env.engine().calls.len(), calls);
}

/// A busy seat classifies once: one roster snapshot serves every missing
/// binding, and the account is resolved once, not per repository.
#[test]
#[serial]
fn a_busy_batch_reads_the_roster_and_resolves_the_account_once() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    env.with(|e| {
        e.processes
            .get_mut(&env.config.container)
            .unwrap()
            .push("codex exec".into());
    });
    lifecycle::ROSTER_LOADS.with(|n| n.set(0));
    CONFIG_LOADS.with(|n| n.set(0));
    let results = batch(&env, &BATCH_REPOS);
    assert!(results
        .iter()
        .all(|r| r.as_ref().unwrap_err().is::<AccountBusy>()));
    assert_eq!(CONFIG_LOADS.with(std::cell::Cell::get), 1);
    assert_eq!(lifecycle::ROSTER_LOADS.with(std::cell::Cell::get), 1);
    assert_eq!(ACCOUNT_LOOKUPS.with(std::cell::Cell::get), 1);
    assert_eq!(env.mutations(), Vec::<String>::new());
}

#[test]
#[serial]
fn interrupted_first_start_resumes_provisioning_and_refreshes_each_mirror() {
    for (fail_before_create, object_mirrors) in
        [(true, false), (false, false), (true, true), (false, true)]
    {
        let env = setup();
        std::fs::remove_file(env.dir.join("workspace.json")).unwrap();
        configure_session(&env, None, &[], object_mirrors);
        let mirrors = tempfile::tempdir().unwrap();
        let _root = MirrorRoot::set(mirrors.path());
        let repos = &BATCH_REPOS[..2];
        if object_mirrors {
            for repo in repos {
                seed_mirror(mirrors.path(), &identify(repo).unwrap().slug);
            }
        }
        let (refreshed, _fake) = record_mirrors();
        env.with(|e| {
            e.provision_fails = fail_before_create;
            e.control_fails_once = !fail_before_create;
        });

        let results = batch(&env, repos);
        let failure = if fail_before_create {
            "provisioning"
        } else {
            "control probe failed"
        };
        assert!(
            results
                .iter()
                .all(|r| r.as_ref().is_err_and(|e| message(e).contains(failure))),
            "{results:?}"
        );
        assert_eq!(env.engine().containers.len(), usize::from(!fail_before_create));
        assert_eq!(recorded(&env).repository, repos[0]);
        assert_eq!(refreshed.borrow().len(), if object_mirrors { repos.len() } else { 0 });

        env.with(|e| e.provision_fails = false);
        // An interrupted creation must use its recorded image even if the
        // session configuration has changed while the seat was down.
        if fail_before_create {
            configure_session(&env, Some(IMAGE), &[], false);
        }
        let results = batch(&env, repos);
        assert!(
            results
                .iter()
                .all(|r| matches!(r, Ok(Converged::Registered))),
            "{results:?}"
        );
        assert_eq!(created_runs(&env).len(), 1);
        assert_eq!(created_runs(&env)[0].image, release());
        assert_eq!(
            *refreshed.borrow(),
            repos
                .iter()
                .map(|url| identify(url).unwrap().slug)
                .collect::<Vec<_>>()
        );

        let calls = env.engine().calls.len();
        let results = batch(&env, repos);
        assert!(results.iter().all(|r| matches!(r, Ok(Converged::Present))));
        assert_eq!(env.engine().calls.len(), calls);
        assert_eq!(refreshed.borrow().len(), 2);
    }
}

#[test]
#[serial]
fn a_replaced_workspace_is_reclassified_under_the_lease_before_registering() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    let checked: Vec<_> = BATCH_REPOS
        .iter()
        .enumerate()
        .map(|(i, &repo)| (i, repo.to_owned(), "main", identify(repo).unwrap()))
        .collect();
    let mut results = [None, None, None];
    CONFIG_LOADS.with(|n| n.set(0));
    lifecycle::classify_and_start(
        env.workspace.path(),
        &env.account,
        &mut results,
        &checked,
        &|| Ok(()),
        None,
        |dir| {
            {
                let _other = lease::Lease::acquire(dir)?;
                let mut replacement = env.config.clone();
                lifecycle::register(
                    env.workspace.path(),
                    &mut replacement,
                    BATCH_REPOS[0],
                    "develop",
                )?;
                lifecycle::register(
                    env.workspace.path(),
                    &mut replacement,
                    BATCH_REPOS[1],
                    "main",
                )?;
                save(&dir.join("workspace.json"), &replacement)?;
            }
            Ok(super::tests::reacquire(dir))
        },
    )
    .unwrap();
    assert_eq!(CONFIG_LOADS.with(std::cell::Cell::get), 2);
    assert!(message(results[0].as_ref().unwrap().as_ref().unwrap_err()).contains("base develop"));
    assert!(matches!(results[1], Some(Ok(Converged::Present))));
    assert!(matches!(results[2], Some(Ok(Converged::Registered))));
    assert_eq!(registered(&env), BATCH_REPOS);
    assert_eq!(recorded(&env).repositories[0].base, "develop");
}

/// #17485: a seat the walk could not reach names the step that failed it.
/// Two causes that both read `error` on the completion line — a container
/// that fails containment validation, and one whose inspect state carries no
/// id though everything else about it is sound — reach the host as two
/// classes, and only the class reaches the seat's span: the reason beside it
/// is the container's own settings and stays in the host log.
#[test]
#[serial]
fn a_seat_the_walk_could_not_reach_names_the_step_that_failed_it() {
    use super::seat_reclaim::{SeatFailure, SeatReclaimReport, SeatSkip};
    use crate::observability::ops::reaper;
    use crate::telemetry::trace::{SpanStatus, STATUS_MESSAGE};

    // Invalid containment: the running seat's labels name another account.
    let containment = {
        let env = setup();
        env.seed_volume();
        env.seed_container(CONTAINER_ID, true);
        env.with(|engine| {
            engine.containers.get_mut(&env.config.container).unwrap()["Config"]["Labels"]
                ["loom.account"] = json!("mallory");
        });
        let mut seats = lifecycle::seat_reclaim_walk(
            env.workspace.path(),
            &super::seat_reclaim::VerbWindows {
                max_age_secs: 3600,
                clone_max_age_secs: 604_800,
                clone_remove_after_secs: 2_592_000,
                grace_secs: 60,
            },
            None,
        );
        assert_eq!(seats.len(), 1, "alice's seat alone");
        assert_eq!(seats[0].account, "alice");
        assert_eq!(seats[0].image.as_deref(), Some(IMAGE), "the image was read before the failure");
        assert!(matches!(
            seats[0].result,
            Err(SeatSkip::Other {
                class: SeatFailure::Containment,
                ..
            })
        ));
        assert!(
            seats[0]
                .result
                .as_ref()
                .unwrap_err()
                .to_string()
                .contains("identity differs"),
            "{:?}",
            seats[0].result
        );
        seats.remove(0)
    };

    // Missing container identity: running, idle, valid in every other
    // respect — and its inspect state carries no `Id`.
    let identity = {
        let env = setup();
        env.seed_volume();
        env.seed_container(CONTAINER_ID, true);
        env.with(|engine| {
            engine
                .containers
                .get_mut(&env.config.container)
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove("Id");
        });
        let mut seats = lifecycle::seat_reclaim_walk(
            env.workspace.path(),
            &super::seat_reclaim::VerbWindows {
                max_age_secs: 3600,
                clone_max_age_secs: 604_800,
                clone_remove_after_secs: 2_592_000,
                grace_secs: 60,
            },
            None,
        );
        assert_eq!(seats.len(), 1);
        assert!(matches!(
            seats[0].result,
            Err(SeatSkip::Other {
                class: SeatFailure::ContainerIdentity,
                ..
            })
        ));
        seats.remove(0)
    };

    // Both in one walk that reached no seat: every span keeps the alert
    // shape, and each says which step failed — and nothing more.
    let report = SeatReclaimReport {
        skipped: None,
        seats: vec![containment.clone(), identity.clone()],
    };
    let ((), captured) = crate::observability::ops::capture::capture(|| {
        reaper::publish_seat_reclaim(
            report
                .seats
                .iter()
                .map(|seat| seat.span_attempt(report.walk_unreachable())),
        );
    });
    assert_eq!(captured.spans.len(), 2);
    let message = "seat reclaim reached no seat: 2 of 2 seat(s) skipped, at least one for a \
                   reason an operator must act on";
    for (span, error) in [
        (&captured.spans[0], "containment"),
        (&captured.spans[1], "container-identity"),
    ] {
        assert_eq!(span.name.as_str(), "loom.seat_reclaim");
        assert_eq!(span.status, SpanStatus::Error, "the walk-level alert stands");
        assert_eq!(span.attributes[STATUS_MESSAGE], message);
        assert_eq!(span.attributes["loom.seat_reclaim.outcome"], "error");
        assert_eq!(span.attributes["loom.seat_reclaim.error"], error);
        assert_eq!(span.clone().bounded().attributes["loom.seat_reclaim.error"], error);
        for private in ["identity differs", "container id unavailable"] {
            assert!(
                span.attributes
                    .values()
                    .all(|value| !value.contains(private)),
                "{private} must stay in the host log: {span:?}"
            );
        }
    }
}

// ------------------------------------------------------------------------
// The admission maintenance turn (#17486)
// ------------------------------------------------------------------------

/// Every `seat-reclaim` exec the fake engine took: its argv and its timeout.
type ReclaimCalls = Rc<RefCell<Vec<(Vec<String>, std::time::Duration)>>>;

/// How a `private-workspace seat-reclaim` exec answers the fake engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reclaim {
    /// The verb ran and freed nothing.
    Answer,
    /// The verb stopped at the budget it was given, and says so.
    Spent,
    /// The session image refuses the invocation.
    Reject,
    /// The exec reaches its deadline before the verb answers.
    Timeout,
}

/// The verb's protocol envelope, `budget_exhausted` as the verb reports it.
fn reclaim_report(spent: bool) -> String {
    json!({
        "protocol": PROTOCOL,
        "outcome": {
            "worktrees_scanned": 0,
            "worktrees_removed": 0,
            "worktrees_failed": 0,
            "preserved": [],
            "bytes": 0,
            "scratch_removed": 0,
            "scratch_scanned": 0,
            "scratch_bytes": 0,
            "budget_exhausted": spent,
        },
    })
    .to_string()
}

/// The engine with every `seat-reclaim` exec answered per `behavior`,
/// recording each such exec's argv and timeout beside the engine's own calls.
fn reclaim_engine(env: &Env, behavior: Reclaim) -> (docker::fake::Guard, ReclaimCalls) {
    let engine = env.engine.clone();
    let seen: ReclaimCalls = Rc::new(RefCell::new(Vec::new()));
    let record = Rc::clone(&seen);
    let guard = docker::fake::install_timed(Box::new(move |args, timeout| {
        if args.first() == Some(&"exec") && args.contains(&"seat-reclaim") {
            engine
                .borrow_mut()
                .calls
                .push(args.iter().map(ToString::to_string).collect());
            record
                .borrow_mut()
                .push((args.iter().map(ToString::to_string).collect(), timeout));
            return match behavior {
                Reclaim::Answer => Ok((true, reclaim_report(false))),
                Reclaim::Spent => Ok((true, reclaim_report(true))),
                Reclaim::Reject => Ok((false, String::new())),
                Reclaim::Timeout => Err(docker_cli::DockerTimedOut {
                    subcommand: "exec".into(),
                    secs: timeout.as_secs(),
                }
                .into()),
            };
        }
        engine
            .borrow_mut()
            .handle(args)
            .map(|stdout| (true, stdout))
    }));
    (guard, seen)
}

/// Every exec the engine took, in order, as one line of argv each.
fn exec_calls(env: &Env) -> Vec<String> {
    env.engine()
        .calls
        .iter()
        .filter(|call| call.first().is_some_and(|first| first == "exec"))
        .map(|call| call.join(" "))
        .collect()
}

/// The `loom.seat_reclaim` spans a capture recorded, and nothing else.
fn seat_spans(spans: &[crate::telemetry::trace::SpanRecord]) -> Vec<String> {
    spans
        .iter()
        .filter(|span| span.name.as_str() == "loom.seat_reclaim")
        .map(|span| {
            format!(
                "{} {}",
                span.attributes["loom.seat_reclaim.trigger"],
                span.attributes["loom.seat_reclaim.outcome"]
            )
        })
        .collect()
}

/// One job admission as the daemon takes it, against `env`'s seat.
fn prepare(root: &Path, config: &Config) -> Result<Option<dispatch::Selection>> {
    dispatch::Selection::prepare_named(
        root,
        config,
        JobKind::Role,
        None,
        "test-maintenance",
        dispatch::ForgeNeed::Any,
    )
}

/// Alice's seat as a job admission finds it, in a workspace that dispatches
/// to it, with the maintenance window (`Some` seconds) configured in the
/// workspace's own config — never in the process environment, which other
/// tests share. `seed` may change the seat before `body` admits a job.
fn admission(window: Option<u64>, seed: impl FnOnce(&Env), body: impl FnOnce(&Env)) {
    use crate::env_test_support::EnvGuard;

    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let _environment = EnvGuard::clear(&[
        "CODEX_HOME",
        "LOOM_CODEX_HOME",
        "LOOM_CODEX_PROFILE",
        "LOOM_CODEX_NO_EXEC",
        "LOOM_CODEX_SESSION_EXEC",
        "LOOM_SPAWN_NO_EXPORT",
        "LOOM_SCRATCH_RECLAIM",
        "LOOM_SCRATCH_RECLAIM_MAINTENANCE_WINDOW_SECS",
        "LOOM_SCRATCH_RECLAIM_MAINTENANCE_MIN_INTERVAL_SECS",
    ]);
    let _probe = EnvGuard::set("LOOM_CODEX_SESSION_PROBE", "0");
    let env = setup();
    let root = env.workspace.path().to_path_buf();
    let git = crate::test_git_helpers::run;
    git(&root, &["init", "-q"]);
    git(&root, &["remote", "add", "origin", &env.config.repository]);
    install_codex_dispatch_manifest(&root);
    super::super::session_lifecycle::mark_session_managed(
        &env.config.profile,
        &env.config.container,
    )
    .unwrap();
    if let Some(secs) = window {
        std::fs::create_dir_all(root.join(".loom")).unwrap();
        std::fs::write(
            root.join(".loom/config.json"),
            json!({"autonomous": {"worktreeReaper": {"scratchReclaim": {
                "maintenanceWindowSecs": secs,
                "maintenanceMinIntervalSecs": 3600,
            }}}})
            .to_string(),
        )
        .unwrap();
    }
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    seed(&env);
    body(&env);
}

/// A private clone on the fake engine and a shared profile in the same
/// inventory, for testing the worker's real Codex selection path.
pub(crate) fn with_mixed_codex_profiles(body: impl FnOnce(&Path)) {
    admission(
        None,
        |_| {},
        |env| {
            let root = env.workspace.path();
            AccountLifecycle::new(root, ProcessCodexRunner)
                .unwrap()
                .import_with_email("host", &env.config.profile.join("auth.json"), None)
                .unwrap();
            body(root);
        },
    );
}

/// AC (#17486): with the setting absent a job admission takes no turn — no
/// exec, no record — and is admitted exactly as before.
#[test]
#[serial]
fn without_the_window_an_admission_takes_no_turn() {
    use super::seat_reclaim::MAINTENANCE_RECORD;

    admission(
        None,
        |_| {},
        |env| {
            let (prepared, captured) = crate::observability::ops::capture::capture(|| {
                prepare(env.workspace.path(), &env.config)
            });
            let selection = prepared.unwrap().expect("the seat is prepared");
            assert!(selection.lease().is_some());
            drop(selection);
            assert!(
                !exec_calls(env)
                    .iter()
                    .any(|call| call.contains("seat-reclaim")),
                "{:?}",
                exec_calls(env)
            );
            assert!(!env.dir.join(MAINTENANCE_RECORD).exists(), "no record");
            assert!(seat_spans(&captured.spans).is_empty(), "no span: the feature is off");
        },
    );
}

/// AC (#17486): a due idle seat gets one bounded turn before the job — the
/// turn's exec precedes the job's preparation, is bounded by the window, and
/// tells the verb its share of it — exports an admission's span, and paces
/// the seat, so the next job inside the interval is admitted without a turn.
#[test]
#[serial]
fn a_due_seat_gets_one_turn_before_the_job_and_none_until_its_interval_passes() {
    use super::seat_reclaim::{BUDGET_ENV, MAINTENANCE_RECORD};
    use crate::observability::ops::capture;

    admission(
        Some(30),
        |_| {},
        |env| {
            let root = env.workspace.path();
            let window = std::time::Duration::from_secs(30);
            let (_guard, seen) = reclaim_engine(env, Reclaim::Answer);

            let admitting = std::time::Instant::now();
            let (prepared, captured) = capture::capture(|| prepare(root, &env.config));
            let admitted_in = admitting.elapsed();
            let selection = prepared.unwrap().expect("admitted after its turn");
            assert!(selection.lease().is_some());
            drop(selection);
            {
                let seen = seen.borrow();
                assert_eq!(seen.len(), 1, "exactly one turn");
                let (argv, timeout) = &seen[0];
                // The lookup before the exec is charged to the window, so
                // the exec gets what remains of it — never more, and never
                // less than the window less all this admission took. That
                // is measured rather than assumed: how long the lookup takes
                // is the runner's business, not this test's (#17640).
                assert!(
                    *timeout <= window && *timeout + admitted_in >= window,
                    "the exec is bounded by the window: {timeout:?}, admitted in {admitted_in:?}"
                );
                let budget = argv
                    .windows(2)
                    .find(|pair| pair[0] == "--env" && pair[1].starts_with(BUDGET_ENV))
                    .map(|pair| pair[1].split('=').nth(1).unwrap().parse::<u128>().unwrap())
                    .expect("the verb is told the share of the window it may work for");
                // The verb reserves two seconds but keeps at least half of
                // the time actually left when the exec starts.
                let remaining_ms = timeout.as_millis();
                assert_eq!(
                    budget,
                    remaining_ms.saturating_sub(2_000).max(remaining_ms / 2),
                    "verb budget for an exec with {timeout:?} remaining"
                );
                assert!(
                    budget <= 28_000,
                    "never more than the window less the 2 s reserve: {budget}"
                );
                assert!(
                    !argv.iter().any(|arg| arg == "--version"),
                    "no compatibility probe: {argv:?}"
                );
            }
            let calls = exec_calls(env);
            let turn = calls
                .iter()
                .position(|call| call.contains("seat-reclaim"))
                .expect("a turn ran");
            let job = calls
                .iter()
                .position(|call| call.contains("prepare"))
                .expect("the job prepared");
            assert!(turn < job, "the turn precedes the job's preparation: {calls:?}");
            assert!(env.dir.join(MAINTENANCE_RECORD).is_file(), "the turn is recorded");
            assert_eq!(seat_spans(&captured.spans), ["admission reclaimed".to_owned()]);

            // Back-to-back: the seat is on its interval, so the next job is not
            // delayed a second time, and the skipped turn is on the record.
            let (prepared, captured) = capture::capture(|| prepare(root, &env.config));
            let selection = prepared.unwrap().expect("admitted without a turn");
            assert!(selection.lease().is_some());
            drop(selection);
            assert_eq!(seen.borrow().len(), 1, "no second turn inside the interval");
            assert_eq!(seat_spans(&captured.spans), ["admission skip(recent)".to_owned()]);
        },
    );
}

/// AC (#17486): a job in flight is never preempted. A seat with a live
/// worker is refused as busy before any turn — the periodic pass's
/// `skip(busy)`, unchanged — and takes its turn only once it is idle and the
/// queued job can follow it.
#[test]
#[serial]
fn a_job_in_flight_is_never_preempted_and_the_queued_job_is_admitted_after_the_turn() {
    let name = container_name("alice");
    let busy = name.clone();
    admission(
        Some(30),
        move |env| env.with(|engine| engine.busy(&busy)),
        |env| {
            let (_guard, seen) = reclaim_engine(env, Reclaim::Answer);
            let error = prepare(env.workspace.path(), &env.config)
                .err()
                .expect("a seat with a job in flight refuses the admission");
            assert!(error.is::<AccountBusy>(), "{error:#}");
            assert!(seen.borrow().is_empty(), "no turn was attempted against a busy seat");
            assert!(
                exec_calls(env).iter().all(|call| !call.contains("prepare")),
                "the live job's seat is not prepared under it"
            );

            // The job finishes; the queued admission takes the turn, then the job.
            env.with(|engine| engine.idle(&name));
            let selection = prepare(env.workspace.path(), &env.config)
                .unwrap()
                .expect("admitted after the turn");
            assert!(selection.lease().is_some());
            drop(selection);
            assert_eq!(seen.borrow().len(), 1);
            let calls = exec_calls(env);
            let turn = calls
                .iter()
                .position(|call| call.contains("seat-reclaim"))
                .unwrap();
            let job = calls
                .iter()
                .position(|call| call.contains("prepare"))
                .unwrap();
            assert!(turn < job, "{calls:?}");
        },
    );
}

/// AC (#17486): a turn that outlasts its window is abandoned and the job is
/// admitted — one exec, bounded by the window, no probe, no retry — with
/// `abandoned` on its span. The verb reports the same token when it stops at
/// the share of the window it was given.
#[test]
#[serial]
fn a_turn_that_outlasts_its_window_is_abandoned_and_the_job_admitted() {
    use crate::observability::ops::capture;

    for (behavior, token) in [
        (Reclaim::Timeout, "abandoned"),
        (Reclaim::Spent, "abandoned"),
    ] {
        admission(
            Some(30),
            |_| {},
            |env| {
                let (guard, seen) = reclaim_engine(env, behavior);
                let (prepared, captured) =
                    capture::capture(|| prepare(env.workspace.path(), &env.config));
                let selection = prepared
                    .unwrap()
                    .expect("the job is admitted after an abandoned turn");
                assert!(selection.lease().is_some());
                drop(selection);
                drop(guard);
                assert_eq!(seen.borrow().len(), 1, "one exec, never a retry");
                assert!(
                    seen.borrow()[0].1 <= std::time::Duration::from_secs(30),
                    "bounded by the window"
                );
                assert!(
                    !exec_calls(env)
                        .iter()
                        .any(|call| call.contains("--version")),
                    "no compatibility probe"
                );
                assert_eq!(
                    seat_spans(&captured.spans),
                    [format!("admission {token}")],
                    "{behavior:?}"
                );
            },
        );
    }
}

/// AC (#17486): the window never admits a job beside a reclaim still at
/// work. A verb that outlasted the killed exec client keeps the seat busy,
/// and the admission is refused exactly like any seat with a live worker.
#[test]
#[serial]
fn a_verb_that_outlived_its_window_keeps_the_seat_busy_until_it_exits() {
    admission(
        Some(30),
        |_| {},
        |env| {
            let engine = env.engine.clone();
            let container = env.config.container.clone();
            let _guard = docker::fake::install_timed(Box::new(move |args, timeout| {
                if args.first() == Some(&"exec") && args.contains(&"seat-reclaim") {
                    // The client is killed at the window; the verb is not.
                    engine
                        .borrow_mut()
                        .processes
                        .get_mut(&container)
                        .unwrap()
                        .push("loom-daemon private-workspace seat-reclaim".into());
                    return Err(docker_cli::DockerTimedOut {
                        subcommand: "exec".into(),
                        secs: timeout.as_secs(),
                    }
                    .into());
                }
                engine
                    .borrow_mut()
                    .handle(args)
                    .map(|stdout| (true, stdout))
            }));
            let error = prepare(env.workspace.path(), &env.config)
                .err()
                .expect("a seat whose reclaim is still running refuses the job");
            assert!(error.is::<AccountBusy>(), "{error:#}");
            assert!(
                exec_calls(env).iter().all(|call| !call.contains("prepare")),
                "no job begins beside the reclaim: {:?}",
                exec_calls(env)
            );
            drop(_guard);
            // A git fork elsewhere can hold the flock microseconds past its
            // release (the #9409 transient `Env::recover` retries), so a bounded
            // retry is what tells a released lease from a leaked one.
            let mut released = false;
            for _ in 0..40 {
                if lease::Lease::acquire(&env.dir).is_ok() {
                    released = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert!(released, "the refused admission released the seat's lease");
        },
    );
}

/// AC (#17486): a stopped seat is never started, exec'd into or removed —
/// not by the periodic pass, whose `skip(stopped)` is unchanged, and not by
/// an admission — with the window on. The volume and the operator's stop
/// stand, and `accounts session recover` stays the only way to act on them.
#[test]
#[serial]
fn a_stopped_seat_is_never_started_executed_into_or_removed_with_the_window_on() {
    use super::seat_reclaim::{Maintenance, SeatSkip};

    let name = container_name("alice");
    let stopped = name.clone();
    admission(
        Some(30),
        move |env| {
            env.with(|engine| {
                engine.processes.remove(&stopped);
            });
            env.seed_container(CONTAINER_ID, false);
        },
        |env| {
            let root = env.workspace.path();
            let maintenance = Maintenance::resolve(root);
            assert!(maintenance.window.is_some(), "the window is on");
            let untouched = |env: &Env| {
                assert!(
                    env.mutations().iter().all(|call| {
                        !(call.starts_with("start")
                            || call.starts_with("rm")
                            || call.starts_with("run")
                            || call.starts_with("volume rm")
                            || call.contains("seat-reclaim"))
                    }),
                    "nothing is started, created, removed or exec'd into: {:?}",
                    env.mutations()
                );
                assert!(
                    env.engine().volumes.contains_key(&env.config.volume),
                    "the volume is retained"
                );
            };

            // Stopped but still listed: no admission, and the pass's own
            // running-and-idle proof turns it away before any exec.
            let (guard, seen) = reclaim_engine(env, Reclaim::Answer);
            let error = prepare(root, &env.config)
                .err()
                .expect("a stopped seat is not admitted");
            assert!(message(&error).contains("not running"), "{error:#}");
            let seats = lifecycle::seat_reclaim_paced(root, &maintenance);
            assert_eq!(seats.len(), 1);
            assert_eq!(seats[0].result.as_ref().unwrap_err(), &SeatSkip::NotIdle);
            drop(guard);
            assert!(seen.borrow().is_empty(), "the verb never entered the stopped seat");
            untouched(env);
            assert_eq!(
                env.engine().containers[&env.config.container]["State"]["Running"],
                false,
                "still stopped"
            );

            // Gone from the engine altogether: `skip(stopped)`, unchanged.
            env.with(|engine| {
                engine.containers.remove(&name);
            });
            let (guard, seen) = reclaim_engine(env, Reclaim::Answer);
            let seats = lifecycle::seat_reclaim_paced(root, &maintenance);
            drop(guard);
            assert_eq!(seats.len(), 1);
            assert_eq!(seats[0].result.as_ref().unwrap_err(), &SeatSkip::Stopped);
            assert!(seen.borrow().is_empty());
            untouched(env);
            assert!(!env.held(), "an unattended pass lifts no hold and sets none");
        },
    );
}

/// #17486: an image that refuses the turn is one `skip(image)` — a single
/// exec, no version probe, no compatibility retry, all of which would outlast
/// the window — and the job is admitted all the same.
#[test]
#[serial]
fn an_image_that_refuses_the_turn_is_one_image_skip_and_the_job_is_admitted() {
    admission(
        Some(30),
        |_| {},
        |env| {
            let (_guard, seen) = reclaim_engine(env, Reclaim::Reject);
            let (prepared, captured) = crate::observability::ops::capture::capture(|| {
                prepare(env.workspace.path(), &env.config)
            });
            let selection = prepared
                .unwrap()
                .expect("the job is admitted without a turn");
            assert!(selection.lease().is_some());
            drop(selection);
            assert_eq!(seen.borrow().len(), 1, "never probed, never retried");
            assert!(!exec_calls(env)
                .iter()
                .any(|call| call.contains("--version")));
            assert_eq!(seat_spans(&captured.spans), ["admission skip(image)".to_owned()]);
        },
    );
}

/// #17486: the pass's own enable switch gates the admission turn too — a
/// configured window with reclaim disabled takes none.
#[test]
#[serial]
fn a_configured_window_with_reclaim_disabled_takes_no_turn() {
    use super::seat_reclaim::Maintenance;

    admission(
        Some(30),
        |_| {},
        |env| {
            // `enabled: false` in the same block as the window.
            let path = env.workspace.path().join(".loom/config.json");
            let mut config: Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            config["autonomous"]["worktreeReaper"]["scratchReclaim"]["enabled"] = json!(false);
            std::fs::write(&path, config.to_string()).unwrap();
            assert!(
                Maintenance::resolve(env.workspace.path()).window.is_none(),
                "reclaim disabled: no window"
            );

            let (_guard, seen) = reclaim_engine(env, Reclaim::Answer);
            let selection = prepare(env.workspace.path(), &env.config)
                .unwrap()
                .expect("admitted");
            assert!(selection.lease().is_some());
            drop(selection);
            assert!(seen.borrow().is_empty(), "no turn while reclaim is disabled");
            assert!(
                !env.dir
                    .join(super::seat_reclaim::MAINTENANCE_RECORD)
                    .exists(),
                "and no record"
            );
        },
    );
}

/// #17486: the seat's record paces both callers. A walk sweeps a due seat
/// once and records it, so the next walk finds `skip(recent)`; an admission's
/// turn paces the walk alike; and with no record and the window off, the walk
/// neither reads nor writes one.
#[test]
#[serial]
fn a_seats_record_paces_the_walk_and_the_admission_alike() {
    use super::seat_reclaim::{Maintenance, SeatSkip, MAINTENANCE_RECORD};

    admission(
        Some(30),
        |_| {},
        |env| {
            let root = env.workspace.path();
            let maintenance = Maintenance::resolve(root);
            let (guard, seen) = reclaim_engine(env, Reclaim::Answer);
            let walk = || lifecycle::seat_reclaim_paced(root, &maintenance);

            assert_eq!(walk()[0].result, Ok(seat_reclaim::SeatReclaimOutcome::default()));
            assert!(env.dir.join(MAINTENANCE_RECORD).is_file(), "the walk records its sweep");
            assert_eq!(walk()[0].result.as_ref().unwrap_err(), &SeatSkip::Recent);
            assert_eq!(seen.borrow().len(), 1, "the second walk does not exec the verb");
            drop(guard);

            // An admission's turn paces the next walk the same way.
            std::fs::remove_file(env.dir.join(MAINTENANCE_RECORD)).unwrap();
            let (_guard, seen) = reclaim_engine(env, Reclaim::Answer);
            let selection = prepare(root, &env.config)
                .unwrap()
                .expect("admitted after a turn");
            drop(selection);
            assert_eq!(walk()[0].result.as_ref().unwrap_err(), &SeatSkip::Recent);
            assert_eq!(seen.borrow().len(), 1, "the admission's turn alone");

            // Unpaced — no record and the window off — the walk is what it was.
            std::fs::remove_file(env.dir.join(MAINTENANCE_RECORD)).unwrap();
            let maintenance = Maintenance {
                window: None,
                ..maintenance
            };
            assert!(lifecycle::seat_reclaim_paced(root, &maintenance)[0]
                .result
                .is_ok());
            assert!(
                !env.dir.join(MAINTENANCE_RECORD).exists(),
                "nothing is recorded for a feature nobody turned on"
            );
        },
    );
}

/// #17486: a read-only probe reserves a seat to answer a question, never to
/// begin a job. It takes no maintenance turn — `roles draw --explain` must
/// not reclaim, nor spend the turn the next job is owed — where the same
/// reservation made for a launch does.
#[test]
#[serial]
fn a_probe_reserves_a_seat_without_taking_a_turn() {
    use super::seat_reclaim::MAINTENANCE_RECORD;
    use crate::observability::ops::capture;

    admission(
        Some(30),
        |_| {},
        |env| {
            let root = env.workspace.path();
            let reserve = |probe: bool| {
                capture::capture(|| {
                    dispatch::Selection::prepare_contained(
                        root,
                        None,
                        JobKind::Role,
                        None,
                        "test-maintenance",
                        "curator",
                        dispatch::ForgeNeed::of_role("curator"),
                        probe,
                    )
                })
            };

            let (_guard, seen) = reclaim_engine(env, Reclaim::Answer);
            let (probed, captured) = reserve(true);
            drop(probed);
            assert!(seen.borrow().is_empty(), "a probe never reclaims");
            assert!(!env.dir.join(MAINTENANCE_RECORD).exists(), "and spends no turn");
            assert!(seat_spans(&captured.spans).is_empty(), "no span: nothing happened");

            let (launched, captured) = reserve(false);
            drop(launched);
            assert_eq!(seen.borrow().len(), 1, "the same reservation for a launch takes its turn");
            assert_eq!(seat_spans(&captured.spans), ["admission reclaimed".to_owned()]);
        },
    );
}

/// #17720: every outcome of a private seat's image roll is exactly one
/// `loom.codex_session.image_rolls` record, carrying both image versions and
/// what the seat kept — and a deferral that stands is one event, not one per
/// pass.
mod image_roll_records {
    use super::*;
    use crate::observability::ops::capture::{capture, Captured};
    use crate::telemetry::ops::MetricName;
    use std::collections::BTreeMap;

    fn release_version() -> &'static str {
        crate::tokens_pool::session_lifecycle::DAEMON_RELEASE_TAG
    }

    /// The one roll record `captured` holds, as its labels.
    fn record_of(captured: &Captured) -> BTreeMap<String, String> {
        let points: Vec<_> = captured
            .metrics
            .iter()
            .filter(|point| point.name == MetricName::CodexSessionImageRolls)
            .collect();
        assert_eq!(points.len(), 1, "exactly one roll record: {:?}", captured.metrics);
        assert_eq!(
            points[0].value,
            crate::telemetry::ops::MetricValue::Int(1),
            "one point per roll attempt"
        );
        points[0].labels.clone()
    }

    fn assert_seat_and_paths(record: &BTreeMap<String, String>) {
        assert_eq!(record["account"], "alice");
        assert_eq!(record["container"], container_name("alice"));
        // Image values are versions: no repository, no path, no credential.
        for value in record.values() {
            assert!(!value.contains('/'), "no path or repository: {value}");
            assert!(!value.contains("auth.json") && !value.contains("fake-secret"));
        }
    }

    fn stale() -> Env {
        let env = setup();
        env.seed_volume();
        env.seed_container_on(CONTAINER_ID, true, LEGACY_LATEST);
        env
    }

    #[test]
    #[serial]
    fn a_rolled_seat_records_both_versions_and_what_it_kept() {
        let env = stale();
        let (result, captured) = capture(|| env.roll_to(&release()));
        assert_eq!(result.unwrap(), Rolled::Recreated);
        let record = record_of(&captured);
        assert_seat_and_paths(&record);
        assert_eq!(record["outcome"], "rolled");
        assert_eq!(record["reason"], "image_roll");
        assert_eq!(record["version"], "latest");
        assert_eq!(record["expected"], release_version());
        assert_eq!(record["volume"], "present");
        assert_eq!(record["profile"], "present");
        assert_eq!(record["credential"], "present");

        // The credential check is real: without `auth.json` it reads absent,
        // although the roll itself succeeded.
        let env = stale();
        std::fs::remove_file(env.config.profile.join("auth.json")).unwrap();
        let (result, captured) = capture(|| env.roll_to(&release()));
        assert_eq!(result.unwrap(), Rolled::Recreated);
        let record = record_of(&captured);
        assert_eq!(record["outcome"], "rolled");
        assert_eq!(record["credential"], "absent");
        assert_eq!(record["volume"], "present");
    }

    #[test]
    #[serial]
    fn a_busy_seat_defers_its_roll_and_the_standing_deferral_is_one_event() {
        let env = stale();
        env.with(|e| {
            e.processes
                .get_mut(&env.config.container)
                .unwrap()
                .push("codex exec".into());
        });
        let (result, captured) = capture(|| env.roll_to(&release()));
        assert!(result.unwrap_err().downcast_ref::<AccountBusy>().is_some());
        let record = record_of(&captured);
        assert_seat_and_paths(&record);
        assert_eq!(record["outcome"], "deferred");
        assert_eq!(record["reason"], "busy");
        assert_eq!(record["version"], "latest");
        assert_eq!(record["expected"], release_version());
        // Read off the untouched, running seat.
        assert_eq!(record["volume"], "present");
        assert_eq!(record["profile"], "present");
        assert_eq!(record["credential"], "present");

        // The next pass finds the same deferral: no new record.
        let (_, again) = capture(|| env.roll_to(&release()).unwrap_err());
        assert!(
            again.metrics.is_empty(),
            "a standing deferral is not a new event: {:?}",
            again.metrics
        );
        // A lease held by a lifecycle command defers before the seat is read:
        // what it keeps is unknown, never present.
        let env = stale();
        let _holder = lease::Lease::acquire(&env.dir).unwrap();
        let (result, captured) = capture(|| env.roll_to(&release()));
        assert!(result.unwrap_err().downcast_ref::<AccountBusy>().is_some());
        let record = record_of(&captured);
        assert_eq!(record["reason"], "busy");
        assert_eq!(record["version"], "unknown");
        assert_eq!(record["volume"], "unknown");
        assert_eq!(record["profile"], "unknown");
        assert_eq!(record["credential"], "unknown");
    }

    #[test]
    #[serial]
    fn an_unobtainable_image_defers_the_roll_once_per_backoff() {
        let env = stale();
        env.with(|e| e.pull_fails = true);
        let (result, captured) = capture(|| env.roll_to(&release()));
        assert!(result
            .unwrap_err()
            .downcast_ref::<ImageUnavailable>()
            .is_some());
        let record = record_of(&captured);
        assert_seat_and_paths(&record);
        assert_eq!(record["outcome"], "deferred");
        assert_eq!(record["reason"], "image_unavailable");
        assert_eq!(record["version"], "latest");
        assert_eq!(record["expected"], release_version());
        assert_eq!(record["volume"], "present");
        // Every later pull attempt of the same pair repeats nothing.
        let (_, again) = capture(|| env.roll_to(&release()).unwrap_err());
        assert!(again.metrics.is_empty(), "{:?}", again.metrics);
    }

    #[test]
    #[serial]
    fn a_failed_replacement_records_whether_the_original_came_back() {
        use ReplacementFailure::{Control, Create, RemoveOriginal, Start};
        for failure in [Create, Start, Control, RemoveOriginal] {
            let env = stale();
            env.with(|e| e.replacement_failure = Some(failure));
            let (result, captured) = capture(|| env.roll_to(&release()));
            assert!(result
                .unwrap_err()
                .is::<super::super::image_roll::RollAttempted>());
            let record = record_of(&captured);
            assert_seat_and_paths(&record);
            assert_eq!(record["outcome"], "failed", "{failure:?}");
            assert_eq!(record["reason"], "replacement_restored", "{failure:?}");
            assert_eq!(record["version"], "latest");
            assert_eq!(record["expected"], release_version());
            // Read off the restored original, not the failed replacement.
            assert_eq!(record["volume"], "present", "{failure:?}");
            assert_eq!(record["profile"], "present", "{failure:?}");
            assert_eq!(record["credential"], "present", "{failure:?}");
        }

        // The rollback fails too: nothing is verified, so nothing reads present.
        let env = stale();
        env.with(|e| {
            e.replacement_failure = Some(Create);
            e.start_dies = true;
        });
        let (result, captured) = capture(|| env.roll_to(&release()));
        let error = result.unwrap_err();
        assert!(format!("{error:#}").contains("rollback failed"), "{error:#}");
        let record = record_of(&captured);
        assert_eq!(record["outcome"], "failed");
        assert_eq!(record["reason"], "rollback_failed");
        assert_eq!(record["volume"], "unknown");
        assert_eq!(record["profile"], "unknown");
        assert_eq!(record["credential"], "unknown");
    }

    #[test]
    #[serial]
    fn a_kept_seat_is_recorded_with_why_it_was_kept() {
        // A recorded override (#14451).
        let env = setup();
        env.seed_volume();
        env.with(|e| e.images.push(DERIVED.into()));
        let mut config = env.config.clone();
        config.session_image = Some(DERIVED.into());
        save(&env.dir.join("workspace.json"), &config).unwrap();
        env.seed_container_on(CONTAINER_ID, true, DERIVED);
        let (result, captured) = capture(|| env.roll_to(&release()));
        assert_eq!(result.unwrap(), Rolled::Kept);
        let record = record_of(&captured);
        assert_seat_and_paths(&record);
        assert_eq!(record["outcome"], "kept");
        assert_eq!(record["reason"], "override_image");
        assert_eq!(
            record["version"],
            "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        );
        assert_eq!(record["expected"], release_version());
        assert_eq!(record["volume"], "present");
        assert_eq!(record["profile"], "present");
        assert_eq!(record["credential"], "present");

        // An image outside the stock repositories.
        let env = setup();
        env.seed_volume();
        env.seed_container(CONTAINER_ID, true);
        let (result, captured) = capture(|| env.roll_to(&release()));
        assert_eq!(result.unwrap(), Rolled::Kept);
        let record = record_of(&captured);
        assert_eq!(record["reason"], "explicit_image");
        assert_eq!(record["version"], "pinned");
        assert_eq!(record["expected"], release_version());

        // A newer release than the target is never downgraded.
        let env = setup();
        env.seed_volume();
        let newer =
            format!("ghcr.io/2amlogic/loom-worker-session:0.20.43@sha256:{}", "a".repeat(64));
        env.seed_container_on(OTHER_ID, true, &newer);
        let (result, captured) =
            capture(|| env.roll_to("ghcr.io/2amlogic/loom-worker-session:0.20.42"));
        assert_eq!(result.unwrap(), Rolled::Kept);
        let record = record_of(&captured);
        assert_eq!(record["reason"], "newer_release");
        assert_eq!(record["version"], "0.20.43");
        assert_eq!(record["expected"], "0.20.42");

        // Nothing to do: no record at all.
        let env = setup();
        env.seed_volume();
        env.seed_container_on(CONTAINER_ID, true, &release());
        let (result, captured) = capture(|| env.roll_to(&release()));
        assert_eq!(result.unwrap(), Rolled::Unchanged);
        assert!(captured.metrics.is_empty());
    }

    #[test]
    #[serial]
    fn an_error_before_the_seat_is_touched_is_a_failed_preflight_record() {
        // A seat that fails validation: recorded once, with the seat intact.
        let env = stale();
        env.with(|e| {
            e.containers.get_mut(&env.config.container).unwrap()["Config"]["Labels"]
                ["loom.account"] = json!("bob");
        });
        let (result, captured) = capture(|| env.roll_to(&release()));
        assert!(result.is_err());
        let record = record_of(&captured);
        assert_eq!(record["outcome"], "failed");
        assert_eq!(record["reason"], "preflight_failed");
        assert_eq!(record["version"], "latest");
        assert_eq!(record["expected"], release_version());
    }

    #[test]
    #[serial]
    fn settling_an_interrupted_roll_is_recorded_both_ways() {
        // The roll died before its replacement: the original is restored.
        let env = stale();
        interrupt_roll(&env, false);
        let (result, captured) = capture(|| env.recover(None));
        assert!(result.unwrap().running);
        let record = record_of(&captured);
        assert_seat_and_paths(&record);
        assert_eq!(record["outcome"], "failed");
        assert_eq!(record["reason"], "interrupted_restored");
        assert_eq!(record["version"], "latest");
        // `recover` does not know what the dead roll was moving to.
        assert_eq!(record["expected"], "unknown");
        assert_eq!(record["volume"], "present");
        assert_eq!(record["profile"], "present");
        assert_eq!(record["credential"], "present");

        // Its verified replacement is committed.
        let env = stale();
        interrupt_roll(&env, true);
        let (result, captured) = capture(|| env.roll_to(&release()));
        assert_eq!(result.unwrap(), Rolled::Unchanged);
        let record = record_of(&captured);
        assert_eq!(record["outcome"], "rolled");
        assert_eq!(record["reason"], "interrupted_finished");
        assert_eq!(record["version"], "latest");
        assert_eq!(record["expected"], release_version());
        assert_eq!(record["volume"], "present");
        assert_eq!(record["profile"], "present");
        assert_eq!(record["credential"], "present");

        // An unverified replacement is discarded and the original restored,
        // then the roll is made afresh: two records, in that order.
        let env = stale();
        interrupt_roll(&env, true);
        env.with(|e| {
            let key = env.config.container.clone();
            e.containers.get_mut(&key).unwrap()["State"]["Running"] = json!(false);
        });
        let (result, captured) = capture(|| env.roll_to(&release()));
        assert_eq!(result.unwrap(), Rolled::Recreated);
        let reasons: Vec<&str> = captured
            .metrics
            .iter()
            .filter(|point| point.name == MetricName::CodexSessionImageRolls)
            .map(|point| point.labels["reason"].as_str())
            .collect();
        assert_eq!(reasons, ["interrupted_restored", "image_roll"]);
    }
}

// ---------------------------------------------------------------------------
// #18060: a seat that refused a repository's clone as dirty is offered it only
// after every other seat.
// ---------------------------------------------------------------------------

const DIRTY: &str = "seat_dirty: private clone/worktree is dirty";
const WALK_REPOSITORY: &str = "https://forge.example/a/b";

/// Three idle seats in the order a walk offers them, nothing remembered.
macro_rules! three_seat_walk {
    ($env:ident, $dirs:ident, $order:ident) => {
        let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
        let _runtime_env = walk_runtime_env();
        let _probe = crate::env_test_support::EnvGuard::set("LOOM_CODEX_SESSION_PROBE", "0");
        let $env = setup();
        let $dirs = walk_env(&$env, 3);
        let (_tokens_dir, _tokens) = token_pool();
        let $order = walk_order(&$env, &WALK_SEATS[..3]);
        for dir in $dirs.values() {
            dirty_seats::forget_all(dir);
        }
    };
}

/// Release a walk's winner, and wait until its lease is free again.
fn release_winner(
    result: Result<Option<dispatch::Selection>>,
    dirs: &BTreeMap<&'static str, PathBuf>,
) -> String {
    let selection = result.unwrap().expect("a seat is selected");
    let name = selection.name.clone();
    drop(selection);
    drop(super::tests::reacquire(&dirs[name.as_str()]));
    name
}

fn remembered(dirs: &BTreeMap<&'static str, PathBuf>, seat: &str) -> bool {
    dirty_seats::remembered(&dirs[seat], WALK_REPOSITORY)
}

fn skip_lines(logs: &[(log::Level, String)]) -> Vec<&str> {
    logs.iter()
        .filter(|(_, line)| line.contains("remembered dirty"))
        .map(|(_, line)| line.as_str())
        .collect()
}

#[test]
#[serial]
fn a_seat_that_was_dirty_is_not_prepared_again_while_another_can_serve() {
    three_seat_walk!(env, dirs, order);
    let (result, tried) = remembering_walk(&env, &[(order[0], DIRTY)]);
    assert_eq!(release_winner(result, &dirs), order[1]);
    assert_eq!(tried, order[..2]);
    assert!(remembered(&dirs, order[0]));

    let mut walk = None;
    let logs = crate::test_log_capture::capture_logs(|| walk = Some(remembering_walk(&env, &[])));
    let (result, tried) = walk.unwrap();
    assert_eq!(release_winner(result, &dirs), order[1], "{} ranks ahead", order[0]);
    assert_eq!(tried, [order[1]]);
    assert_eq!(
        skip_lines(&logs),
        [format!(
            "Codex seat walk for {WALK_REPOSITORY}: skipped 1 seat(s) remembered dirty: {} \
             (#18060)",
            order[0]
        )]
    );

    // The memory is of one repository: for another, the seat keeps its place.
    dirty_seats::forget_all(&dirs[order[0]]);
    dirty_seats::remember(&dirs[order[0]], "https://forge.example/a/other");
    let (result, tried) = remembering_walk(&env, &[]);
    assert_eq!(release_winner(result, &dirs), order[0]);
    assert_eq!(tried, [order[0]]);
}

#[test]
#[serial]
fn remembered_seats_are_still_tried_when_no_other_seat_can_be_prepared() {
    three_seat_walk!(env, dirs, order);
    let all: Vec<_> = order.iter().map(|name| (*name, DIRTY)).collect();
    assert!(remembering_walk(&env, &all).0.is_err());
    assert!(order.iter().all(|seat| remembered(&dirs, seat)));

    // Every seat remembered and still dirty: each is asked and named.
    let mut walk = None;
    let logs = crate::test_log_capture::capture_logs(|| walk = Some(remembering_walk(&env, &all)));
    let (result, mut tried) = walk.unwrap();
    // The second pass offers them in whatever rotation the selector is on.
    tried.sort_unstable();
    let mut seats = order.clone();
    seats.sort_unstable();
    assert_eq!(tried, seats);
    assert_eq!(skip_lines(&logs), Vec::<&str>::new(), "nothing went untried");
    let error = result.err().unwrap();
    assert!(
        !error
            .downcast_ref::<dispatch::NoEligibleSeat>()
            .unwrap()
            .all_busy
    );
    let text = error.to_string();
    assert!(
        text.starts_with("no eligible seat could be prepared (3 of 3 eligible seats idle): "),
        "{text}"
    );

    // One of them is clean by now: it is admitted, and forgotten.
    let (result, tried) = remembering_walk(&env, &all[..2]);
    assert_eq!(release_winner(result, &dirs), order[2]);
    assert_eq!(tried.last(), Some(&order[2]));
    assert!(!remembered(&dirs, order[2]));
    assert!(remembered(&dirs, order[0]));
}

#[test]
#[serial]
fn a_remembered_seat_is_reported_busy_only_when_it_is() {
    three_seat_walk!(env, dirs, order);
    dirty_seats::remember(&dirs[order[0]], WALK_REPOSITORY);
    let others: Vec<_> = order[1..]
        .iter()
        .map(|name| lease::Lease::acquire(&dirs[name]).unwrap())
        .collect();

    // Both other seats busy: the remembered one is idle and is admitted.
    let (result, tried) = remembering_walk(&env, &[]);
    assert_eq!(release_winner(result, &dirs), order[0]);
    assert_eq!(tried, [order[0]]);

    // Still dirty: it is a failure of an idle seat, not a busy pool.
    dirty_seats::remember(&dirs[order[0]], WALK_REPOSITORY);
    let error = remembering_walk(&env, &[(order[0], DIRTY)])
        .0
        .err()
        .unwrap();
    assert!(
        !error
            .downcast_ref::<dispatch::NoEligibleSeat>()
            .unwrap()
            .all_busy
    );
    let text = error.to_string();
    assert!(text.contains("1 of 3 eligible seats idle"), "{text}");
    assert!(text.contains(&format!("{} failed: ", order[0])), "{text}");

    let held_first = super::tests::reacquire(&dirs[order[0]]);
    let error = remembering_walk(&env, &[]).0.err().unwrap();
    assert!(
        error
            .downcast_ref::<dispatch::NoEligibleSeat>()
            .unwrap()
            .all_busy
    );
    drop((others, held_first));
}

#[test]
#[serial]
fn only_a_dirty_refusal_is_remembered() {
    three_seat_walk!(env, dirs, order);
    let held = lease::Lease::acquire(&dirs[order[0]]).unwrap();
    let (result, _) = remembering_walk(&env, &[(order[1], FETCH_FAILED)]);
    assert_eq!(release_winner(result, &dirs), order[2]);
    drop(held);
    assert!(order.iter().all(|seat| !remembered(&dirs, seat)));
}

#[test]
#[serial]
fn a_remembered_seat_returns_to_its_order_on_expiry_or_when_its_job_ends() {
    three_seat_walk!(env, dirs, order);
    let first = &dirs[order[0]];
    let first_is_offered_first = || {
        let (result, tried) = remembering_walk(&env, &[]);
        assert_eq!(release_winner(result, &dirs), order[0]);
        assert_eq!(tried, [order[0]]);
        assert!(!remembered(&dirs, order[0]));
    };

    let stale = std::time::SystemTime::now() - dirty_seats::RETRY_AFTER;
    dirty_seats::remember_at(first, WALK_REPOSITORY, stale);
    first_is_offered_first();

    // A job that ran on the seat for the repository ends.
    dirty_seats::remember(first, WALK_REPOSITORY);
    let lease = super::tests::reacquire(first);
    lease.begin(&stale_job(CONTAINER_ID)).unwrap();
    lease.finish().unwrap();
    drop(lease);
    assert!(!remembered(&dirs, order[0]));
    first_is_offered_first();

    // The job a refused preparation left behind never ran: retiring it, as
    // the seat's next admission or maintenance pass does, changes nothing.
    dirty_seats::remember(first, WALK_REPOSITORY);
    let lease = super::tests::reacquire(first);
    let mut unprepared = stale_job(CONTAINER_ID);
    unprepared.base_revision = String::new();
    lease.begin(&unprepared).unwrap();
    lease.finish().unwrap();
    drop(lease);
    assert!(remembered(&dirs, order[0]));
}

/// A named or pinned account never walks, so the memory does not move it.
#[test]
#[serial]
fn a_pinned_seat_is_prepared_although_remembered() {
    three_seat_walk!(env, dirs, order);
    dirty_seats::remember(&dirs[order[0]], WALK_REPOSITORY);
    let _pin = crate::env_test_support::EnvGuard::set("LOOM_CODEX_PROFILE", order[0]);
    let (result, tried) = remembering_walk(&env, &[]);
    assert_eq!(release_winner(result, &dirs), order[0]);
    assert_eq!(tried, [order[0]]);
}

#[test]
#[serial]
fn a_recovery_that_changes_the_clone_forgets_its_refusal() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    let repository = env.config.repository.clone();
    dirty_seats::remember(&env.dir, &repository);

    recover_session(env.workspace.path(), "alice", RecoverAction::List, None, &[]).unwrap();
    assert!(dirty_seats::remembered(&env.dir, &repository), "a listing changes nothing");

    recover_session(env.workspace.path(), "alice", RecoverAction::Discard, Some(7), &[])
        .unwrap_err();
    assert!(dirty_seats::remembered(&env.dir, &repository), "nothing was discarded");

    let discarded = json!({
        "protocol": PROTOCOL, "recover_checks": RECOVER_CHECKS,
        "outcome": {
            "repository": repository, "cloned": true, "branches": [], "published": [],
            "discarded": ["feature/issue-7"], "ignored": [], "detached": []
        }
    });
    env.with(|e| e.recover_response = Some(discarded.to_string()));
    recover_session(env.workspace.path(), "alice", RecoverAction::Discard, Some(7), &[]).unwrap();
    assert!(!dirty_seats::remembered(&env.dir, &repository));
}

#[test]
fn a_maintenance_turn_that_removed_something_forgets_the_seats_refusals() {
    let dir = tempfile::tempdir().unwrap();
    dirty_seats::remember(dir.path(), WALK_REPOSITORY);
    let mut outcome = super::seat_reclaim::SeatReclaimOutcome::default();
    dirty_seats::maintained(dir.path(), &outcome);
    assert!(dirty_seats::remembered(dir.path(), WALK_REPOSITORY));
    outcome.worktrees_removed = 1;
    dirty_seats::maintained(dir.path(), &outcome);
    assert!(!dirty_seats::remembered(dir.path(), WALK_REPOSITORY));
}
