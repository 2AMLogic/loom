//! Repository-transfer regressions (#14158), run by the existing Rust CI suite.
//! Reuse the native audit's parser/evaluator; no production command or shell
//! checker is needed to pin the behavior of this repository's five guards.

use super::expr::{self, Context, Truth, Value};
use super::yaml::{self, Node};

const CANONICAL: &str = "2AMLogic/loom";
const FORMER: &str = "rjwalters/loom";
const TAG: &str = "v0.19.1311";

fn workflows() -> (Node, Node) {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap();
    let read = |name| yaml::parse(&std::fs::read_to_string(root.join(name)).unwrap()).unwrap();
    (read(".github/workflows/ci.yml"), read(".github/workflows/release.yml"))
}

fn at<'a>(node: &'a Node, path: &[&str]) -> &'a Node {
    path.iter()
        .fold(node, |n, key| n.get(key).unwrap_or_else(|| panic!("missing {key}")))
}

fn push_step(job: &Node) -> &Node {
    let steps: Vec<_> = at(job, &["steps"])
        .items()
        .iter()
        .filter(|step| {
            step.get("with")
                .and_then(|with| with.get("push"))
                .and_then(Node::as_str)
                == Some("true")
        })
        .collect();
    assert_eq!(steps.len(), 1, "each image job has one publishing step");
    steps[0]
}

fn guards(ci: &Node, release: &Node) -> Vec<(&'static str, String)> {
    let mut guards = vec![
        ("worker-buildcache", at(ci, &["jobs", "worker-buildcache", "if"])),
        (
            "release-stamp",
            at(release, &["jobs", "build-daemon", "env", "LOOM_RELEASE_BUILD_TAG"]),
        ),
    ];
    for job in [
        "build-worker-image",
        "build-session-image",
        "build-native-image",
    ] {
        guards.push((job, at(push_step(at(release, &["jobs", job])), &["if"])));
    }
    guards
        .into_iter()
        .map(|(id, condition)| (id, condition.as_str().unwrap().into()))
        .collect()
}

struct Scenario<'a> {
    repo: &'a str,
    event: &'a str,
    git_ref: &'a str,
    publish: &'a str,
    build: &'a str,
    changes: &'a str,
    docker: &'a str,
}

impl Default for Scenario<'_> {
    fn default() -> Self {
        Self {
            repo: CANONICAL,
            event: "push",
            git_ref: "refs/heads/main",
            publish: "true",
            build: "success",
            changes: "success",
            docker: "true",
        }
    }
}

impl Context for Scenario<'_> {
    fn lookup(&self, path: &[String]) -> Value {
        Value::Str(
            match path.join(".").as_str() {
                "github.repository" => self.repo,
                "github.event_name" => self.event,
                "github.ref" => self.git_ref,
                "needs.resolve.outputs.publish" => self.publish,
                "needs.resolve.outputs.tag" => TAG,
                "needs.release-build.result" => self.build,
                "needs.changes.result" => self.changes,
                "needs.changes.outputs.docker" => self.docker,
                _ => return Value::Unknown,
            }
            .into(),
        )
    }
}

fn eval(condition: &str, scenario: &Scenario<'_>) -> Value {
    expr::parse_condition(condition).unwrap().eval(scenario)
}

