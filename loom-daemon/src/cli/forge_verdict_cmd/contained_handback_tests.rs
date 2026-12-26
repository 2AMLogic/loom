//! #17921: a contained Doctor's hand-back, end to end in a child process.
//!
//! A private-clone seat runs `--read-only`: its `$HOME` is the image's, so the
//! default verdict-lock root (`$HOME/.loom/locks/post-verdict`) cannot be
//! created there. On 2026-12-26 a granted Doctor step pushed its repair, lost
//! the hand-back to that lock, and the PR kept no receipt of the pushed head.
//!
//! These tests run the real [`super::doctor_handback`] in a child of the test
//! binary (it exits, so it cannot run in the test thread) against a recording
//! `gh`. The child's `HOME` is a regular file — the default root is
//! uncreatable even where tests run as root — and it is given exactly the
//! variable the seat's launcher provisions
//! ([`crate::doctor_handback::VERDICT_LOCK_DIR_ENV`]) and nothing else an
//! operator would set.

use super::doctor_handback;
use crate::champion_hold::doctor_grant::{handback_body, read};
use crate::comment_trust::TrustPolicy;
use crate::doctor_handback::{EXIT_FAILED, SENTINEL, VERDICT_LOCK_DIR_ENV};
use serial_test::serial;

const CHILD: &str = "LOOM_TEST_CONTAINED_HANDBACK_CHILD";
const PR: u64 = 17682;
const REPO: &str = "2AMLogic/loom";
const GRANT: u64 = 8098948957;
const RECEIPT: u64 = 8098959178;
const SWEEP: &str = "step-doctor-17682-1798305980";
const HOST: &str = "host-cd042b53";
const GRANTED: &str = "8dda8cb9b6fa90a11e45825b1f2d474bb319116a";
const PUSHED: &str = "f8915b711c928e525e0ed9d81cd4d7f007a87237";
const OTHER: &str = "1111111111111111111111111111111111111111";
const TEST: &str =
    "a_contained_handback_fails_on_the_lock_writes_nothing_then_completes_once_on_the_retry";

