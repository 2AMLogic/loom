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
    /// The verbatim body for `private-workspace seat-reclaim` execs (#17486);
    /// `None` answers with a report that freed nothing.
    seat_reclaim_response: Option<String>,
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
                let processes = self
                    .processes
                    .get(*container)
                    .or_else(|| {
                        self.find_name(container)
                            .and_then(|name| self.processes.get(&name))
                    })
                    .context("not running")?;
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
                let supported = self
                    .find_name(target)
                    .map(|name| self.sealed_trust.get(&name).copied().unwrap_or(true))
                    .unwrap_or(true);
                Ok(json!({"sealed_trust": supported}).to_string())
            }
            ["exec", id, "loom-daemon", "private-workspace", "seat-reclaim-clock"] => {
                assert_eq!(self.find(id).context("no such container")?["Id"], *id);
                Ok(docker::fake_boot_millis().to_string())
            }
            ["exec", id, "loom-daemon", "private-workspace", "seat-reclaim-clock", "--with-boot-id"] =>
            {
                assert_eq!(self.find(id).context("no such container")?["Id"], *id);
                Ok(json!({"boot_id": docker::TEST_BOOT_ID, "boot_ms": docker::fake_boot_millis()})
                    .to_string())
            }
            ["exec", id, "/usr/bin/mkdir" | "/usr/bin/rm", ..] => {
                assert_eq!(self.find(id).context("no such container")?["Id"], *id);
                Ok(String::new())
            }
            ["exec", rest @ ..] if rest.contains(&"seat-reclaim") => {
                let id = rest[rest
                    .iter()
                    .position(|arg| matches!(*arg, "/bin/sh" | "loom-daemon"))
                    .unwrap()
                    - 1];
                assert_eq!(self.find(id).context("no such container")?["Id"], id);
                Ok(self.seat_reclaim_response.clone().unwrap_or_else(|| {
                    json!({"protocol": PROTOCOL, "outcome": seat_reclaim::SeatReclaimOutcome::default()})
                        .to_string()
                }))
            }
            ["exec", rest @ ..] if rest.contains(&"prepare") => {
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
                Ok(String::new())
            }
            other => bail!("fake Docker: unexpected call {other:?}"),
        }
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
            "--tmpfs" | "--env" | "--network" | "--cap-add" | "--restart" | "--memory"
            | "--memory-swap" => i += 2,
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
        repository: "https://forge.example/a/b".into(),
        base: "main".into(),
        repositories: vec![],
        volume: "loom-codex-workspace-alice".into(),
        profile: profile.clone(),
        gh_config: None,
        gh_gateway: None,
        session_image: None,
        extra_mounts: Vec::new(),
        mirror_binds: Vec::new(),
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
            &Default::default(),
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
    ] {
        assert!(envs.contains(&pinned), "missing cache-volume pin {pinned}: {envs:?}");
    }
    // What it made passes the same validation a reused container must.
    let state = env.engine().containers[&env.config.container].clone();
    docker::validate_settings(&env.config, &state).unwrap();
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
                "protocol": PROTOCOL,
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
        "protocol": PROTOCOL,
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