fn canonical_rejections(guards: &[(&'static str, String)]) -> Vec<&'static str> {
    guards
        .iter()
        .filter_map(|(id, condition)| {
            (eval(condition, &Scenario::default()).truth() != Truth::True).then_some(*id)
        })
        .collect()
}

#[test]
fn workflow_only_changes_select_the_native_regression_suite() {
    let (ci, _) = workflows();
    let filters = yaml::parse(
        at(&ci, &["jobs", "changes", "env", "PR_PATH_FILTERS"])
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let backend: Vec<_> = at(&filters, &["backend"])
        .items()
        .iter()
        .filter_map(Node::as_str)
        .collect();
    for workflow in [".github/workflows/ci.yml", ".github/workflows/release.yml"] {
        assert!(backend.contains(&workflow), "{workflow} must run the native guard tests");
    }
}

/// #16316. The two compile-only Rust jobs gate on `rust`, which carries no
/// `defaults/**`, so a defaults-only PR skips them; `backend-tests` keeps
/// `backend`, which still carries it because the unit tests embed and read
/// it. `rust` may carry nothing `backend` lacks except the two Cargo-side
/// inputs no group had before, so a PR that lints still tests.
#[test]
fn compile_only_rust_jobs_gate_on_rust_and_unit_tests_keep_backend() {
    let (ci, _) = workflows();
    let ci = &ci;
    let gate = |job: &str| at(ci, &["jobs", job, "if"]).as_str().unwrap();
    for job in ["backend-lint-and-check", "macos-check"] {
        let condition = gate(job);
        assert!(
            condition.contains("needs.changes.outputs.rust == 'true'"),
            "{job} must gate on `rust`: {condition}"
        );
        assert!(
            !condition.contains("outputs.backend"),
            "{job} still gates on `backend`: {condition}"
        );
    }
    for job in ["backend-tests", "backend-integration-tests"] {
        let condition = gate(job);
        assert!(
            condition.contains("needs.changes.outputs.backend == 'true'"),
            "{job} must keep `backend`: {condition}"
        );
        assert!(
            !condition.contains("outputs.rust"),
            "{job} must not gate on `rust`: {condition}"
        );
    }

    let filters = yaml::parse(
        at(ci, &["jobs", "changes", "env", "PR_PATH_FILTERS"])
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let group = |name: &str| -> Vec<&str> {
        at(&filters, &[name])
            .items()
            .iter()
            .filter_map(Node::as_str)
            .collect()
    };
    let (rust, backend) = (group("rust"), group("backend"));
    assert!(rust.contains(&"loom-daemon/**"), "`rust` must carry the sources: {rust:?}");
    assert!(
        rust.contains(&".github/workflows/ci.yml"),
        "a ci.yml edit must exercise the jobs it defines: {rust:?}"
    );
    assert!(
        !rust.iter().any(|p| p.starts_with("defaults/")),
        "`rust` must not carry `defaults/**`: {rust:?}"
    );
    assert!(
        backend.contains(&"defaults/**"),
        "`backend` must keep `defaults/**`: {backend:?}"
    );
    for path in &rust {
        assert!(
            backend.contains(path) || matches!(*path, ".cargo/config.toml" | "rustfmt.toml"),
            "`rust` carries {path}, which `backend` lacks: a PR touching it would lint without testing"
        );
    }
}

#[test]
fn all_five_actual_guards_enable_the_canonical_repository_and_refuse_forks() {
    let (ci, release) = workflows();
    let guards = guards(&ci, &release);
    assert_eq!(guards.len(), 5);
    assert_eq!(canonical_rejections(&guards), Vec::<&str>::new());
    for repo in [FORMER, "contributor/loom", "2AMLogic/loom-fork"] {
        for (id, condition) in &guards {
            assert_eq!(
                eval(
                    condition,
                    &Scenario {
                        repo,
                        ..Scenario::default()
                    }
                )
                .truth(),
                Truth::False,
                "{id}: {repo}"
            );
        }
    }
    assert_eq!(eval(&guards[1].1, &Scenario::default()), Value::Str(TAG.into()));
}

#[test]
fn each_former_owner_mutation_rejects_only_the_changed_guard() {
    let (ci, release) = workflows();
    let baseline = guards(&ci, &release);
    // Establish a valid five-guard baseline first. Missing unrelated guards
    // cannot make this negative test pass, unlike the removed shell fixture.
    assert!(canonical_rejections(&baseline).is_empty());
    for index in 0..baseline.len() {
        let mut changed = baseline.clone();
        changed[index].1 = changed[index].1.replacen(CANONICAL, FORMER, 1);
        assert_ne!(changed[index].1, baseline[index].1);
        assert_eq!(canonical_rejections(&changed), vec![baseline[index].0]);
    }
}

#[test]
fn buildcache_keeps_push_main_build_and_change_detection_conditions() {
    let (ci, release) = workflows();
    let condition = &guards(&ci, &release)[0].1;
    for scenario in [
        Scenario {
            event: "pull_request",
            ..Scenario::default()
        },
        Scenario {
            event: "merge_group",
            ..Scenario::default()
        },
        Scenario {
            git_ref: "refs/heads/feature",
            ..Scenario::default()
        },
        Scenario {
            build: "failure",
            ..Scenario::default()
        },
        Scenario {
            build: "skipped",
            ..Scenario::default()
        },
        Scenario {
            docker: "false",
            ..Scenario::default()
        },
    ] {
        assert_eq!(eval(condition, &scenario).truth(), Truth::False);
    }
    // A failed detector must not suppress the cache build after a good build.
    assert_eq!(
        eval(
            condition,
            &Scenario {
                changes: "failure",
                docker: "false",
                ..Scenario::default()
            }
        )
        .truth(),
        Truth::True
    );
    let writers: Vec<_> = at(&ci, &["jobs"])
        .entries()
        .iter()
        .filter_map(|job| {
            (job.value
                .get("permissions")
                .and_then(|p| p.get("packages"))
                .and_then(Node::as_str)
                == Some("write"))
            .then_some(job.key.as_str())
        })
        .collect();
    assert_eq!(writers, vec!["worker-buildcache"]);
    assert_ne!(
        ci.get("permissions")
            .and_then(|p| p.get("packages"))
            .and_then(Node::as_str),
        Some("write")
    );
}

#[test]
fn release_guards_preserve_publish_decisions_and_exclude_pr_and_merge_group_events() {
    let (ci, release) = workflows();
    let guards = guards(&ci, &release);
    for event in ["release", "workflow_run", "workflow_dispatch"] {
        assert!(at(&release, &["on"]).get(event).is_some());
        for publish in ["true", "false", "skip", ""] {
            let scenario = Scenario {
                event,
                publish,
                ..Scenario::default()
            };
            for (id, condition) in &guards[1..] {
                assert_eq!(
                    eval(condition, &scenario).truth(),
                    if publish == "true" {
                        Truth::True
                    } else {
                        Truth::False
                    },
                    "{id}: {event}/{publish}"
                );
            }
            assert_eq!(
                eval(&guards[1].1, &scenario),
                Value::Str(if publish == "true" { TAG } else { "" }.into())
            );
        }
    }
    for event in ["pull_request", "pull_request_target", "merge_group"] {
        assert!(
            at(&release, &["on"]).get(event).is_none(),
            "release credentials must not be available on {event}"
        );
    }
}

#[test]
fn images_publish_under_the_lowercased_repository_owner_namespace() {
    let (ci, release) = workflows();
    assert_eq!(
        at(&ci, &["jobs", "worker-buildcache", "env", "BUILDCACHE_REF"]).as_str(),
        Some("ghcr.io/2amlogic/loom-worker:buildcache")
    );
    for (job, image) in [
        ("build-worker-image", "loom-worker"),
        ("build-session-image", "loom-worker-session"),
        ("build-native-image", "loom-worker-native"),
    ] {
        let tags = at(push_step(at(&release, &["jobs", job])), &["with", "tags"])
            .as_str()
            .unwrap();
        assert_eq!(tags.lines().count(), 2);
        // The namespace is derived from the repository owner (#14419), never
        // a hardcoded account: the pre-transfer `rjwalters` path is denied.
        assert!(tags
            .lines()
            .all(|tag| tag
                .starts_with(&format!("ghcr.io/${{{{ steps.ghcr.outputs.owner }}}}/{image}:"))));
        let owner_step = at(at(&release, &["jobs", job]), &["steps"])
            .items()
            .iter()
            .find(|step| step.get("id").and_then(Node::as_str) == Some("ghcr"))
            .unwrap_or_else(|| panic!("{job} must resolve the GHCR namespace"));
        assert!(
            at(owner_step, &["run"])
                .as_str()
                .unwrap()
                .contains("${GITHUB_REPOSITORY_OWNER,,}"),
            "{job}: the owner must be lower-cased"
        );
    }
}

/// #16790. Each overlay job prepares its own base — downloads the `loom-daemon`
/// binaries, stages them per arch and rebuilds `loom-worker` locally — only
/// when `build-worker-image` publishes none for it to pull. A canonical
/// publish has that base in the registry; a dry run and a fork's own release
/// do not. Columns: canonical publish, dry run, fork's own release.
#[test]
fn overlay_jobs_prepare_a_local_base_only_when_the_prerequisite_publishes_none() {
    let (_, release) = workflows();
    for job in ["build-session-image", "build-native-image"] {
        let steps = at(&release, &["jobs", job, "steps"]).items();
        let step = |name: &str| {
            steps
                .iter()
                .find(|step| step.get("name").and_then(Node::as_str) == Some(name))
                .unwrap_or_else(|| panic!("{job}: no step named {name}"))
        };
        for (name, [canonical_publish, dry_run, fork_release]) in [
            ("Download loom-daemon release assets (release event)", [false, false, true]),
            (
                "Download loom-daemon build artifact - amd64 (workflow_dispatch)",
                [false, true, false],
            ),
            (
                "Download loom-daemon build artifact - arm64 (workflow_dispatch)",
                [false, true, false],
            ),
            (
                "Verify binaries are present, executable, and staged per-arch",
                [false, true, true],
            ),
            ("Build loom-worker base image (local, for FROM)", [false, true, true]),
            ("Smoke-test the built image", [true, true, true]),
        ] {
            for (scenario, expected) in [
                (Scenario::default(), canonical_publish),
                (
                    Scenario {
                        publish: "false",
                        ..Scenario::default()
                    },
                    dry_run,
                ),
                (
                    Scenario {
                        repo: "contributor/loom",
                        ..Scenario::default()
                    },
                    fork_release,
                ),
            ] {
                let runs = match step(name).get("if") {
                    Some(condition) => eval(condition.as_str().unwrap(), &scenario).truth(),
                    None => Truth::True,
                };
                assert_eq!(
                    runs,
                    if expected { Truth::True } else { Truth::False },
                    "{job}: {name}"
                );
            }
        }
    }
}

/// #17913. The unit-test compile stays a fail-on-first-error gate whose
/// resource readings are taken from inside it. A runner shutdown skips every
/// later step of the job, `if: always()` included, so the readings only exist
/// if the step logs them itself; and the wrapper around the compile must not
/// turn a compile error into a pass. The compile is unpartitioned (every shard
/// builds every binary; selection happens in the run step), and the swap
/// headroom it depends on is added by the step directly before it.
#[test]
fn unit_test_compile_keeps_its_gate_and_logs_readings_from_inside() {
    let (ci, _) = workflows();
    let steps = at(&ci, &["jobs", "backend-tests", "steps"]).items();
    let index = |name: &str| {
        steps
            .iter()
            .position(|step| step.get("name").and_then(Node::as_str) == Some(name))
            .unwrap_or_else(|| panic!("backend-tests: no step named {name}"))
    };
    const COMPILE: &str = "Compile unit tests (no run)";
    const SWAP: &str = "Add swap headroom for the unit-test compile (#17913)";
    assert_eq!(
        index(SWAP) + 1,
        index(COMPILE),
        "the swap headroom step runs directly before the compile"
    );

    let compile = &steps[index(COMPILE)];
    for key in ["continue-on-error", "retry", "if"] {
        assert!(
            compile.get(key).is_none(),
            "`{key}` on `{COMPILE}` could turn a compile error into a pass"
        );
    }
    let run = compile.get("run").and_then(Node::as_str).unwrap();
    assert!(
        run.contains("compile-resources: "),
        "the readings are logged from inside `{COMPILE}`"
    );
    let last = run.lines().map(str::trim).next_back().unwrap();
    assert_eq!(
        last,
        "cargo nextest run --workspace --lib --bins --features loom-daemon/otlp --profile ci --no-run",
        "the compile is the step's last command, unpartitioned, so its exit status is the step's"
    );
}

/// #17913. A full disk is the reading a killed step must leave behind: a zero
/// is logged when observed and kept as the minimum, while a failed `df` read
/// is not mistaken for one. Runs the step's own script with stubbed `df`,
/// `sleep` and `cargo`; the sampler reads `/proc`, hence Linux only.
#[cfg(target_os = "linux")]
#[test]
fn unit_test_compile_readings_keep_a_full_disk_apart_from_a_failed_read() {
    use std::os::unix::fs::PermissionsExt;

    let (ci, _) = workflows();
    let run = at(&ci, &["jobs", "backend-tests", "steps"])
        .items()
        .iter()
        .find(|step| step.get("name").and_then(Node::as_str) == Some("Compile unit tests (no run)"))
        .and_then(|step| step.get("run"))
        .and_then(Node::as_str)
        .unwrap();

    // The second `df` call of the loop reports `second`; the start line takes
    // the first call, and every later one reports 50 MiB.
    let log_of = |second: &str| {
        let dir = tempfile::tempdir().unwrap();
        let stub = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/bash\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        stub(
            "df",
            &format!(
                "echo >> df.calls\necho Avail\ncase $(wc -l < df.calls) in\n\
                 1|2) echo 104857600 ;;\n3) {second} ;;\n*) echo 52428800 ;;\nesac"
            ),
        );
        stub("sleep", "exec /bin/sleep 0.05");
        stub(
            "cargo",
            "for _ in {1..600}; do (($(wc -l < df.calls) >= 6)) && break; /bin/sleep 0.05; done\n\
             echo cargo-done\nexit 101",
        );
        let path = format!("{}:{}", dir.path().display(), std::env::var("PATH").unwrap());
        let output = std::process::Command::new("bash")
            .args(["-e", "-c", run])
            .current_dir(dir.path())
            .env("PATH", path)
            .env("GITHUB_WORKSPACE", dir.path())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(101), "the compile's status is the step's");
        String::from_utf8(output.stdout).unwrap()
    };

    let full = log_of("echo 0");
    let (before_exit, after_exit) = full.split_once("cargo-done").expect("cargo ran");
    assert!(before_exit.contains("disk_free=0M"), "{full}");
    assert!(after_exit.contains("min_disk_free_mb=0 "), "{full}");

    // #17913: the summary also names the two peaks a shard-to-shard comparison
    // reads, so one line per shard is enough: the most swap in use at any
    // reading, and the largest RSS any one process of the tree showed.
    for key in ["peak_swap_used_mb=", "peak_rss_mb="] {
        assert!(after_exit.contains(key), "the summary lacks `{key}`: {after_exit}");
    }

    let failed = log_of("exit 1");
    assert!(failed.contains("min_disk_free_mb=50 "), "{failed}");
}

/// #18068. The nightly `full-suite` compile was shut down again after #17816
/// (exit 143, no compiler diagnostic, 1.0 GB of RAM left on the readings; the
/// green run the night before dipped to 0.8 GB), and unlike `ci.yml` the job
/// added no swap. The swap headroom is added by the step directly before the
/// build, every reading names swap and the kernel's OOM-kill count beside
/// memory and disk, and the build stays the gate: no `continue-on-error` or
/// retry can turn a compile error into a pass, and nothing restores a cache.
#[test]
fn daily_full_suite_build_has_swap_headroom_and_logs_swap_and_oom_kills() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap();
    let daily =
        yaml::parse(&std::fs::read_to_string(root.join(".github/workflows/ci-daily.yml")).unwrap())
            .unwrap();
    let steps = at(&daily, &["jobs", "full-suite", "steps"]).items();
    let index = |name: &str| {
        steps
            .iter()
            .position(|step| step.get("name").and_then(Node::as_str) == Some(name))
            .unwrap_or_else(|| panic!("full-suite: no step named {name}"))
    };
    const BUILD: &str = "Build every test binary, --all-features";
    const SWAP: &str = "Add swap headroom for the test-binary compile (#18068)";
    assert_eq!(
        index(SWAP) + 1,
        index(BUILD),
        "the swap headroom step runs directly before the build"
    );

    for name in [SWAP, BUILD] {
        let step = &steps[index(name)];
        for key in ["continue-on-error", "retry"] {
            assert!(
                step.get(key).is_none(),
                "`{key}` on `{name}` could turn a compile error into a pass"
            );
        }
    }
    let run = |name: &str| {
        steps[index(name)]
            .get("run")
            .and_then(Node::as_str)
            .unwrap_or_else(|| panic!("full-suite: `{name}` has no run block"))
    };
    for needle in [
        "/^MemAvailable:/",
        "/^SwapTotal:/",
        "/^SwapFree:/",
        "oom_kill",
    ] {
        assert!(run(BUILD).contains(needle), "the build's readings lack `{needle}`");
    }
    assert!(
        run(SWAP).contains("::warning::"),
        "a refused swap file warns instead of failing the nightly"
    );
    let last = run(BUILD).lines().map(str::trim).next_back().unwrap();
    assert_eq!(
        last, "cargo nextest run --workspace --all-features --profile ci --no-run",
        "the compile is the step's last command, unpartitioned, so its exit status is the step's"
    );
    assert!(
        steps.iter().all(|step| {
            !step
                .get("uses")
                .and_then(Node::as_str)
                .is_some_and(|uses| uses.contains("rust-cache"))
        }),
        "the build must still start from scratch"
    );

    // `Flake Detection (Rust)` compiles the same lib-test target, and was shut
    // down the same way in the run that first verified `full-suite`.
    let flake = at(&daily, &["jobs", "flake-rust", "steps"]).items();
    let flake_run = |name: &str| {
        flake
            .iter()
            .find(|step| step.get("name").and_then(Node::as_str) == Some(name))
            .and_then(|step| step.get("run"))
            .and_then(Node::as_str)
            .unwrap_or_else(|| panic!("flake-rust: no run block for {name}"))
    };
    assert_eq!(flake_run(SWAP), run(SWAP), "both jobs add the same swap file");
    assert_eq!(
        flake
            .iter()
            .position(|step| step.get("name").and_then(Node::as_str) == Some(SWAP))
            .unwrap()
            + 1,
        flake
            .iter()
            .position(|step| step.get("name").and_then(Node::as_str)
                == Some("Run the whole suite three times"))
            .unwrap(),
        "the swap headroom step runs directly before the compile"
    );
}

/// #18068. Runs the two steps' own scripts the way Actions runs them
/// (`bash -e`) with `cargo`, `sleep`, `sudo` and `swapon` stubbed: a compile
/// error stays the step's exit status with the readings in the log, and a
/// refused swap file leaves the step green. The readings come from `/proc`,
/// hence Linux only.
#[cfg(target_os = "linux")]
#[test]
fn daily_full_suite_scripts_keep_the_gate_and_tolerate_a_refused_swap_file() {
    use std::os::unix::fs::PermissionsExt;

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap();
    let daily =
        yaml::parse(&std::fs::read_to_string(root.join(".github/workflows/ci-daily.yml")).unwrap())
            .unwrap();
    let step = |name: &str| {
        at(&daily, &["jobs", "full-suite", "steps"])
            .items()
            .iter()
            .find(|step| step.get("name").and_then(Node::as_str) == Some(name))
            .and_then(|step| step.get("run"))
            .and_then(Node::as_str)
            .unwrap_or_else(|| panic!("full-suite: no run block for {name}"))
            .to_owned()
    };
    let run_with = |script: &str, stubs: &[(&str, &str)]| {
        let dir = tempfile::tempdir().unwrap();
        for (name, body) in stubs {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/bash\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::process::Command::new("bash")
            .args(["-e", "-c", script])
            .current_dir(dir.path())
            .env("PATH", format!("{}:{}", dir.path().display(), std::env::var("PATH").unwrap()))
            .output()
            .unwrap()
    };

    // `sleep` counts its calls, and `cargo` waits for the sampler's third
    // one, so at least two `during` readings are in the log before it exits.
    let build = run_with(
        &step("Build every test binary, --all-features"),
        &[
            ("sleep", "echo >> sleep.calls\nexec /bin/sleep 0.05"),
            (
                "cargo",
                "for _ in {1..600}; do { [ -f sleep.calls ] && (($(wc -l < sleep.calls) >= 3)); } && break; /bin/sleep 0.05; done\n\
                 echo cargo-done\nexit 101",
            ),
        ],
    );
    let log = String::from_utf8(build.stdout).unwrap();
    assert_eq!(build.status.code(), Some(101), "the compile's status is the step's");
    let (before_exit, _) = log.split_once("cargo-done").expect("cargo ran");
    for when in ["before the build", "during"] {
        let line = before_exit
            .lines()
            .find(|line| line.contains(&format!("headroom ({when})")))
            .unwrap_or_else(|| panic!("no `{when}` reading: {log}"));
        for needle in ["memory available ", "swap ", " GB used of ", "oom_kill "] {
            assert!(line.contains(needle), "the `{when}` reading lacks `{needle}`: {line}");
        }
    }

    let refused = run_with(
        &step("Add swap headroom for the test-binary compile (#18068)"),
        &[("sudo", "echo 'sudo: a password is required' >&2\nexit 1")],
    );
    let refused_log = String::from_utf8(refused.stdout).unwrap();
    assert_eq!(refused.status.code(), Some(0), "{refused_log}");
    assert!(
        refused_log.contains("::warning::could not add /swapfile-loom"),
        "a refused swap file must warn: {refused_log}"
    );
    assert!(
        refused_log.contains("swap_total_mb: before="),
        "the step shows the swap the compile actually had: {refused_log}"
    );
}