/// The first completion, under a home that cannot hold the default lock root:
/// refused before any forge call. The retry, under the root the launcher
/// provisions, records the submitted head on the grant receipt once, hands
/// the PR back and leaves the Champion's `loom:blocked` hold in place.
#[test]
#[serial(loom_config_env)]
fn a_contained_handback_fails_on_the_lock_writes_nothing_then_completes_once_on_the_retry() {
    if let Ok(mode) = std::env::var(CHILD) {
        child(&mode);
        return;
    }
    let fixture = Fixture::new();
    assert!(fixture.home_is_uncreatable(), "the fixture's home cannot hold a lock");

    let first = fixture.run("unprovisioned");
    assert_eq!(first.code, Some(EXIT_FAILED), "{first}");
    let answer = first.answer();
    assert!(
        answer.starts_with(&format!(
            "{SENTINEL} FAILED lock unavailable: cannot create the per-PR verdict lock"
        )),
        "{first}"
    );
    assert!(answer.contains(VERDICT_LOCK_DIR_ENV), "{first}");
    assert!(!answer.contains("lock held"), "not contention: {first}");
    // The write-scope probe is the only forge call: the PR is not read.
    assert!(
        fixture
            .gh_calls()
            .iter()
            .all(|call| call.starts_with("api repos/") && call.contains(".permissions")),
        "{}",
        first
    );
    assert!(fixture.writes().is_empty(), "wrote nothing: {first}");
    assert_eq!(fixture.receipt_patches(), 0, "no head recorded: {first}");
    assert_eq!(fixture.labels(), BASE_LABELS, "{first}");

    let second = fixture.run("provisioned");
    assert_eq!(second.code, Some(0), "{second}");
    assert!(
        second
            .answer()
            .starts_with(&format!("{SENTINEL} HANDED-BACK")),
        "{second}"
    );
    assert_eq!(fixture.receipt_patches(), 1, "the head is recorded once: {second}");
    let receipt = fixture.receipt();
    assert!(
        receipt
            .lines()
            .next()
            .is_some_and(|line| line.contains(&format!(" result={PUSHED} -->"))),
        "{receipt}"
    );
    assert_eq!(
        fixture.writes(),
        vec![
            format!("PATCH repos/{REPO}/issues/comments/{RECEIPT}"),
            format!("POST repos/{REPO}/issues/{PR}/labels"),
            format!("DELETE repos/{REPO}/issues/{PR}/labels/loom%3Achanges-requested"),
            format!("DELETE repos/{REPO}/issues/{PR}/labels/loom%3Aci-failure"),
            format!("DELETE repos/{REPO}/issues/{PR}/labels/loom%3Atreating"),
        ],
        "{second}"
    );
    assert_eq!(fixture.labels(), ["loom:blocked", "loom:review-requested"], "{second}");
    // The lock the retry took is gone: a later verdict on the PR is not held up.
    assert!(!fixture.lock_taken(), "the per-PR lock must be released");

    // The grant allows no second Doctor pass: its receipt is spent and pins
    // the head it recorded. Another head is refused, the same one changes
    // nothing, and the spent grant stands for no launch.
    assert!(handback_body(&receipt, GRANT, OTHER).is_none(), "{receipt}");
    assert_eq!(
        handback_body(&receipt, GRANT, PUSHED).as_deref(),
        Some(receipt.as_str()),
        "repeating the completion records nothing more"
    );
    let policy = TrustPolicy::new(
        crate::forge_identity::FleetLogins::of(&Default::default()),
        None,
        Vec::new(),
    );
    let reading = read(
        &[
            record(GRANT, &grant_body(), OPERATOR),
            record(RECEIPT, &receipt, FLEET),
        ],
        &policy,
        "",
    );
    assert!(reading.standing.is_none(), "a spent grant stands for no launch");
    assert!(reading
        .consumed
        .is_some_and(|cycle| cycle.result.as_deref() == Some(PUSHED)));
}

/// A child: the hand-back as the Doctor's prompt has it call it, from the
/// PR's checkout, under the grant it was dispatched with.
fn child(mode: &str) {
    let dir = std::path::PathBuf::from(std::env::var_os("LOOM_TEST_DIR").unwrap());
    match mode {
        // The seat as it was created before the launcher pinned the root.
        "unprovisioned" => {}
        // The launcher's session environment: the one variable it provisions.
        "provisioned" => {
            std::env::set_var(VERDICT_LOCK_DIR_ENV, dir.join("seat-volume/cache/verdict-locks"))
        }
        other => panic!("unknown child mode {other:?}"),
    }
    doctor_handback(PR, None, PUSHED, Some(600), false, None, Some(GRANT)).unwrap();
}

const BASE_LABELS: [&str; 4] = [
    "loom:blocked",
    "loom:changes-requested",
    "loom:treating",
    "loom:ci-failure",
];

const FLEET: &str = r#"{"login":"loom-fleet-dispatch[bot]","type":"Bot"}"#;
const OPERATOR: &str = r#"{"login":"rjwalters","type":"User"}"#;

/// A trusted comment record as the REST listing reports it, freshly written
/// (a lease is live only while its `updated_at` is young).
fn record(id: u64, body: &str, user: &str) -> serde_json::Value {
    let body = serde_json::Value::String(body.to_owned());
    let updated_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    serde_json::from_str(&format!(
        r#"{{"id":{id},"updated_at":"{updated_at}","body":{body},"user":{user},"author_association":"NONE"}}"#
    ))
    .unwrap()
}

fn grant_body() -> String {
    format!(
        "<!-- loom:doctor-cycle-grant head={GRANTED} -->\nMerge `main` first, then answer only \
         the findings of the changes-requested verdict."
    )
}

/// A recording forge and the PR's checkout, with the state the incident left:
/// the Doctor's own live lease, the grant's receipt, the verdict the Doctor
/// answered at the granted head, and the PR at the pushed head under the
/// Champion's hold.
struct Fixture {
    dir: tempfile::TempDir,
    gh: std::path::PathBuf,
    checkout: std::path::PathBuf,
    home: std::path::PathBuf,
}