#[test]
#[serial]
fn session_recover_surfaces_worker_refusals_and_scoped_noops() {
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    // A worker-side refusal surfaces with its message (#14030).
    env.with(|e| {
        e.recover_response = Some(
            json!({"protocol": PROTOCOL, "error": "discard requires an explicit branch scope"})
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
    assert!(message(&error).contains("explicit branch scope"), "{error:#}");

    // A clone that was never materialized reports cloned=false and is
    // skipped; a scoped action that acted nowhere is refused, not silent.
    env.with(|e| {
        e.recover_response = Some(
            json!({
                "protocol": PROTOCOL,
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

#[test]
#[serial]
fn session_recover_refuses_a_non_utf8_name_before_addressing_its_display_twin() {
    use crate::test_git_helpers::{git_out, run};
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let _fork = super::tests::fork_guard();
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    let volume = tempfile::tempdir().unwrap();
    let repo = volume.path().join("repo");
    run(volume.path(), &["init", "-b", "main", "repo"]);
    run(&repo, &["commit", "--allow-empty", "-m", "initial"]);
    let original = volume.path().join(OsStr::from_bytes(b"checkout-\xff"));
    let twin = volume.path().join("checkout-\u{fffd}");
    assert_eq!(original.to_string_lossy(), twin.to_string_lossy());
    for (path, draft) in [(&original, "first"), (&twin, "second")] {
        let result = git_out(
            &repo,
            &[
                "worktree".as_ref(),
                "add".as_ref(),
                "--detach".as_ref(),
                path.as_os_str(),
            ],
        );
        assert!(result.status.success(), "{:?}", result.stderr);
        std::fs::write(path.join("draft"), draft).unwrap();
    }
    let error = session_recover(
        env.workspace.path(),
        "alice",
        RecoverAction::Discard,
        None,
        &[],
        std::slice::from_ref(&original),
    )
    .unwrap_err();
    assert!(error.to_string().contains("not valid UTF-8"), "{error:#}");
    assert!(!env
        .engine()
        .calls
        .iter()
        .any(|args| args.iter().any(|a| a == "recover")));
    assert_eq!(std::fs::read_to_string(original.join("draft")).unwrap(), "first");
    assert_eq!(std::fs::read_to_string(twin.join("draft")).unwrap(), "second");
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
                    json!({"protocol": PROTOCOL, "error": "the main checkout is ineligible"})
                } else {
                    json!({
                        "protocol": PROTOCOL,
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
        docker::setup(CONTAINER_ID).unwrap();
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
            &Default::default(),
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
    let scope = crate::write_scope_test_support::WritableRoot::register(root);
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
            Default::default(),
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
            &Default::default(),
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
    let launch = |mode: &str, order: &[&str]| {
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
            &crate::sweep_registry::step_spawn::StepSpawnRequest::new(7, role),
            None,
        )
    };
    // The same healthy private seat can serve this role in direct mode.
    let direct = launch("direct", &["codex"]).unwrap();
    assert!(direct.selection.unwrap().lease().is_some());
    let before = env.engine().calls.len();

    let fallback = launch("queue", &["codex", "claude"]).unwrap();
    assert_eq!(fallback.admission.admitted.unwrap().runtime, "claude");
    assert!(fallback.selection.is_none());

    // An unlisted, unprovisioned static Claude default must not mask why
    // the only listed runtime was refused.
    std::fs::remove_file(tokens.path().join("fixture.token")).unwrap();
    let check_refused = || {
        let refusal = launch("queue", &["codex"])
            .err()
            .expect("only a private seat");
        assert_eq!(refusal.reason, BROKER_UNAVAILABLE_REASON, "{refusal}");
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
        session_image: None,
        extra_mounts: Vec::new(),
        mirror_binds: Vec::new(),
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

    set_maintenance_window(root, Some(5));
    // `roles draw` names the account it measured, and releases the temporary
    // lease before returning (#14578).
    let doc = role_draw::explain::explain_json(root);
    let codex = &builder_stage_of(&doc)["roleDraw"][0]["candidates"][0];
    assert_eq!(codex["candidate"], "codex");
    assert_eq!(codex["admitted"], true);
    assert_eq!(codex["account"], "bob");
    drop(super::tests::reacquire(&bob.dir));
    assert!(seat_reclaim_execs(&env).is_empty(), "an explanation cannot run reclaim");
    assert!(seat_reclaim::read_maintenance(&bob.dir).unwrap().is_none());

    let mut draw = builder_draw(root);
    let (runtime, _, selection, seat_unavailable) = draw("builder-7".into());
    assert_eq!(runtime, "codex");
    assert_eq!(seat_reclaim_execs(&env).len(), 1, "the dispatch takes the due turn");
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
    let env = setup();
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
    let env = setup();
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
    let env = setup();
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
        &Default::default(),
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
    let env = setup();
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
// The admission-time maintenance turn (#17486): the opt-in, bounded turn a
// job admission takes on a seat the periodic pass keeps finding busy, between
// two jobs and never into one — all through the fake Docker seam.
// ---------------------------------------------------------------------------

/// The `seat-reclaim` execs the engine was asked for, by call index.
fn seat_reclaim_execs(env: &Env) -> Vec<usize> {
    env.engine()
        .calls
        .iter()
        .enumerate()
        .filter(|(_, args)| {
            args.first().is_some_and(|arg| arg == "exec")
                && args.iter().any(|arg| arg == "seat-reclaim")
        })
        .map(|(i, _)| i)
        .collect()
}

/// The index of the first `exec … <verb>` call, if any.
fn exec_of(env: &Env, verb: &str) -> Option<usize> {
    env.engine()
        .calls
        .iter()
        .enumerate()
        .find(|(_, args)| {
            args.first().is_some_and(|arg| arg == "exec") && args.iter().any(|arg| arg == verb)
        })
        .map(|(i, _)| i)
}

/// The indices of every `docker inspect` call, in order.
fn inspects(env: &Env) -> Vec<usize> {
    env.engine()
        .calls
        .iter()
        .enumerate()
        .filter(|(_, args)| args.first().is_some_and(|arg| arg == "inspect"))
        .map(|(i, _)| i)
        .collect()
}

/// Nothing the engine was asked for changes anything: no `exec` into a
/// container, no container or volume created, started, stopped or removed.
fn assert_only_reads(env: &Env, what: &str) {
    let mutating: Vec<String> = env
        .engine()
        .calls
        .iter()
        .filter(|args| {
            let verb = args.first().map(String::as_str);
            let object = args.get(1).map(String::as_str);
            verb.is_some_and(|v| {
                [
                    "exec", "start", "stop", "rm", "run", "rename", "pull", "create", "kill",
                ]
                .contains(&v)
            }) || matches!((verb, object), (Some("volume"), Some("create" | "rm")))
        })
        .map(|args| args.join(" "))
        .collect();
    assert!(mutating.is_empty(), "{what} only looks: {mutating:?}");
}

/// `setup()` made ready for a named admission of alice's seat: a git
/// workspace whose origin is the seat's repository, the codex dispatch
/// manifest, the managed marker, the volume and a running idle container.
fn admitable() -> Env {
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
    env
}

/// The environment a named admission of alice's seat runs in.
fn admission_env() -> (crate::env_test_support::EnvGuard, crate::env_test_support::EnvGuard) {
    let runtime = crate::env_test_support::EnvGuard::clear(&[
        "CODEX_HOME",
        "LOOM_CODEX_HOME",
        "LOOM_CODEX_PROFILE",
        "LOOM_CODEX_NO_EXEC",
        "LOOM_CODEX_SESSION_EXEC",
        "LOOM_MACHINE_CHECKOUT",
        "LOOM_PRIVATE_LEASE_FD",
        "LOOM_RUNTIME",
        "LOOM_SPAWN_NO_EXPORT",
        "LOOM_WORKSPACE",
        crate::scratch_reclaim::SCRATCH_RECLAIM_MAINTENANCE_WINDOW_SECS_ENV,
        crate::scratch_reclaim::SCRATCH_RECLAIM_ENABLE_ENV,
    ])
    .and_set(crate::config_resolver::PRIVATE_DEFAULTS_ENV, Some("".as_ref()));
    let probe = crate::env_test_support::EnvGuard::set("LOOM_CODEX_SESSION_PROBE", "0");
    (runtime, probe)
}

/// `autonomous.worktreeReaper.scratchReclaim.maintenanceWindowSecs` in the
/// workspace's config tier.
fn set_maintenance_window(root: &Path, secs: Option<u64>) {
    let path = root.join(".loom/config.json");
    let mut config: Value = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({})),
        Err(_) => json!({}),
    };
    let block = &mut config["autonomous"]["worktreeReaper"]["scratchReclaim"];
    match secs {
        Some(secs) => block["maintenanceWindowSecs"] = json!(secs),
        None => {
            if let Some(block) = block.as_object_mut() {
                block.remove("maintenanceWindowSecs");
            }
        }
    }
    save(&path, &config).unwrap();
}

/// A named admission of alice's seat, with the #9409 fork transient retried
/// out (see [`Env::recover`]): only the lease's own busy is waited for, never
/// a seat that is busy for a stated reason.
fn admit(env: &Env, owner: &str) -> Result<Option<dispatch::Selection>> {
    let root = env.workspace.path();
    let mut attempt = 0;
    loop {
        match dispatch::Selection::prepare_named(
            root,
            &env.config,
            JobKind::Role,
            None,
            owner,
            dispatch::ForgeNeed::Any,
            &Default::default(),
        ) {
            Err(error)
                if attempt < 20
                    && error.is::<AccountBusy>()
                    && error.to_string().contains("share one exclusive lease") =>
            {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            other => return other,
        }
    }
}

fn maintenance_record(env: &Env) -> Option<super::seat_reclaim::SeatMaintenance> {
    super::seat_reclaim::read_maintenance(&env.dir).unwrap()
}

/// AC #17486: with the setting absent nothing changes. The walk still skips
/// a busy seat `busy` and writes no record; an admission prepares the seat
/// with no turn, no exec and no record.
#[test]
#[serial]
fn without_the_window_an_admission_takes_no_turn_and_a_busy_seat_still_skips_busy() {
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let (_runtime, _probe) = admission_env();
    let env = admitable();
    let root = env.workspace.path();

    let held = lease::Lease::acquire(&env.dir).unwrap();
    let seats = super::lifecycle::seat_reclaim(root, 3_600, 604_800, 2_592_000, 60);
    assert_eq!(seats.len(), 1);
    assert_eq!(seats[0].account, "alice");
    assert_eq!(super::seat_reclaim::seat_outcome(&seats[0].result), "skip(busy)");
    assert!(seat_reclaim_execs(&env).is_empty(), "a busy seat is never driven");
    assert!(maintenance_record(&env).is_none());
    drop(held);

    let selection = admit(&env, "queued-job").unwrap().unwrap();
    assert!(selection.lease().is_some(), "the job is admitted");
    assert!(seat_reclaim_execs(&env).is_empty(), "no turn without the setting");
    assert!(maintenance_record(&env).is_none());
    drop(selection);
    drop(super::tests::reacquire(&env.dir));
}

/// AC #17486: a job in flight is never preempted — its seat's lease refuses
/// the next admission before any Docker call, so the verb never enters a
/// volume a job is using — and the queued job, once the seat is free, is
/// admitted right after exactly one turn.
#[test]
#[serial]
fn a_job_in_flight_is_never_preempted_and_the_queued_job_is_admitted_after_one_turn() {
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let (_runtime, _probe) = admission_env();
    let env = admitable();
    let root = env.workspace.path();
    set_maintenance_window(root, Some(45));

    // The job in flight: it holds the lease and its worker is in the seat.
    let in_flight = lease::Lease::acquire(&env.dir).unwrap();
    let worker = "codex exec --resume job-1";
    env.with(|engine| {
        engine
            .processes
            .get_mut(&env.config.container)
            .unwrap()
            .push(worker.into());
    });
    env.with(|engine| engine.calls.clear());
    let refused = dispatch::Selection::prepare_named(
        root,
        &env.config,
        JobKind::Role,
        None,
        "queued-job",
        dispatch::ForgeNeed::Any,
        &Default::default(),
    )
    .err()
    .expect("a seat with a job in flight refuses the next admission");
    assert!(refused.is::<AccountBusy>(), "{refused:#}");
    assert_only_reads(&env, "the refused admission");
    assert!(seat_reclaim_execs(&env).is_empty(), "the verb never enters a busy seat");
    assert!(
        env.engine().processes[&env.config.container]
            .iter()
            .any(|p| p == worker),
        "the job in flight is left exactly as it was"
    );
    assert!(
        lease::read(&env.dir).unwrap().is_none(),
        "no job was begun behind the one in flight"
    );
    assert!(maintenance_record(&env).is_none());

    // The job ended: the lease is free and the seat is idle again.
    drop(in_flight);
    drop(super::tests::reacquire(&env.dir));
    env.with(|engine| {
        engine
            .processes
            .insert(env.config.container.clone(), idle_processes());
        engine.calls.clear();
    });

    let selection = admit(&env, "queued-job").unwrap().unwrap();
    let lease = selection.lease().expect("the queued job holds the seat");
    assert_eq!(lease.dir, env.dir);
    let job = lease::read(&lease.dir).unwrap().expect("the job began");
    assert_eq!(job.owner, "queued-job");
    let turns = seat_reclaim_execs(&env);
    assert_eq!(turns.len(), 1, "exactly one turn");
    {
        let prepare = exec_of(&env, "prepare").expect("the target was prepared");
        let setup = exec_of(&env, "setup").expect("the target was set up");
        let engine = env.engine();
        let top = engine.calls[..turns[0]]
            .iter()
            .rfind(|args| args[0] == "top")
            .expect("reclaim requires an idle process list first");
        assert_eq!(top[1], job.container_id);
        assert!(turns[0] < prepare && prepare < setup);
        for index in [turns[0], prepare, setup] {
            let exec = &engine.calls[index];
            let target = &exec[exec.iter().position(|arg| arg == "loom-daemon").unwrap() - 1];
            assert_eq!(target, &job.container_id, "wrong container for {exec:?}");
        }
    }
    assert_eq!(maintenance_record(&env).unwrap().last_outcome, "reclaimed");
    assert!(
        lease::Lease::acquire(&env.dir)
            .err()
            .unwrap()
            .is::<AccountBusy>(),
        "the admitted job holds the lease"
    );
    drop(selection);

    // The next job, back to back, is not delayed a second time.
    drop(super::tests::reacquire(&env.dir));
    let next = admit(&env, "next-job").unwrap().unwrap();
    assert_eq!(seat_reclaim_execs(&env).len(), 1, "no turn inside the interval");
    drop(next);
    drop(super::tests::reacquire(&env.dir));
}

#[test]
#[serial]
fn standalone_admission_launches_on_the_container_that_ran_maintenance() {
    use crate::env_test_support::EnvGuard;

    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let (_runtime, _probe) = admission_env();
    let env = admitable();
    let root = env.workspace.path();
    set_maintenance_window(root, Some(45));

    let fixture = tempfile::tempdir().unwrap();
    let files = fixture.path();
    std::fs::write(
        files.join("inspect.json"),
        json!([env.engine().containers[&env.config.container]]).to_string(),
    )
    .unwrap();
    let cli = files.join("docker");
    crate::exec_test_support::write_executable(
        &cli,
        r#"#!/bin/sh
case "$1:$2" in
  inspect:--type)
    printf '%s\n' "$4" > "$LOOM_TEST_JOB_DOCKER/preflight-target"
    exec /bin/cat "$LOOM_TEST_JOB_DOCKER/inspect.json"
    ;;
  exec:-i)
    shift 4
    while [ "$1" = --env ]; do shift 2; done
    printf '%s\n' "$1" > "$LOOM_TEST_JOB_DOCKER/worker-target"
    shift 5
    IFS= read -r heartbeat || exit 97
    printf '\036loom-session-clean:%s\037' "$1" >&2
    ;;
  exec:*)
    printf '%s\n' "$2" > "$LOOM_TEST_JOB_DOCKER/protocol-target"
    printf '%s\n' loom-session-exec-v1
    ;;
  *) exit 99 ;;
esac
"#,
    );
    let _docker = EnvGuard::set(crate::docker_bin::DOCKER_BIN_ENV, &cli)
        .and_set(crate::tokens_pool::session_dispatch_lock::LOCK_DIR_ENV, Some(files.as_os_str()))
        .and_set("LOOM_TEST_JOB_DOCKER", Some(files.as_os_str()));
    let code = run_job(
        root,
        JobArgs {
            name: "alice".into(),
            kind: JobKind::Interactive,
            owner: "operator".into(),
            issue: None,
            branch: None,
            repository: None,
            command: vec!["true".into()],
        },
    )
    .unwrap();
    assert_eq!(code, 0);
    for probe in ["preflight-target", "protocol-target", "worker-target"] {
        assert_eq!(
            std::fs::read_to_string(files.join(probe)).unwrap().trim(),
            CONTAINER_ID,
            "{probe}"
        );
    }
    let turns = seat_reclaim_execs(&env);
    let prepare = exec_of(&env, "prepare").expect("the standalone target was prepared");
    assert_eq!(turns.len(), 1);
    assert!(turns[0] < prepare);
    let engine = env.engine();
    for index in [turns[0], prepare] {
        let exec = &engine.calls[index];
        let target = &exec[exec.iter().position(|arg| arg == "loom-daemon").unwrap() - 1];
        assert_eq!(target, CONTAINER_ID, "wrong container for {exec:?}");
    }
    assert!(lease::read(&env.dir).unwrap().is_none());
}

#[test]
#[serial]
fn an_unnamed_host_launch_cannot_enter_a_seat_during_its_maintenance_turn() {
    use crate::env_test_support::EnvGuard;

    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let (_runtime, _probe) = admission_env();
    let _name = EnvGuard::clear(&["LOOM_ACCOUNT_NAME"]);
    let env = admitable();
    let root = env.workspace.path().to_owned();
    set_maintenance_window(&root, Some(45));

    // Real host preflight and supervisor, backed by the same seat identity as
    // the fake engine used by admission. No Docker exec can escape the fixture.
    let fixture = tempfile::tempdir().unwrap();
    let inspect = fixture.path().join("inspect.json");
    let launched = fixture.path().join("launched");
    std::fs::write(&inspect, json!([env.engine().containers[&env.config.container]]).to_string())
        .unwrap();
    let cli = fixture.path().join("docker");
    crate::exec_test_support::write_executable(
        &cli,
        r#"#!/bin/sh
case "$1:$2" in
  inspect:--type) exec /bin/cat "$LOOM_TEST_FALLBACK_INSPECT" ;;
  exec:-i)
    while [ "$#" -gt 1 ] && [ "$1" != --id ]; do shift; done
    [ "$1" = --id ] || exit 98
    IFS= read -r heartbeat || exit 97
    : > "$LOOM_TEST_FALLBACK_LAUNCHED"
    printf '\036loom-session-clean:%s\037' "$2" >&2
    ;;
  exec:*) printf '%s\n' loom-session-exec-v1 ;;
  *) exit 99 ;;
esac
"#,
    );
    let _docker = EnvGuard::set(crate::docker_bin::DOCKER_BIN_ENV, cli)
        .and_set(
            crate::tokens_pool::session_dispatch_lock::LOCK_DIR_ENV,
            Some(fixture.path().as_os_str()),
        )
        .and_set("LOOM_TEST_FALLBACK_INSPECT", Some(inspect.as_os_str()))
        .and_set("LOOM_TEST_FALLBACK_LAUNCHED", Some(launched.as_os_str()));
    let manual = move |container: &str| {
        transport::run(crate::session_exec::HostArgs {
            owner_pid: None,
            container: container.into(),
            workdir: "/tmp".into(),
            env: vec![format!("LOOM_WORKSPACE={}", root.display())],
            child_env: vec![],
            stderr_file: None,
            codex_stdout_id: None,
            command: vec!["true".into()],
        })
    };
    let attempted = Rc::new(std::cell::Cell::new(false));
    let in_turn = attempted.clone();
    let during_maintenance = manual.clone();
    let engine = env.engine.clone();
    let name = env.config.container.clone();
    let _fake = docker::fake::install(Box::new(move |args| {
        if args.contains(&"seat-reclaim") {
            in_turn.set(true);
            for container in [name.as_str(), CONTAINER_ID] {
                let refused =
                    during_maintenance(container).expect_err("maintenance owns the account lease");
                assert!(refused.is::<AccountBusy>(), "{refused:#}");
            }
        }
        engine.borrow_mut().handle(args)
    }));
    let selected = admit(&env, "admit-with-maintenance").unwrap().unwrap();
    assert!(attempted.get(), "the unnamed launch arrived during reclaim");
    assert!(!launched.exists(), "no supervised exec started during reclaim");
    drop(selected);
    drop(super::tests::reacquire(&env.dir));

    assert_eq!(
        manual(CONTAINER_ID).unwrap(),
        0,
        "the same unnamed launch can use the idle seat"
    );
    assert!(launched.is_file());
    drop(super::tests::reacquire(&env.dir));
}

#[test]
#[serial]
fn a_reclaim_longer_than_its_interval_still_spares_the_following_job() {
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let (_runtime, _probe) = admission_env();
    let env = admitable();
    set_maintenance_window(env.workspace.path(), Some(6));
    let _interval = crate::env_test_support::EnvGuard::set(
        crate::scratch_reclaim::SCRATCH_RECLAIM_MIN_INTERVAL_ENV,
        "1",
    );
    let engine = env.engine.clone();
    let _slow = docker::fake::install(Box::new(move |args| {
        if args.contains(&"seat-reclaim") {
            std::thread::sleep(std::time::Duration::from_millis(1100));
        }
        engine.borrow_mut().handle(args)
    }));
    drop(admit(&env, "slow-turn").unwrap().unwrap());
    let record = maintenance_record(&env).unwrap();
    assert!(record.next_eligible_at_ms.unwrap() >= record.last_turn_at_ms + 2100);
    drop(admit(&env, "following-job").unwrap().unwrap());
    assert_eq!(seat_reclaim_execs(&env).len(), 1);
}

/// The in-container watchdog owns the deadline and destroys the reclaim
/// process tree. When it acknowledges abandonment, the original queued
/// admission re-proves idleness and begins its job in the same window.
#[test]
#[serial]
fn a_turn_that_outlasts_its_window_is_abandoned_and_the_job_admitted() {
    use std::time::{Duration, Instant};
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let (_runtime, _probe) = admission_env();
    let env = admitable();
    let root = env.workspace.path();
    set_maintenance_window(root, Some(1));

    let budgets = Rc::new(RefCell::new(Vec::new()));
    let seen = Rc::clone(&budgets);
    let engine = env.engine.clone();
    let container = env.config.container.clone();
    let _slow = docker::fake::install_timed(Box::new(move |args, timeout| {
        if args.contains(&"seat-reclaim") {
            seen.borrow_mut().push(timeout);
            let deadline: u64 = args
                .windows(2)
                .find(|pair| pair[0] == "--deadline-boot-ms")
                .expect("the in-container watchdog is required")[1]
                .parse()
                .unwrap();
            let remaining =
                Duration::from_millis(deadline.saturating_sub(docker::fake_boot_millis()));
            assert!(remaining > Duration::ZERO && remaining < timeout);
            {
                let mut engine = engine.borrow_mut();
                engine
                    .calls
                    .push(args.iter().map(ToString::to_string).collect());
                engine
                    .processes
                    .get_mut(&container)
                    .unwrap()
                    .push("reclaim worker".into());
            }
            // Model the in-container watchdog (separately tested against a
            // real detached process tree). Its acknowledgement comes only
            // after the worker has been terminated and reaped.
            std::thread::sleep(remaining);
            engine
                .borrow_mut()
                .processes
                .insert(container.clone(), idle_processes());
            return Ok((true, json!({"protocol": PROTOCOL, "abandoned": true}).to_string()));
        }
        engine
            .borrow_mut()
            .handle(args)
            .map(|stdout| (true, stdout))
    }));
    env.with(|engine| engine.calls.clear());

    let started = Instant::now();
    let selection = admit(&env, "queued-job").unwrap().unwrap();
    assert!(selection.lease().is_some(), "the original job is admitted");
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "admission exceeded the window: {:?}",
        started.elapsed()
    );
    assert_eq!(env.engine().processes[&env.config.container], idle_processes());
    assert_eq!(budgets.borrow().len(), 1);
    assert!(budgets.borrow()[0] < Duration::from_secs(1));
    let look = inspects(&env);
    let turn = seat_reclaim_execs(&env)[0];
    let prepare = exec_of(&env, "prepare").unwrap();
    assert_eq!(look.len(), 2, "the seat is inspected again after the abandoned turn");
    assert!(look[0] < turn && turn < look[1] && look[1] < prepare);
    assert_eq!(maintenance_record(&env).unwrap().last_outcome, "abandoned");
    drop(selection);
    drop(_slow);
    drop(super::tests::reacquire(&env.dir));
}

/// Even with a watchdog, loss of the client or an unresponsive container can
/// leave execution unverified. Preserve the idle proof in that exceptional
/// case: no job starts while a reclaim process is still visible.
#[test]
#[serial]
fn an_abandoned_turn_whose_verb_is_still_running_holds_the_seat() {
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let (_runtime, _probe) = admission_env();
    let env = admitable();
    let root = env.workspace.path();
    set_maintenance_window(root, Some(1));

    // While `sweeping` is set a `seat-reclaim` exec leaves its verb behind in
    // the container and hits its deadline; every other call is the engine's.
    const VERB: &str = "loom-daemon private-workspace seat-reclaim";
    let sweeping = Rc::new(std::cell::Cell::new(true));
    let flag = Rc::clone(&sweeping);
    let container = env.config.container.clone();
    let engine = env.engine.clone();
    let _fake = docker::fake::install(Box::new(move |args| {
        if flag.get() && args.contains(&"seat-reclaim") {
            let mut engine = engine.borrow_mut();
            // On the engine's call record, as a driven verb would be.
            engine
                .calls
                .push(args.iter().map(ToString::to_string).collect());
            engine
                .processes
                .get_mut(&container)
                .unwrap()
                .push(VERB.into());
            return Err(docker_cli::DockerTimedOut {
                subcommand: "exec".into(),
                secs: 20,
            }
            .into());
        }
        engine.borrow_mut().handle(args)
    }));
    env.with(|engine| engine.calls.clear());

    let refused = admit(&env, "queued-job")
        .err()
        .expect("a verb still sweeping holds the seat");
    assert!(refused.is::<AccountBusy>(), "{refused:#}");
    assert!(
        message(&refused).contains("idle state is unproven after maintenance"),
        "{refused:#}"
    );
    assert!(exec_of(&env, "prepare").is_none(), "nothing is prepared behind the verb");
    assert!(
        env.engine().processes[&env.config.container]
            .iter()
            .any(|p| p == VERB),
        "the verb is what holds the seat"
    );
    assert!(lease::read(&env.dir).unwrap().is_none(), "no job was begun");
    assert_eq!(maintenance_record(&env).unwrap().last_outcome, "abandoned");

    // The verb exited: the seat is free, and the interval still paces turns.
    sweeping.set(false);
    env.with(|engine| {
        engine
            .processes
            .insert(env.config.container.clone(), idle_processes());
    });
    let selection = admit(&env, "queued-job").unwrap().unwrap();
    assert!(selection.lease().is_some());
    assert_eq!(seat_reclaim_execs(&env).len(), 1, "no second turn inside the interval");
    drop(selection);
    drop(super::tests::reacquire(&env.dir));
}

/// A nonzero exec result also permits a surviving in-container process.
/// Even an image eligible for a compatibility retry cannot be driven again
/// until idleness is proved, and preparation must wait for the proof too.
#[test]
#[serial]
fn a_lost_reclaim_connection_holds_the_seat_before_probe_retry_or_preparation() {
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let (_runtime, _probe) = admission_env();
    let env = admitable();
    set_maintenance_window(env.workspace.path(), Some(1));
    let engine = env.engine.clone();
    let container = env.config.container.clone();
    let _fake = docker::fake::install_timed(Box::new(move |args, _| {
        if args.contains(&"seat-reclaim") {
            let mut engine = engine.borrow_mut();
            engine
                .calls
                .push(args.iter().map(ToString::to_string).collect());
            engine
                .processes
                .get_mut(&container)
                .unwrap()
                .push("reclaim worker".into());
            return Ok((false, String::new()));
        }
        engine
            .borrow_mut()
            .handle(args)
            .map(|stdout| (true, stdout))
    }));
    env.with(|engine| engine.calls.clear());

    let error = admit(&env, "queued-job")
        .err()
        .expect("idle proof must fail");
    assert!(error.is::<AccountBusy>(), "{error:#}");
    assert_eq!(seat_reclaim_execs(&env).len(), 1);
    assert!(exec_of(&env, "--version").is_none(), "no probe behind a live verb");
    assert!(exec_of(&env, "prepare").is_none());
    assert!(lease::read(&env.dir).unwrap().is_none());
    assert_eq!(maintenance_record(&env).unwrap().last_outcome, "skip(not-idle)");
}

#[test]
#[serial]
fn a_stalled_clock_probe_spends_only_the_remaining_window_and_admits_the_job() {
    use std::time::{Duration, Instant};
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let (_runtime, _probe) = admission_env();
    let env = admitable();
    set_maintenance_window(env.workspace.path(), Some(1));
    let engine = env.engine.clone();
    let _fake = docker::fake::install_timed(Box::new(move |args, timeout| {
        if args.ends_with(&["seat-reclaim-clock", "--with-boot-id"]) {
            assert!(timeout < Duration::from_secs(1));
            std::thread::sleep(timeout);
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
    let started = Instant::now();
    let selection = admit(&env, "queued-job").unwrap().unwrap();
    assert!(started.elapsed() < Duration::from_millis(1250), "spent {:?}", started.elapsed());
    assert!(seat_reclaim_execs(&env).is_empty());
    assert!(exec_of(&env, "--version").is_none());
    assert_eq!(maintenance_record(&env).unwrap().last_outcome, "abandoned");
    assert!(exec_of(&env, "prepare").is_some());
    drop(selection);
}

#[test]
#[serial]
fn a_never_started_exec_must_expire_before_admission_or_retry() {
    use std::time::{Duration, Instant};
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let (_runtime, _probe) = admission_env();
    let env = admitable();
    set_maintenance_window(env.workspace.path(), Some(1));
    let engine = env.engine.clone();
    let container = env.config.container.clone();
    let cutoff = Rc::new(std::cell::Cell::new(0u64));
    let worker_cutoff = cutoff.clone();
    let clock_frozen = Rc::new(std::cell::Cell::new(true));
    let freeze = clock_frozen.clone();
    let _fake = docker::fake::install_timed(Box::new(move |args, _| {
        if args.ends_with(&["seat-reclaim-clock", "--with-boot-id"]) {
            return Ok((
                true,
                json!({
                    "boot_id": docker::TEST_BOOT_ID,
                    "boot_ms": if freeze.get() { 1_000_000 } else { 1_005_000 },
                })
                .to_string(),
            ));
        }
        if args.contains(&"seat-reclaim") {
            let expiry = args
                .windows(2)
                .find(|pair| pair[0] == "--deadline-boot-ms")
                .unwrap()[1];
            let boot_id = args
                .windows(2)
                .find(|pair| pair[0] == "--deadline-boot-id")
                .unwrap()[1];
            assert_eq!(boot_id, docker::TEST_BOOT_ID);
            worker_cutoff.set(expiry.parse().unwrap());
            let exec_id = "c".repeat(64);
            let mut engine = engine.borrow_mut();
            engine
                .calls
                .push(args.iter().map(ToString::to_string).collect());
            engine.containers.get_mut(&container).unwrap()["ExecIDs"] = json!([exec_id]);
            engine.execs.insert(
                exec_id,
                json!({
                    "ContainerID": CONTAINER_ID, "Running": false, "Pid": 0, "ExitCode": null
                }),
            );
            return Ok((false, String::new()));
        }
        if args.contains(&"prepare") {
            assert!(!freeze.get(), "an idle snapshot cannot revoke a pending start");
            assert!(worker_cutoff.get() <= 1_005_000);
        }
        engine
            .borrow_mut()
            .handle(args)
            .map(|stdout| (true, stdout))
    }));
    let started = Instant::now();
    assert!(admit(&env, "first").err().unwrap().is::<AccountBusy>());
    assert!(started.elapsed() < Duration::from_millis(1250));
    assert!(cutoff.get() > 1_000_000);
    assert!(exec_of(&env, "prepare").is_none());
    let launch = env.dir.join("seat-maintenance-launch.json");
    let record: Value = serde_json::from_slice(&std::fs::read(&launch).unwrap()).unwrap();
    assert_eq!(record["boot_id"], docker::TEST_BOOT_ID);
    // Even a new admission with maintenance disabled must settle the earlier launch.
    set_maintenance_window(env.workspace.path(), None);
    assert!(admit(&env, "retry").err().unwrap().is::<AccountBusy>());
    assert!(exec_of(&env, "prepare").is_none());
    clock_frozen.set(false);
    let selection = admit(&env, "retry").unwrap().unwrap();
    assert!(exec_of(&env, "prepare").is_some());
    assert!(exec_of(&env, "--version").is_none());
    assert_eq!(seat_reclaim_execs(&env).len(), 1);
    assert!(!launch.exists());
    drop(selection);
}

#[test]
#[serial]
fn a_delayed_periodic_exec_cannot_outlive_its_walk_or_compatibility_retry() {
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let (_runtime, _probe) = admission_env();
    for lose_retry in [false, true] {
        let env = admitable();
        let engine = env.engine.clone();
        let container = env.config.container.clone();
        let state_dir = env.dir.clone();
        let revocation_available = Rc::new(std::cell::Cell::new(false));
        let can_revoke = revocation_available.clone();
        let pending = Rc::new(std::cell::Cell::new(false));
        let delayed = pending.clone();
        let attempts = Rc::new(std::cell::Cell::new(0));
        let issued = attempts.clone();
        let mut last_ticket = String::new();
        let _fake = docker::fake::install_timed(Box::new(move |args, _| {
            if args.get(2) == Some(&"/usr/bin/mkdir") {
                assert_eq!(args[1], CONTAINER_ID);
                let record: Value = serde_json::from_slice(
                    &std::fs::read(state_dir.join("seat-maintenance-launch.json")).unwrap(),
                )
                .unwrap();
                let path =
                    format!("/tmp/.loom-seat-reclaim-{}", record["walk_ticket"].as_str().unwrap());
                assert_ne!(path, last_ticket);
                assert_eq!(args.last(), Some(&path.as_str()));
                last_ticket = path;
            }
            if args.contains(&"seat-reclaim") {
                assert!(args
                    .windows(2)
                    .any(|pair| pair == [last_ticket.as_str(), "loom-daemon"]));
                issued.set(issued.get() + 1);
                if lose_retry && issued.get() == 1 {
                    return Ok((false, String::new()));
                }
                let id = "c".repeat(64);
                let mut engine = engine.borrow_mut();
                engine.containers.get_mut(&container).unwrap()["ExecIDs"] = json!([id]);
                engine.execs.insert(
                    id,
                    json!({
                        "ContainerID": CONTAINER_ID, "Running": false, "Pid": 0, "ExitCode": null
                    }),
                );
                delayed.set(true);
                return Err(anyhow::anyhow!("connection lost after create"));
            }
            if args.contains(&"--version") {
                return Ok((true, "loom-daemon 0.20.59".into()));
            }
            if args.get(2) == Some(&"/usr/bin/rm") {
                assert_eq!(args[1], CONTAINER_ID);
                assert_eq!(args.last(), Some(&last_ticket.as_str()));
                if delayed.get() && !can_revoke.get() {
                    return Err(anyhow::anyhow!("engine unavailable for revocation"));
                }
                delayed.set(false);
            }
            engine.borrow_mut().handle(args).map(|out| (true, out))
        }));
        let seats = super::lifecycle::seat_reclaim(env.workspace.path(), 3600, 604800, 2592000, 60);
        assert!(seats[0].result.is_err());
        assert_eq!(attempts.get(), if lose_retry { 2 } else { 1 });
        assert!(pending.get());
        assert!(admit(&env, "queued").is_err(), "the queued job raced a delayed start");
        assert!(exec_of(&env, "prepare").is_none());
        revocation_available.set(true);
        if lose_retry {
            // The retry may have consumed its ticket just before revocation.
            // Its running process still prevents the job from preparing.
            let id = "c".repeat(64);
            env.with(|engine| engine.execs.get_mut(&id).unwrap()["Running"] = json!(true));
            assert!(admit(&env, "queued").is_err());
            assert!(!pending.get());
            assert!(exec_of(&env, "prepare").is_none());
            env.with(|engine| {
                let exec = engine.execs.get_mut(&id).unwrap();
                exec["Running"] = json!(false);
                exec["ExitCode"] = json!(0);
            });
        }
        let job = admit(&env, "queued").unwrap().unwrap();
        assert!(!pending.get());
        assert!(exec_of(&env, "prepare").is_some());
        assert!(!env.dir.join("seat-maintenance-launch.json").exists());
        drop(job);
    }
}

#[test]
#[serial]
fn a_pending_launch_fences_lifecycle_mutations_but_operator_stop_revokes_it() {
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let (_runtime, _probe) = admission_env();
    let env = admitable();
    register_old(&env, false);
    let launch = env.dir.join("seat-maintenance-launch.json");
    save(
        &launch,
        &json!({
            "container_id": CONTAINER_ID,
            "boot_id": docker::TEST_BOOT_ID,
            "expires_boot_ms": u64::MAX,
        }),
    )
    .unwrap();
    let exec = "c".repeat(64);
    {
        let mut engine = env.engine.borrow_mut();
        engine.containers.get_mut(&env.config.container).unwrap()["ExecIDs"] = json!([exec]);
        engine.execs.insert(
            exec,
            json!({
                "ContainerID": CONTAINER_ID, "Running": false, "Pid": 0, "ExitCode": null,
            }),
        );
    }
    let root = env.workspace.path();
    let errors = [
        start(root, "alice", &env.config.repository, "main", None)
            .err()
            .unwrap(),
        rebind(root, "alice", OLD_URL, NEW_REPO, false).unwrap_err(),
        session_recover(root, "alice", RecoverAction::List, None, &[], &[]).unwrap_err(),
    ];
    for error in errors {
        assert!(
            error.is::<AccountBusy>()
                && message(&error).contains("launch authorization is still live"),
            "{error:#}"
        );
    }
    assert!(exec_of(&env, "prepare").is_none());
    assert!(exec_of(&env, "recover").is_none());
    assert_eq!(rebind_calls(&env), 0);
    assert!(launch.exists());

    stop(root, "alice", false).unwrap();
    start(root, "alice", &env.config.repository, "main", Some(IMAGE)).unwrap();
    assert!(!launch.exists(), "operator replacement proved the old ID absent");
    assert!(exec_of(&env, "prepare").is_some());
}

#[test]
#[serial]
fn settlement_and_the_next_turn_spend_one_admission_window() {
    use std::time::{Duration, Instant};
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let (_runtime, _probe) = admission_env();
    let env = admitable();
    set_maintenance_window(env.workspace.path(), Some(1));
    let launch = env.dir.join("seat-maintenance-launch.json");
    save(
        &launch,
        &json!({
            "container_id": CONTAINER_ID, "boot_id": docker::TEST_BOOT_ID, "expires_boot_ms": 0,
        }),
    )
    .unwrap();
    let engine = env.engine.clone();
    let mut clocks = 0;
    let _fake = docker::fake::install_timed(Box::new(move |args, timeout| {
        if args.contains(&"seat-reclaim-clock") {
            clocks += 1;
            if clocks == 1 {
                std::thread::sleep(Duration::from_millis(800));
            } else {
                assert!(
                    timeout <= Duration::from_millis(200),
                    "probe was granted a fresh window: {timeout:?}"
                );
                std::thread::sleep(timeout);
                return Err(docker_cli::DockerTimedOut {
                    subcommand: "exec".into(),
                    secs: 0,
                }
                .into());
            }
        }
        engine.borrow_mut().handle(args).map(|out| (true, out))
    }));
    let started = Instant::now();
    let selected = admit(&env, "queued-job").unwrap().unwrap();
    assert!(started.elapsed() < Duration::from_millis(1250), "spent {:?}", started.elapsed());
    assert!(selected.lease().is_some());
    assert!(!launch.exists());
    assert!(seat_reclaim_execs(&env).is_empty());
}

fn configure_admission_export(env: &Env, endpoint: &str) {
    let root = env.workspace.path();
    let key = env._root.path().join("test-ingest.key");
    std::fs::write(&key, "fake-test-key").unwrap();
    set_maintenance_window(root, Some(1));
    let path = root.join(".loom/config.json");
    let mut settings: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    settings["observability"] =
        json!({"enabled": true, "exporter": "otlp", "endpoint": endpoint, "ingestKeyFile": key});
    save(&path, &settings).unwrap();
}

/// A direct launcher hands its report off before the journals are complete.
fn wait_for_admission_spans(
    root: &Path,
    expected: usize,
) -> Vec<crate::telemetry::trace::SpanRecord> {
    use crate::telemetry::trace::journal::Journal;
    use std::time::{Duration, Instant};

    let dir = root.join(".loom/logs/trace-context");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let spans: Vec<_> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
            .flat_map(|path| Journal::from_path(path).completed().unwrap())
            .collect();
        if spans.len() >= expected {
            return spans;
        }
        assert!(Instant::now() < deadline, "missing admission spans: {spans:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
#[serial_test::serial]
fn direct_worker_admission_journals_its_spans_without_an_ops_sink() {
    use crate::env_test_support::EnvGuard;
    use crate::observability::ops::capture::without_global_sink;
    use crate::telemetry::trace::SpanName;
    use std::time::{Duration, Instant};

    // Isolate the process-global logger from the rest of the test suite.
    const CHILD: &str = "LOOM_TEST_SLOW_ADMISSION_AUDIT";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tokens_pool::private_workspace::recover_tests::direct_worker_admission_journals_its_spans_without_an_ops_sink", "--nocapture"])
            .env(CHILD, "1")
            .output().unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    seat_reclaim::install_slow_admission_logger();

    let _env_lock = super::super::codex_home_env::lock();
    let (_runtime, _probe) = admission_env();
    let _profile = EnvGuard::set("LOOM_CODEX_PROFILE", "alice");
    let env = admitable();
    let root = env.workspace.path();
    configure_admission_export(&env, "http://127.0.0.1:4318");
    env.with(|engine| {
        engine.seat_reclaim_response = Some(
            json!({"protocol": PROTOCOL, "outcome": seat_reclaim::SeatReclaimOutcome {
                scratch_removed: 1,
                removed: vec![seat_reclaim::RemovedItem {
                    kind: "scratch".into(),
                    path: "cache/doctor-42".into(),
                    branch: None,
                    tip: None,
                    bytes: Some(1),
                }],
                ..Default::default()
            }})
            .to_string(),
        );
    });

    let engine = env.engine.clone();
    let prepared_at = Rc::new(std::cell::Cell::new(None));
    let prepared_at_in_engine = prepared_at.clone();
    let _fake = docker::fake::install_timed(Box::new(move |args, _| {
        let result = engine.borrow_mut().handle(args);
        if args.first() == Some(&"exec") && args.contains(&"prepare") {
            prepared_at_in_engine.set(Some(Instant::now()));
        }
        result.map(|out| (true, out))
    }));
    let selected = without_global_sink(|| {
        dispatch::Selection::prepare_as(
            root,
            "codex",
            None,
            JobKind::Role,
            None,
            "fixture-worker",
            dispatch::ForgeNeed::Any,
        )
    })
    .unwrap()
    .unwrap();
    assert!(selected.lease().is_some());
    let after_prepare = prepared_at
        .get()
        .expect("the engine prepared the worker")
        .elapsed();
    assert!(
        after_prepare < Duration::from_secs(1),
        "return to the launcher waited for the audit sink: {after_prepare:?}"
    );
    let spans = wait_for_admission_spans(root, 4);
    assert_eq!(spans.len(), 4);
    let attempt = spans
        .iter()
        .find(|span| span.name == SpanName::SeatReclaim)
        .unwrap();
    assert_eq!(attempt.attributes["loom.seat_reclaim.trigger"], "admission");
    assert_eq!(attempt.attributes["loom.seat_reclaim.outcome"], "reclaimed");
    let removal = spans
        .iter()
        .find(|span| span.name == SpanName::ReaperRemoval)
        .unwrap();
    assert_eq!(removal.attributes["loom.reaper.removal.path"], "cache/doctor-42");
}

#[test]
#[serial_test::serial]
fn an_admission_with_a_broken_maintenance_record_journals_one_error_and_proceeds() {
    use crate::env_test_support::EnvGuard;
    use crate::observability::ops::capture::without_global_sink;
    use crate::telemetry::trace::SpanName;

    let _env_lock = super::super::codex_home_env::lock();
    let (_runtime, _probe) = admission_env();
    let _profile = EnvGuard::set("LOOM_CODEX_PROFILE", "alice");
    let env = admitable();
    let root = env.workspace.path();
    configure_admission_export(&env, "http://127.0.0.1:4318");
    let record = env.dir.join(seat_reclaim::MAINTENANCE);
    std::fs::write(&record, "{invalid json").unwrap();

    let selected = without_global_sink(|| {
        dispatch::Selection::prepare_as(
            root,
            "codex",
            None,
            JobKind::Role,
            None,
            "fixture-worker",
            dispatch::ForgeNeed::Any,
        )
    })
    .unwrap()
    .unwrap();
    assert!(selected.lease().is_some());
    assert!(exec_of(&env, "prepare").is_some());
    assert!(seat_reclaim_execs(&env).is_empty());
    assert_eq!(std::fs::read_to_string(&record).unwrap(), "{invalid json");

    let spans = wait_for_admission_spans(root, 1);
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].name, SpanName::SeatReclaim);
    assert_eq!(spans[0].attributes["loom.seat_reclaim.trigger"], "admission");
    assert_eq!(spans[0].attributes["loom.seat_reclaim.outcome"], "error");
}

fn admission_trace_spans(receiver: &crate::fleet_dispatch::test_server::TestServer) -> Vec<Value> {
    receiver
        .requests_to("/v1/traces")
        .into_iter()
        .flat_map(|body| body["resourceSpans"].as_array().unwrap().clone())
        .flat_map(|resource| resource["scopeSpans"].as_array().unwrap().clone())
        .flat_map(|scope| scope["spans"].as_array().unwrap().clone())
        .collect()
}

fn assert_reclaimed_admission_span(span: &Value) {
    let attrs = span["attributes"].as_array().unwrap();
    for (key, expected) in [
        ("loom.seat_reclaim.trigger", "admission"),
        ("loom.seat_reclaim.outcome", "reclaimed"),
    ] {
        assert!(
            attrs
                .iter()
                .any(|a| a["key"] == key && a["value"]["stringValue"] == expected),
            "{attrs:?}"
        );
    }
}

#[test]
fn named_session_host_exports_its_admission_span_when_preparation_fails() {
    use crate::env_test_support::EnvGuard;
    use crate::fleet_dispatch::test_server::TestServer;
    use std::sync::mpsc;
    use std::time::Duration;

    const CHILD: &str = "LOOM_TEST_NAMED_SESSION_HOST_EXPORT";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tokens_pool::private_workspace::recover_tests::named_session_host_exports_its_admission_span_when_preparation_fails",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let (_runtime, _probe) = admission_env();
    let _name = EnvGuard::set("LOOM_ACCOUNT_NAME", "alice");
    let _role = EnvGuard::clear(&["LOOM_ROLE"]);
    let env = admitable();
    let (available, checked) = mpsc::channel();
    let seat = env.dir.clone();
    let receiver = TestServer::start(move |_, _| {
        available
            .send(lease::Lease::acquire(&seat).is_ok())
            .unwrap();
        (200, json!({}))
    });
    configure_admission_export(&env, &receiver.url());
    let engine = env.engine.clone();
    let _fake = docker::fake::install(Box::new(move |args| {
        if args.contains(&"prepare") {
            anyhow::bail!("fixture preparation refusal");
        }
        engine.borrow_mut().handle(args)
    }));
    let error = transport::run(crate::session_exec::HostArgs {
        owner_pid: None,
        container: env.config.container.clone(),
        workdir: REPO.into(),
        env: vec![format!("LOOM_WORKSPACE={}", env.workspace.path().display())],
        child_env: vec![],
        stderr_file: None,
        codex_stdout_id: None,
        command: vec!["true".into()],
    })
    .unwrap_err();
    assert!(message(&error).contains("fixture preparation refusal"), "{error:#}");
    assert_eq!(seat_reclaim_execs(&env).len(), 1);
    assert!(checked.recv_timeout(Duration::from_secs(2)).unwrap(), "collector held the seat");
    let spans = admission_trace_spans(&receiver);
    let turns: Vec<_> = spans
        .iter()
        .filter(|span| span["name"] == "loom.seat_reclaim")
        .collect();
    assert_eq!(turns.len(), 1);
    assert_reclaimed_admission_span(turns[0]);
}

/// A fresh process isolates the CLI's global ops sink. Hold the intake lock
/// until the first prepare and the first OTLP response across the next
/// admission. Both turns and all per-item spans must still be delivered.
#[test]
fn standalone_job_exports_its_admission_span_over_otlp() {
    use crate::cli::accounts_session::{handle_session_command, SessionAction};
    use crate::fleet_dispatch::test_server::TestServer;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Mutex,
    };
    use std::time::{Duration, Instant};

    const CHILD: &str = "LOOM_TEST_SESSION_JOB_EXPORT";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tokens_pool::private_workspace::recover_tests::standalone_job_exports_its_admission_span_over_otlp", "--nocapture"])
            .env(CHILD, "1")
            .output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let (_runtime, _probe) = admission_env();
    let mut env = admitable();
    env.config.repository = GITHUB_REPO.into();
    save(&env.dir.join("workspace.json"), &env.config).unwrap();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    let root = env.workspace.path();
    crate::test_git_helpers::run(root, &["remote", "set-url", "origin", GITHUB_REPO]);
    let primary = tempfile::tempdir().unwrap();
    let _writer = writer_env(primary.path());
    let writer = publish_writer(primary.path(), "2999-01-01T00:00:00Z");
    let stub = env._root.path().join("gh-test-token");
    crate::exec_test_support::write_executable(
        &stub,
        format!(
            r#"#!/bin/sh
[ "$1 $2" = "auth token" ] || exit 2
[ "$GH_CONFIG_DIR" = "{}" ] || exit 3
touch "$GH_CONFIG_DIR/lookup-seen"
printf '%s\n' ghs_TESTONLY_admission
"#,
            writer.display()
        ),
    );
    let _gh = crate::env_test_support::EnvGuard::set("LOOM_GH_BIN", &stub);
    let first = AtomicBool::new(true);
    let (available, checked) = mpsc::channel();
    let (respond, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    let seat = env.dir.clone();
    let receiver = TestServer::start(move |_, _| {
        if first.swap(false, Ordering::Relaxed) {
            available
                .send(lease::Lease::acquire(&seat).is_ok())
                .unwrap();
            wait.lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30))
                .unwrap();
        }
        (200, json!({}))
    });
    configure_admission_export(&env, &receiver.url());

    const REMOVALS: usize = 100;
    let removed: Vec<_> = (0..REMOVALS)
        .map(|i| seat_reclaim::RemovedItem {
            kind: "scratch".into(),
            path: format!("cache/doctor-{i}"),
            branch: None,
            tip: None,
            bytes: Some(1),
        })
        .collect();
    env.with(|engine| {
        engine.seat_reclaim_response = Some(
            json!({
                "protocol": PROTOCOL,
                "outcome": seat_reclaim::SeatReclaimOutcome {
                    scratch_scanned: REMOVALS,
                    scratch_removed: REMOVALS,
                    scratch_bytes: REMOVALS as u64,
                    bytes: REMOVALS as u64,
                    removed,
                    ..Default::default()
                }
            })
            .to_string(),
        );
    });
    let intake_path = root.join(".loom/logs/session-job-alice-ops-queue.0.jsonl.lock");
    let intake = crate::fs_util::FileLock::lock_exclusive(&intake_path).unwrap();
    let (prepared, prepare_started) = mpsc::channel();
    let intake_holder = std::thread::spawn(move || {
        let delay = prepare_started.recv_timeout(Duration::from_secs(5));
        drop(intake);
        delay
    });
    let engine = env.engine.clone();
    let mut first_idle: Option<Instant> = None;
    let mut first_prepare = Some(prepared);
    let _fake = docker::fake::install(Box::new(move |args| {
        if args.contains(&"prepare") {
            if let Some(prepared) = first_prepare.take() {
                assert!(
                    prepared.send(first_idle.unwrap().elapsed()).is_ok(),
                    "prepare waited for the audit queue"
                );
            }
            anyhow::bail!("fixture preparation refusal");
        }
        let result = engine.borrow_mut().handle(args);
        if args.contains(&"top") && first_idle.is_none() {
            first_idle = Some(Instant::now());
        }
        result
    }));
    let job = || {
        let args = JobArgs {
            name: "alice".into(),
            kind: JobKind::Interactive,
            owner: "operator".into(),
            issue: None,
            branch: None,
            repository: None,
            command: vec!["true".into()],
        };
        let error = handle_session_command(SessionAction::Job(args), root.into()).unwrap_err();
        assert!(message(&error).contains("fixture preparation refusal"), "{error:#}");
    };
    {
        let _interval = crate::env_test_support::EnvGuard::set(
            crate::scratch_reclaim::SCRATCH_RECLAIM_MIN_INTERVAL_ENV,
            "1",
        );
        job();
    }
    let delay = intake_holder
        .join()
        .unwrap()
        .expect("prepare started with the intake lock held");
    assert!(delay < Duration::from_secs(1), "prepare took {delay:?} after the idle proof");
    assert!(writer.join("lookup-seen").is_file(), "owner-scoped credential lookup ran");
    assert!(checked.recv_timeout(Duration::from_secs(2)).unwrap(), "collector held the seat");
    // The sender still awaits its response. The next CLI must reach job
    // preparation and durably enqueue its own turn.
    job();
    assert_eq!(seat_reclaim_execs(&env).len(), 2);
    respond.send(()).unwrap();
    let export_lock = root.join(".loom/logs/export-session-job-alice-ops-queue.0.lock");
    drop(crate::fs_util::FileLock::lock_exclusive(&export_lock).unwrap());
    job(); // inside the cooldown: retry the queue without a third reclaim
    assert_eq!(seat_reclaim_execs(&env).len(), 2);
    let spans = admission_trace_spans(&receiver);
    assert!(
        spans
            .iter()
            .filter(|span| span["name"] == "invoke github"
                && span["attributes"]
                    .as_array()
                    .is_some_and(|attrs| attrs.iter().any(|a| a["key"] == "github.operation"
                        && a["value"]["stringValue"] == "auth.token")))
            .count()
            >= 5,
        "credential lookup telemetry was delivered"
    );
    let turns: Vec<_> = spans
        .iter()
        .filter(|span| span["name"] == "loom.seat_reclaim")
        .collect();
    assert_eq!(turns.len(), 2);
    assert_ne!(turns[0]["spanId"], turns[1]["spanId"]);
    for span in turns {
        assert_reclaimed_admission_span(span);
    }
    let mut removal_counts = std::collections::BTreeMap::new();
    for span in spans.iter().filter(|span| span["name"] == "reaper.removal") {
        let path = span["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["key"] == "loom.reaper.removal.path")
            .unwrap()["value"]["stringValue"]
            .as_str()
            .unwrap();
        *removal_counts.entry(path).or_insert(0) += 1;
    }
    assert_eq!(removal_counts.len(), REMOVALS);
    for i in 0..REMOVALS {
        assert_eq!(removal_counts.get(format!("cache/doctor-{i}").as_str()), Some(&2));
    }
}

#[test]
#[serial]
fn failed_admission_clock_backs_off_the_probe_but_leaves_the_periodic_walk_due() {
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let (_runtime, _probe) = admission_env();
    let env = admitable();
    set_maintenance_window(env.workspace.path(), Some(1));
    let engine = env.engine.clone();
    let probes = Rc::new(std::cell::Cell::new(0));
    let calls = probes.clone();
    let _fake = docker::fake::install_timed(Box::new(move |args, _| {
        if args.contains(&"seat-reclaim-clock") {
            calls.set(calls.get() + 1);
            return Ok((false, "unrecognized subcommand".into()));
        }
        engine.borrow_mut().handle(args).map(|out| (true, out))
    }));
    for owner in ["first", "second"] {
        let selection = admit(&env, owner).unwrap().unwrap();
        assert!(selection.lease().is_some());
        drop(selection);
        drop(super::tests::reacquire(&env.dir));
    }
    assert_eq!(probes.get(), 1);
    assert!(seat_reclaim_execs(&env).is_empty());
    let seats = super::lifecycle::seat_reclaim(env.workspace.path(), 3600, 604800, 2592000, 60);
    assert!(seats[0].result.is_ok(), "{seats:?}");
    assert_eq!(seat_reclaim_execs(&env).len(), 1);
    assert_eq!(maintenance_record(&env).unwrap().last_outcome, "reclaimed");
}

#[test]
#[serial]
fn a_reboot_settles_the_prior_launch_for_the_same_container_id() {
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let (_runtime, _probe) = admission_env();
    let env = admitable();
    let launch = env.dir.join("seat-maintenance-launch.json");
    save(
        &launch,
        &json!({
            "container_id": CONTAINER_ID,
            "boot_id": docker::TEST_BOOT_ID,
            "expires_boot_ms": 86_400_000,
        }),
    )
    .unwrap();
    let rebooted = Rc::new(std::cell::Cell::new(false));
    let reboot = rebooted.clone();
    let engine = env.engine.clone();
    let _fake = docker::fake::install(Box::new(move |args| {
        if args.ends_with(&["seat-reclaim-clock", "--with-boot-id"]) {
            let (boot_id, boot_ms) = if reboot.get() {
                ("00000000-0000-0000-0000-000000000002", 3_000)
            } else {
                (docker::TEST_BOOT_ID, 86_399_990)
            };
            return Ok(json!({"boot_id": boot_id, "boot_ms": boot_ms}).to_string());
        }
        engine.borrow_mut().handle(args)
    }));

    let error = admit(&env, "queued-job").err().unwrap();
    assert!(error.is::<AccountBusy>(), "{error:#}");
    assert!(launch.exists());
    assert!(exec_of(&env, "prepare").is_none());

    // The reboot resets uptime and restarts the existing Docker container.
    rebooted.set(true);
    env.with(|engine| {
        engine
            .processes
            .get_mut(&env.config.container)
            .unwrap()
            .push("another seat process".into());
    });
    let error = admit(&env, "queued-job").err().unwrap();
    assert!(error.is::<AccountBusy>(), "{error:#}");
    assert!(launch.exists(), "the restarted seat must still prove it is idle");
    assert!(exec_of(&env, "prepare").is_none());

    env.with(|engine| {
        engine
            .processes
            .insert(env.config.container.clone(), idle_processes());
    });
    let selection = admit(&env, "queued-job").unwrap().unwrap();
    assert!(selection.lease().is_some());
    assert!(!launch.exists());
    assert!(exec_of(&env, "prepare").is_some());
    assert!(seat_reclaim_execs(&env).is_empty());
}

#[test]
#[serial]
fn an_unsettled_legacy_launch_reports_a_clock_probe_timeout() {
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let (_runtime, _probe) = admission_env();
    let env = admitable();
    let launch = env.dir.join("seat-maintenance-launch.json");
    save(&launch, &json!({"container_id": CONTAINER_ID, "expires_boot_ms": 86_400_000})).unwrap();
    let stalled = Rc::new(std::cell::Cell::new(true));
    let stall = stalled.clone();
    let engine = env.engine.clone();
    let _fake = docker::fake::install(Box::new(move |args| {
        if args.ends_with(&["private-workspace", "seat-reclaim-clock"]) {
            if stall.get() {
                return Err(docker_cli::DockerTimedOut {
                    subcommand: "exec".into(),
                    secs: 1,
                }
                .into());
            }
            return Ok("86400010".into());
        }
        engine.borrow_mut().handle(args)
    }));

    let error = admit(&env, "queued-job").err().unwrap();
    assert!(error.is::<AccountBusy>(), "{error:#}");
    assert!(error.to_string().contains("Docker timed out settling"), "{error:#}");
    assert!(launch.exists());
    assert!(exec_of(&env, "prepare").is_none());

    stalled.set(false);
    assert!(admit(&env, "queued-job")
        .unwrap()
        .unwrap()
        .lease()
        .is_some());
    assert!(!launch.exists());
}

#[test]
#[serial]
fn a_same_name_replacement_cannot_receive_the_reclaim_exec() {
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let (_runtime, _probe) = admission_env();
    let env = admitable();
    set_maintenance_window(env.workspace.path(), Some(1));
    let engine = env.engine.clone();
    let container = env.config.container.clone();
    let _fake = docker::fake::install_timed(Box::new(move |args, _| {
        let mut engine = engine.borrow_mut();
        if args.contains(&"seat-reclaim") {
            let daemon = args.iter().position(|arg| *arg == "loom-daemon").unwrap();
            assert_eq!(args[daemon - 1], CONTAINER_ID);
            engine.containers.get_mut(&container).unwrap()["Id"] = json!(OTHER_ID);
            engine
                .calls
                .push(args.iter().map(ToString::to_string).collect());
            return Ok((false, String::new()));
        }
        engine.handle(args).map(|stdout| (true, stdout))
    }));
    assert!(admit(&env, "queued-job").err().unwrap().is::<AccountBusy>());
    assert_eq!(seat_reclaim_execs(&env).len(), 1);
    assert!(exec_of(&env, "prepare").is_none());
}

#[test]
#[serial]
fn two_admissions_skip_maintenance_if_the_seat_record_cannot_be_read() {
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let (_runtime, _probe) = admission_env();
    let env = admitable();
    set_maintenance_window(env.workspace.path(), Some(1));
    let record = env.dir.join(seat_reclaim::MAINTENANCE);
    std::fs::create_dir(&record).unwrap();
    for owner in ["first", "second"] {
        let selection = admit(&env, owner).unwrap().unwrap();
        assert_eq!(lease::read(&env.dir).unwrap().unwrap().owner, owner);
        drop(selection);
        drop(super::tests::reacquire(&env.dir));
    }
    assert!(seat_reclaim_execs(&env).is_empty());
    assert!(record.is_dir());
}

/// An unpinned admission that passes over an unverified seat must not
/// grant a second seat another full maintenance window.
#[test]
#[serial]
fn an_unpinned_admission_shares_its_window_across_seats() {
    use std::time::{Duration, Instant};
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let (_runtime, _probe) = admission_env();
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    let bob = builder_draw_env(&env, true);
    let root = env.workspace.path();
    set_maintenance_window(root, Some(1));

    let first = Rc::new(RefCell::new(None::<String>));
    let attempted = Rc::clone(&first);
    let engine = env.engine.clone();
    let _fake = docker::fake::install_timed(Box::new(move |args, timeout| {
        if args.contains(&"seat-reclaim") {
            let container = args
                .iter()
                .position(|arg| *arg == "loom-daemon")
                .map(|index| args[index - 1].to_owned())
                .expect("maintenance addresses a seat");
            assert!(attempted.borrow().is_none(), "a second maintenance turn was started");
            *attempted.borrow_mut() = Some(container);
            engine
                .borrow_mut()
                .calls
                .push(args.iter().map(ToString::to_string).collect());
            std::thread::sleep(timeout);
            return Err(docker_cli::DockerTimedOut {
                subcommand: "exec".into(),
                secs: timeout.as_secs(),
            }
            .into());
        }
        if args.first() == Some(&"inspect") && attempted.borrow().as_deref() == args.get(1).copied()
        {
            // The post-turn proof consumes all remaining time. Do not hold
            // a fresh window against the next candidate.
            std::thread::sleep(timeout);
            return Err(docker_cli::DockerTimedOut {
                subcommand: "inspect".into(),
                secs: timeout.as_secs(),
            }
            .into());
        }
        engine
            .borrow_mut()
            .handle(args)
            .map(|stdout| (true, stdout))
    }));
    let started = Instant::now();
    let selected = dispatch::Selection::prepare_idle(
        root,
        None,
        JobKind::Role,
        None,
        "unpinned",
        "curator",
        dispatch::ForgeNeed::Any,
        None,
        &Default::default(),
    )
    .unwrap()
    .unwrap();
    let first_seat = first.borrow();
    assert!(first_seat.is_some(), "the first candidate took its turn");
    let selected_container = container_name(&selected.name);
    assert_ne!(
        first_seat.as_deref().unwrap(),
        env.engine().containers[&selected_container]["Id"]
            .as_str()
            .unwrap()
    );
    assert_eq!(seat_reclaim_execs(&env).len(), 1);
    assert!(started.elapsed() < Duration::from_secs(3), "spent {:?}", started.elapsed());
    drop(selected);
    drop(super::tests::reacquire(&env.dir));
    drop(super::tests::reacquire(&bob.dir));
}

#[test]
#[serial]
fn unpinned_settlement_shares_one_deadline_even_with_optional_maintenance_off() {
    use std::time::Duration;
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let (_runtime, _probe) = admission_env();
    let env = setup();
    env.seed_volume();
    env.seed_container(CONTAINER_ID, true);
    let bob = builder_draw_env(&env, true);
    let root = env.workspace.path();
    for (dir, id) in [(&env.dir, CONTAINER_ID), (&bob.dir, OTHER_ID)] {
        save(
            &dir.join("seat-maintenance-launch.json"),
            &json!({
                "container_id": id, "boot_id": docker::TEST_BOOT_ID, "expires_boot_ms": u64::MAX,
            }),
        )
        .unwrap();
    }
    for window in [Some(1), None] {
        set_maintenance_window(root, window);
        let clocks = Rc::new(std::cell::Cell::new(0));
        let observed = Rc::clone(&clocks);
        let engine = env.engine.clone();
        let _fake = docker::fake::install_timed(Box::new(move |args, timeout| {
            if args.contains(&"seat-reclaim-clock") {
                observed.set(observed.get() + 1);
                if observed.get() == 1 {
                    std::thread::sleep(Duration::from_millis(650));
                } else {
                    assert!(
                        timeout <= Duration::from_millis(350),
                        "fresh settlement budget: {timeout:?}"
                    );
                }
            }
            engine.borrow_mut().handle(args).map(|out| (true, out))
        }));
        let refused = dispatch::Selection::prepare_idle(
            root,
            None,
            JobKind::Role,
            None,
            "unpinned",
            "curator",
            dispatch::ForgeNeed::Any,
            None,
            &Default::default(),
        )
        .err()
        .expect("both seats have a live authorization");
        assert_eq!(refused.to_string(), dispatch::NO_IDLE_SEAT);
        assert_eq!(clocks.get(), 2);
        assert!(exec_of(&env, "prepare").is_none());
        assert!(env.dir.join("seat-maintenance-launch.json").exists());
        assert!(bob.dir.join("seat-maintenance-launch.json").exists());
    }
}

/// The master reclaim switch wins in both config and environment even
/// when the admission window is explicitly enabled.
#[test]
#[serial]
fn a_configured_window_cannot_override_disabled_reclaim() {
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let (_runtime, _probe) = admission_env();
    let env = admitable();
    let root = env.workspace.path();
    set_maintenance_window(root, Some(5));
    let path = root.join(".loom/config.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config["autonomous"]["worktreeReaper"]["scratchReclaim"]["enabled"] = json!(false);
    save(&path, &config).unwrap();
    let selection = admit(&env, "config-disabled").unwrap().unwrap();
    assert!(seat_reclaim_execs(&env).is_empty());
    assert!(maintenance_record(&env).is_none());
    drop(selection);
    drop(super::tests::reacquire(&env.dir));

    config["autonomous"]["worktreeReaper"]["scratchReclaim"]["enabled"] = json!(true);
    save(&path, &config).unwrap();
    let _disabled = crate::env_test_support::EnvGuard::set(
        crate::scratch_reclaim::SCRATCH_RECLAIM_ENABLE_ENV,
        "0",
    );
    let selection = admit(&env, "env-disabled").unwrap().unwrap();
    assert!(seat_reclaim_execs(&env).is_empty());
    assert!(maintenance_record(&env).is_none());
    drop(selection);
    drop(super::tests::reacquire(&env.dir));
}

#[test]
#[serial]
fn an_admission_turn_spares_the_next_walk_inside_the_interval() {
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let (_runtime, _probe) = admission_env();
    let env = admitable();
    let root = env.workspace.path();
    set_maintenance_window(root, Some(20));
    let selection = admit(&env, "queued-job").unwrap().unwrap();
    assert_eq!(seat_reclaim_execs(&env).len(), 1);
    let record = maintenance_record(&env).unwrap();
    drop(selection);
    drop(super::tests::reacquire(&env.dir));

    let walk_workspace = tempfile::tempdir().unwrap();
    let walk =
        || super::lifecycle::seat_reclaim(walk_workspace.path(), 3_600, 604_800, 2_592_000, 60);
    let seats = walk();
    assert_eq!(super::seat_reclaim::seat_outcome(&seats[0].result), "skip(recent)");
    assert_eq!(seat_reclaim_execs(&env).len(), 1);
    assert_eq!(maintenance_record(&env).unwrap(), record);

    let mut aged = record;
    aged.last_turn_at_ms -= 3_600_000;
    aged.next_eligible_at_ms = aged.next_eligible_at_ms.map(|at| at - 3_600_000);
    save(&env.dir.join(super::seat_reclaim::MAINTENANCE), &aged).unwrap();
    assert!(walk()[0].result.is_ok());
    assert_eq!(seat_reclaim_execs(&env).len(), 2);
}

/// AC #17486 (ruling `bounded`): stopped-seat maintenance stays
/// operator-triggered. With the window on, the periodic pass still skips an
/// operator-stopped seat `skip(stopped)` and a present-but-exited one
/// `skip(not-idle)` without a single exec, start or removal, the volume is
/// retained, and an admission of that seat is refused before any turn.
#[test]
#[serial]
fn a_stopped_seat_is_never_started_executed_into_or_removed_with_the_window_on() {
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let (_runtime, _probe) = admission_env();
    let env = admitable();
    let root = env.workspace.path();
    set_maintenance_window(root, Some(45));

    // An operator stop — the one path that acts on a stopped seat — leaves no
    // container, the volume retained and the account held.
    let status = stop(root, "alice", false).unwrap();
    assert!(!status.running);
    assert!(env.held());
    for (state, skip, refusal) in [
        ("operator-stopped", "skip(stopped)", "container stopped or missing"),
        ("present but exited", "skip(not-idle)", "not running"),
    ] {
        if state == "present but exited" {
            env.seed_container(CONTAINER_ID, false);
        }
        env.with(|engine| engine.calls.clear());
        let seats = super::lifecycle::seat_reclaim(root, 3_600, 604_800, 2_592_000, 60);
        assert_eq!(seats.len(), 1, "{state}");
        assert_eq!(
            super::seat_reclaim::seat_outcome(&seats[0].result),
            skip,
            "{state}: {:?}",
            seats[0].result
        );
        let refused = dispatch::Selection::prepare_named(
            root,
            &env.config,
            JobKind::Role,
            None,
            "queued-job",
            dispatch::ForgeNeed::Any,
            &Default::default(),
        )
        .err()
        .expect("a stopped seat refuses the admission");
        assert!(message(&refused).contains(refusal), "{state}: {refused:#}");
        assert_only_reads(&env, state);
        assert!(
            env.engine().volumes.contains_key(&env.config.volume),
            "{state}: the volume is retained"
        );
        assert!(maintenance_record(&env).is_none(), "{state}: never driven, never recorded");
        assert!(lease::read(&env.dir).unwrap().is_none(), "{state}");
    }
    assert!(env.held(), "neither path lifted the operator's hold");
}

/// AC #17486: the periodic pass counts as the seat's turn. A walk that
/// reached the seat records it, so the job admitted right after is not
/// delayed for a second turn, even when that walk used the default window.
#[test]
#[serial]
fn a_walk_that_reached_the_seat_spares_the_next_admission_its_turn() {
    let _codex_home_lock = crate::tokens_pool::codex_home_env::lock();
    let (_runtime, _probe) = admission_env();
    let env = admitable();
    let root = env.workspace.path();
    let walk = || super::lifecycle::seat_reclaim(root, 3_600, 604_800, 2_592_000, 60);

    let seats = walk();
    assert_eq!(seats.len(), 1);
    assert!(seats[0].result.is_ok(), "{:?}", seats[0].result);
    assert_eq!(seat_reclaim_execs(&env).len(), 1);
    assert_eq!(maintenance_record(&env).unwrap().last_outcome, "reclaimed");
    set_maintenance_window(root, Some(45));
    let walked = seat_reclaim_execs(&env).len();
    assert_eq!(walked, 1, "one verb per walk");

    let selection = admit(&env, "queued-job").unwrap().unwrap();
    assert!(selection.lease().is_some());
    assert_eq!(
        seat_reclaim_execs(&env).len(),
        walked,
        "the admission takes no turn of its own right after a walk"
    );
    drop(selection);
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