impl Fixture {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let gh = dir.path().join("gh");
        std::fs::write(
            &gh,
            GH_SCRIPT
                .replace("{D}", &dir.path().display().to_string())
                .replace("PUSHED_SHA", PUSHED),
        )
        .unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A home that is a regular file: nothing can be created below it.
        let home = dir.path().join("home");
        std::fs::write(&home, b"not a directory").unwrap();
        let checkout = dir.path().join("repo");
        std::fs::create_dir_all(checkout.join(".loom")).unwrap();
        let ok = |args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(&checkout)
                    .output()
                    .unwrap()
                    .status
                    .success(),
                "git {args:?}"
            );
        };
        ok(&["init", "-q", "."]);
        ok(&[
            "remote",
            "add",
            "origin",
            &format!("https://github.com/{REPO}.git"),
        ]);
        std::fs::create_dir_all(dir.path().join("cache")).unwrap();
        let receipt = format!(
            "<!-- loom:doctor-cycle-grant consumed head={GRANTED} routing=kept grant={GRANT} \
             -->\n**Doctor cycle grant reserved**\n\nOne Doctor pass at `{}` is reserved.\n\n\
             ---\n*Automated by loom-daemon*\n\
             <!-- loom:doctor-grant-dispatch sweep={SWEEP} -->",
            &GRANTED[..12]
        );
        let listing = serde_json::to_string(&vec![
            record(
                8083539198,
                &format!(
                    "<!-- loom:verdict-sha sha={GRANTED} verdict=changes-requested -->\n\
                     ### changes-requested"
                ),
                FLEET,
            ),
            record(
                8098957385,
                "<!-- loom:pr-lease-released role=doctor host=host-88de5e49 \
                 sweep=step-doctor-17682-1798160714 step=doctor -->\nreleased",
                FLEET,
            ),
            record(RECEIPT, &receipt, FLEET),
            record(
                8099327399,
                &format!(
                    "<!-- loom:pr-lease role=doctor host={HOST} sweep={SWEEP} head={GRANTED} \
                     -->\nprose"
                ),
                FLEET,
            ),
        ])
        .unwrap();
        std::fs::write(dir.path().join("comments.json"), listing).unwrap();
        Self {
            dir,
            gh,
            checkout,
            home,
        }
    }

    fn path(&self, name: &str) -> std::path::PathBuf {
        self.dir.path().join(name)
    }

    fn home_is_uncreatable(&self) -> bool {
        self.home.is_file() && std::fs::create_dir_all(self.home.join(".loom/locks")).is_err()
    }

    /// One hand-back in a child process: the contained session's environment
    /// and the one variable its launcher provisions, nothing more.
    fn run(&self, mode: &str) -> Run {
        let test = format!("{}::{TEST}", module_path!().split_once("::").unwrap().1);
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env_clear()
            .env(CHILD, mode)
            .env("LOOM_TEST_DIR", self.dir.path())
            .env("HOME", &self.home)
            .env("PATH", "/usr/bin:/bin")
            .env("LOOM_MODE", "session")
            .env("LOOM_GH_BIN", &self.gh)
            .env("LOOM_CONFIG_DEFAULTS_FILE", "")
            .env("LOOM_WRITE_SCOPE_CACHE_DIR", self.path("cache"))
            .env("LOOM_LISTING_CACHE_DIR", self.path("cache"))
            .env("LOOM_SWEEP_RUN_ID", SWEEP)
            .env("LOOM_LEASE_HOST_ID", HOST)
            .env("LOOM_LEASE_PUBLISH_HOSTNAME", "1")
            .current_dir(&self.checkout)
            .output()
            .unwrap();
        Run {
            code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    fn lines(&self, name: &str) -> Vec<String> {
        std::fs::read_to_string(self.path(name))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .filter(|line| !line.is_empty())
            .collect()
    }

    fn gh_calls(&self) -> Vec<String> {
        self.lines("gh.log")
    }

    fn writes(&self) -> Vec<String> {
        self.lines("writes")
    }

    fn receipt_patches(&self) -> usize {
        self.lines("receipt-patches").len()
    }

    /// The grant receipt as the forge holds it now: patched, or as it stood.
    fn receipt(&self) -> String {
        let patched = self.path("receipt.patched");
        if patched.exists() {
            // The forge receives the body form-encoded; the marker line has
            // no character that encoding touches.
            return std::fs::read_to_string(patched).unwrap();
        }
        let listing: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(self.path("comments.json")).unwrap())
                .unwrap();
        listing
            .as_array()
            .unwrap()
            .iter()
            .find(|record| record["id"] == RECEIPT)
            .and_then(|record| record["body"].as_str())
            .unwrap()
            .to_owned()
    }

    /// The PR's labels as the recording forge now reports them.
    fn labels(&self) -> Vec<String> {
        let pull = std::process::Command::new(&self.gh)
            .args(["api", &format!("repos/{REPO}/pulls/{PR}")])
            .output()
            .unwrap();
        let doc: serde_json::Value =
            serde_json::from_slice(&pull.stdout).expect("the forge answers the PR read");
        doc["labels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["name"].as_str().unwrap().to_owned())
            .collect()
    }

    fn lock_taken(&self) -> bool {
        std::fs::read_dir(self.path("seat-volume/cache/verdict-locks"))
            .map(|entries| entries.count() > 0)
            .unwrap_or(false)
    }
}

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Run {
    /// The hand-back's own line: the test harness prints around it.
    fn answer(&self) -> &str {
        self.stdout
            .lines()
            .find(|line| line.starts_with(SENTINEL))
            .unwrap_or("")
    }
}

impl std::fmt::Display for Run {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "exit {:?}, stdout {:?}, stderr {:?}", self.code, self.stdout, self.stderr)
    }
}

const GH_SCRIPT: &str = r#"#!/usr/bin/env bash
set -u
D='{D}'
echo "$*" >> "$D/gh.log"
case " $* " in
  *" -X "*)
    echo "$3 $4" >> "$D/writes"
    for a in "$@"; do
      case "$a" in
        "labels[]="*) echo "${a#labels[]=}" >> "$D/added" ;;
        body=*) printf '%s' "${a#body=}" > "$D/receipt.patched"; echo "$4" >> "$D/receipt-patches" ;;
      esac
    done
    case "$3:$4" in
      POST:*/labels) exit 0 ;;
      DELETE:*/labels/*)
        label="${4##*/}"; echo "${label//%3A/:}" >> "$D/removed"; exit 0 ;;
      PATCH:*/comments/*) exit 0 ;;
    esac
    echo "unexpected write $*" >&2; exit 1 ;;
  *"--jq "*.permissions*) echo '{"admin":true,"maintain":true,"push":true,"triage":true,"pull":true}' ;;
  *"/installation/repositories"*) exit 1 ;;
  *"/pulls/17682"*)
    labels="loom:blocked loom:changes-requested loom:treating loom:ci-failure"
    if [ -f "$D/added" ] && grep -qx 'loom:review-requested' "$D/added"; then
      labels="$labels loom:review-requested"
    fi
    if [ -f "$D/removed" ]; then
      while read -r label; do
        labels="$(printf '%s\n' $labels | grep -vx -- "$label" | tr '\n' ' ')"
      done < "$D/removed"
    fi
    json="["
    for label in $labels; do json="$json{\"name\":\"$label\"},"; done
    json="${json%,}]"
    printf '{"state":"open","head":{"sha":"PUSHED_SHA"},"auto_merge":null,"body":"","labels":%s}\n' "$json" ;;
  *"/issues/17682/comments"*) cat "$D/comments.json" ;;
  *"head.ref"*) echo '{"branch":"feature/issue-17682","head_repo":"2AMLogic/loom","base_repo":"2AMLogic/loom"}' ;;
  *) echo '{}' ;;
esac
"#;
