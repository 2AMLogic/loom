//! #14111: declared account → private-clone bindings. The pass is driven with
//! closures standing in for `private_workspace`, so no Docker is needed; the
//! HTTPS/base validation exercised by `parse` is the real one.

use super::*;
use crate::session_reconcile::BACKOFF_BASE_SECS;
use crate::tokens_pool::account_registry::{
    AccountDescriptor, AccountId, AccountProvider, CredentialKind, InventoryProvenance,
};
use crate::tokens_pool::session_hold;
use serde_json::json;
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use BindingReadiness::{Missing, Ready, Unverified};

const URL: &str = "https://github.com/acme/widgets";
const OTHER: &str = "https://github.com/acme/gadgets";

fn config(clones: &Value) -> Value {
    json!({"autonomous": {"sessionReconcile": {"privateClones": clones}}})
}

/// #14699: like [`config`], with `privateCloneSets` declared too.
fn config_with_sets(sets: &Value, clones: &Value) -> Value {
    json!({"autonomous": {"sessionReconcile": {"privateCloneSets": sets, "privateClones": clones}}})
}

fn descriptor(name: &str, profile: &Path, enabled: bool) -> AccountDescriptor {
    AccountDescriptor {
        id: AccountId {
            provider: AccountProvider::Codex,
            name: name.into(),
        },
        credential_kind: CredentialKind::CodexHome,
        credential_reference: profile.to_path_buf(),
        enabled,
        provenance: InventoryProvenance::Repo,
        email: None,
    }
}

fn index_of(accounts: &[AccountDescriptor]) -> AccountIndex {
    AccountIndex::from_inventories(&[accounts])
}

type Answer = Box<dyn FnMut(&Binding) -> anyhow::Result<Converged>>;

/// The calls the pass made to `converge`, and what each answers.
struct Fake {
    calls: RefCell<Vec<(String, String)>>,
    /// `(account, due bindings)` of each batch the pass dispatched.
    batches: RefCell<Vec<(String, usize)>>,
    answer: RefCell<Answer>,
    registered: RefCell<HashMap<String, Vec<(String, String)>>>,
}

impl Fake {
    fn new(answer: impl FnMut(&Binding) -> anyhow::Result<Converged> + 'static) -> Self {
        Self {
            calls: RefCell::default(),
            batches: RefCell::default(),
            answer: RefCell::new(Box::new(answer)),
            registered: RefCell::default(),
        }
    }
    fn run(
        &self,
        declared: &Declared,
        index: &AccountIndex,
        state: &mut ReconcileState,
        now: u64,
    ) -> Pass {
        self.run_ready(declared, index, state, now, &mut |_, _| Unverified)
    }

    fn run_ready(
        &self,
        declared: &Declared,
        index: &AccountIndex,
        state: &mut ReconcileState,
        now: u64,
        ready: &mut dyn FnMut(&str, &WaitReason) -> BindingReadiness,
    ) -> Pass {
        let converge = |account: &str, due: &[&Binding], _hold: &dyn Fn() -> anyhow::Result<()>| {
            self.batches
                .borrow_mut()
                .push((account.to_owned(), due.len()));
            due.iter()
                .map(|binding| {
                    self.calls
                        .borrow_mut()
                        .push((binding.account.clone(), binding.repository.clone()));
                    (self.answer.borrow_mut())(binding)
                })
                .collect()
        };
        let registered = |account: &str| Ok(self.registered.borrow().get(account).cloned());
        converge_pass(
            declared,
            &mut Inputs {
                index,
                seat: &|reference| {
                    index
                        .profiles(reference)
                        .first()
                        .map(|p| (Path::new("/"), p.as_path()))
                },
                converge_account: &converge,
                ready,
                registered: &registered,
            },
            state,
            now,
        )
    }
    fn calls(&self) -> usize {
        self.calls.borrow().len()
    }
}

#[test]
fn a_new_account_wakes_every_binding_during_the_capped_backoff() {
    let declared = parse(&config(&json!({
        "alice": [{"repository": URL}, {"repository": OTHER}],
    })));
    let present = Rc::new(Cell::new(false));
    let account_exists = Rc::clone(&present);
    let fake = Fake::new(move |_| {
        if account_exists.get() {
            Ok(Converged::Registered)
        } else {
            Err(AccountAbsent::ActingRoots.into())
        }
    });
    let mut state = ReconcileState::default();
    let index = index_of(&[]);
    let mut now = 1_000;
    for delay in [120, 240, 480, 960, 1_800] {
        let outcomes = outcomes(&fake.run(&declared, &index, &mut state, now));
        assert!(outcomes
            .iter()
            .all(|outcome| matches!(outcome, Outcome::Failed { .. })));
        now += delay;
        assert!(state.bindings.memory.values().all(|m| m.retry_at == now));
    }
    let calls = fake.calls();
    let pass = fake.run(&declared, &index, &mut state, now - 1_799);
    assert_eq!(
        outcomes(&pass),
        [
            Outcome::BackingOff { retry_at: now },
            Outcome::BackingOff { retry_at: now }
        ]
    );
    assert_eq!(fake.calls(), calls);

    present.set(true);
    let pass =
        fake.run_ready(&declared, &index, &mut state, now - 1_798, &mut |account, reason| {
            assert_eq!(account, "alice");
            assert_eq!(reason, &WaitReason::AccountAbsent);
            Ready
        });
    assert_eq!(outcomes(&pass), [Outcome::Registered, Outcome::Registered]);
    assert_eq!(fake.calls(), calls + 2);
}

#[test]
fn absent_account_wait_transitions_to_the_recorded_seat_and_retains_a_raced_deadline() {
    let declared = parse(&config(&json!({"alice": [{"repository": URL}]})));
    let private = private_workspace::Config {
        schema_version: 1,
        account: "alice".into(),
        container: "seat-alice".into(),
        engine: "engine".into(),
        docker_desktop: false,
        repository: URL.into(),
        base: "main".into(),
        repositories: Vec::new(),
        volume: "volume-alice".into(),
        profile: "/fixture/alice".into(),
        gh_config: None,
        gh_gateway: None,
        seat_secret: None,
        session_image: None,
        extra_mounts: Vec::new(),
        mirror_binds: Vec::new(),
        image_choice: None,
    };
    let missing = ConfiguredSeatMissing::of(&private);
    let expected = missing.clone();
    let phase = Rc::new(Cell::new(0));
    let current = Rc::clone(&phase);
    let fake = Fake::new(move |_| match current.get() {
        0 => Err(AccountAbsent::ActingRoots.into()),
        1 => Err(missing.clone().into()),
        3 => Err(AccountAbsent::SelectedRoot.into()),
        _ => Ok(Converged::Registered),
    });
    let mut state = ReconcileState::default();
    let index = index_of(&[]);
    fake.run(&declared, &index, &mut state, 1_000);
    let account_ready = &mut |_: &str, wait: &WaitReason| {
        if *wait == WaitReason::AccountAbsent {
            Ready
        } else {
            Unverified
        }
    };
    phase.set(3);
    // The selected root no longer lists the account when convergence re-reads it.
    fake.run_ready(&declared, &index, &mut state, 1_005, account_ready);
    assert!(state.bindings.memory.values().all(|m| m.retry_at == 1_120));
    for (now, observed) in [
        (1_006, Ready),
        (1_007, Unverified),
        (1_008, Ready),
        (1_009, Missing),
    ] {
        let skipped = fake.run_ready(&declared, &index, &mut state, now, &mut |_, _| observed);
        assert_eq!(outcomes(&skipped), [Outcome::BackingOff { retry_at: 1_120 }]);
        assert_eq!(fake.calls(), 2, "only one attempt per positive observation");
    }
    phase.set(1);
    fake.run_ready(&declared, &index, &mut state, 1_010, account_ready);
    let retry_at = 1_250;
    let skipped = fake.run_ready(&declared, &index, &mut state, 1_020, account_ready);
    assert_eq!(outcomes(&skipped), [Outcome::BackingOff { retry_at }]);
    assert_eq!(fake.calls(), 3);

    let seat_ready = &mut |_: &str, wait: &WaitReason| {
        if *wait == WaitReason::ConfiguredSeatMissing(expected.clone()) {
            Ready
        } else {
            Unverified
        }
    };
    // A matching observation raced a disappearance before convergence.
    fake.run_ready(&declared, &index, &mut state, 1_030, seat_ready);
    assert!(state
        .bindings
        .memory
        .values()
        .all(|m| m.retry_at == retry_at));
    let skipped = fake.run_ready(&declared, &index, &mut state, 1_031, seat_ready);
    assert_eq!(outcomes(&skipped), [Outcome::BackingOff { retry_at }]);
    assert_eq!(fake.calls(), 4);
    fake.run_ready(&declared, &index, &mut state, 1_032, &mut |_, _| Missing);
    phase.set(2);
    let done = fake.run_ready(&declared, &index, &mut state, 1_040, seat_ready);
    assert_eq!(outcomes(&done), [Outcome::Registered]);
}

#[test]
#[serial_test::serial]
fn unavailable_profile_root_does_not_rearm_an_account_retry() {
    use crate::tokens_pool::account_registry::codex_inventory_observed;
    use crate::tokens_pool::profile_root_env::ProfileRootEnv;
    use std::fs;
    use std::os::unix::fs::symlink;

    let workspace = tempfile::tempdir().unwrap();
    let host = tempfile::tempdir().unwrap();
    let profiles = host.path().join("profiles");
    let unavailable = host.path().join("unavailable");
    let root = host.path().join("declared-root");
    fs::create_dir(&profiles).unwrap();
    symlink(&profiles, &root).unwrap();
    let _root = ProfileRootEnv::set(&root);

    fs::create_dir(workspace.path().join(".loom")).unwrap();
    fs::write(
        workspace.path().join(".loom/accounts.json"),
        r#"{"version":1,"accounts":[{"provider":"codex","name":"alice","credential_kind":"codex_home","credential_reference":"alice","enabled":true}]}"#,
    )
    .unwrap();
    let mut observe = |_: &str, _: &WaitReason| {
        let (accounts, complete) = codex_inventory_observed(workspace.path()).unwrap();
        if accounts.iter().any(|account| account.id.name == "alice") {
            Ready
        } else if complete {
            Missing
        } else {
            Unverified
        }
    };

    let declared = parse(&config(&json!({"alice": [{"repository": URL}]})));
    let fake = Fake::new(|_| Err(AccountAbsent::SelectedRoot.into()));
    let index = index_of(&[]);
    let mut state = ReconcileState::default();
    assert_eq!(observe("alice", &WaitReason::AccountAbsent), Missing);
    fake.run(&declared, &index, &mut state, 1_000);

    fs::create_dir(profiles.join("alice")).unwrap();
    assert_eq!(observe("alice", &WaitReason::AccountAbsent), Ready);
    fake.run_ready(&declared, &index, &mut state, 1_005, &mut observe);
    assert_eq!(fake.calls(), 2);

    fs::rename(&profiles, &unavailable).unwrap();
    let outage = observe("alice", &WaitReason::AccountAbsent);
    fake.run_ready(&declared, &index, &mut state, 1_006, &mut observe);

    fs::rename(&unavailable, &profiles).unwrap();
    assert_eq!(observe("alice", &WaitReason::AccountAbsent), Ready);
    let still_waiting = fake.run_ready(&declared, &index, &mut state, 1_007, &mut observe);
    assert_eq!((outage, fake.calls()), (Unverified, 2));
    assert_eq!(outcomes(&still_waiting), [Outcome::BackingOff { retry_at: 1_120 }]);

    fake.run_ready(&declared, &index, &mut state, 1_120, &mut observe);
    assert_eq!(fake.calls(), 3, "the scheduled retry still runs");
}

#[test]
fn an_already_consumed_positive_cannot_hold_the_binding_past_its_deadline() {
    let declared = parse(&config(&json!({"alice": [{"repository": URL}]})));
    let fake = Fake::new(|_| Err(AccountAbsent::SelectedRoot.into()));
    let index = index_of(&[]);
    let mut state = ReconcileState::default();
    fake.run(&declared, &index, &mut state, 1_000);
    fake.run_ready(&declared, &index, &mut state, 1_001, &mut |_, _| Ready);
    let skipped = fake.run_ready(&declared, &index, &mut state, 1_119, &mut |_, _| Ready);
    assert_eq!(outcomes(&skipped), [Outcome::BackingOff { retry_at: 1_120 }]);
    assert_eq!(fake.calls(), 2);
    fake.run_ready(&declared, &index, &mut state, 1_120, &mut |_, _| {
        panic!("a due retry does not need a readiness probe")
    });
    assert_eq!(fake.calls(), 3);
    assert!(state.bindings.memory.values().all(|m| m.retry_at == 1_360));
}

#[test]
fn unchanged_generic_backoff_logs_once_per_seat_and_is_not_probed_early() {
    let both = parse(&config(&json!({
        "alice": [{"repository": URL}, {"repository": OTHER}],
    })));
    let first = Declared {
        bindings: both.bindings[..1].to_vec(),
        invalid: Vec::new(),
    };
    let second = Declared {
        bindings: both.bindings[1..].to_vec(),
        invalid: Vec::new(),
    };
    let fake = Fake::new(|_| anyhow::bail!("raw registration error"));
    let index = index_of(&[]);
    let mut state = ReconcileState::default();
    let log = crate::test_log_capture::capture_logs(|| {
        fake.run(&first, &index, &mut state, 1_000);
        fake.run(&second, &index, &mut state, 1_010);
        for now in [1_011, 1_020, 1_119] {
            let pass = fake.run_ready(&both, &index, &mut state, now, &mut |_, _| {
                panic!("an ordinary failure must not poll for readiness")
            });
            assert_eq!(
                outcomes(&pass),
                [
                    Outcome::BackingOff { retry_at: 1_120 },
                    Outcome::BackingOff { retry_at: 1_130 }
                ]
            );
        }
        assert_eq!(fake.calls(), 2);
        fake.run(&both, &index, &mut state, 1_120);
        assert_eq!(fake.calls(), 3, "only the first binding is due");
        fake.run(&both, &index, &mut state, 1_130);
        assert_eq!(fake.calls(), 4, "the second kept its own deadline");
        fake.run(&both, &index, &mut state, 1_131);
    });
    let messages: Vec<_> = log
        .iter()
        .filter(|(_, message)| message.contains("skipping binding retry"))
        .collect();
    assert_eq!(messages.len(), 2);
    for ((level, text), remaining) in messages.into_iter().zip([119, 230]) {
        assert_eq!(*level, log::Level::Info);
        assert!(text.contains(&format!(
            "alice: skipping binding retry (binding_failure); {remaining}s remaining"
        )));
        assert!(!text.contains("raw registration error"));
    }
}

#[test]
fn a_newly_available_busy_account_defers_without_the_old_backoff() {
    let declared = parse(&config(&json!({"alice": [{"repository": URL}]})));
    let phase = Rc::new(Cell::new(0));
    let current = Rc::clone(&phase);
    let fake = Fake::new(move |_| match current.get() {
        0 => Err(AccountAbsent::ActingRoots.into()),
        1 => Err(AccountBusy("busy fixture").into()),
        _ => Ok(Converged::Registered),
    });
    let index = index_of(&[]);
    let mut state = ReconcileState::default();
    fake.run(&declared, &index, &mut state, 1_000);
    phase.set(1);
    let deferred = fake.run_ready(&declared, &index, &mut state, 1_001, &mut |_, _| Ready);
    assert_eq!(outcomes(&deferred), [Outcome::Deferred]);
    phase.set(2);
    let done = fake.run(&declared, &index, &mut state, 1_002);
    assert_eq!(outcomes(&done), [Outcome::Registered]);
}

fn outcomes(pass: &Pass) -> Vec<Outcome> {
    pass.reports.iter().map(|r| r.outcome.clone()).collect()
}

#[test]
fn bindings_parse_from_any_tier_with_a_default_base() {
    let declared = parse(&config(&json!({
        "alice": [{"repository": URL}, {"repository": OTHER, "base": "develop"}],
    })));
    assert!(declared.invalid.is_empty(), "{:?}", declared.invalid);
    let got: Vec<_> = declared
        .bindings
        .iter()
        .map(|b| (b.account.as_str(), b.repository.as_str(), b.base.as_str()))
        .collect();
    assert_eq!(got, [("alice", URL, "main"), ("alice", OTHER, "develop")]);
}

#[test]
fn no_key_means_nothing_declared() {
    assert_eq!(parse(&json!({})), Declared::default());
    assert_eq!(
        parse(&json!({"autonomous": {"sessionReconcile": {"enabled": true}}})),
        Declared::default()
    );
}

#[test]
fn an_invalid_entry_names_the_key_and_is_never_applied() {
    let declared = parse(&config(&json!({
        "alice": [
            {"repository": "http://github.com/acme/widgets"},
            {"repository": "ssh://git@github.com/acme/widgets"},
            {"repository": "https://user:secret@github.com/acme/widgets"},
            {"base": "main"},
            {"repository": URL, "base": "--upload-pack=x"},
            {"repository": URL, "base": 7},
            {"repository": OTHER},
        ],
        "bob": "not a list",
    })));
    assert_eq!(declared.bindings.len(), 1, "only the valid entry survives");
    assert_eq!(declared.bindings[0].repository, OTHER);
    assert_eq!(declared.invalid.len(), 7);
    for (i, invalid) in declared.invalid.iter().take(6).enumerate() {
        assert!(
            invalid.message.starts_with(&format!("{KEY}.alice[{i}]: ")),
            "{}",
            invalid.message
        );
    }
    assert!(
        declared.invalid[6]
            .message
            .starts_with(&format!("{KEY}.bob: ")),
        "{}",
        declared.invalid[6].message
    );
    let secret: Vec<_> = declared
        .invalid
        .iter()
        .filter(|i| i.message.contains("secret"))
        .collect();
    assert!(secret.is_empty(), "a credential in a URL is never echoed: {secret:?}");
}

#[test]
fn a_non_object_key_and_a_conflicting_duplicate_are_reported() {
    let declared = parse(&config(&json!([1])));
    assert_eq!(declared.invalid.len(), 1);
    assert!(declared.invalid[0].message.starts_with(KEY));

    let declared = parse(&config(&json!({"alice": [
        {"repository": URL}, {"repository": "https://GitHub.com/acme/widgets.git"},
        {"repository": URL, "base": "develop"},
    ]})));
    assert_eq!(declared.bindings.len(), 1, "an identical spelling collapses");
    assert_eq!(declared.invalid.len(), 1, "a conflicting base is refused");
    assert!(declared.invalid[0].message.contains("different bases"));
}

#[test]
fn a_set_reference_resolves_into_the_inline_list_s_bindings() {
    let entries = json!([{"repository": URL}, {"repository": OTHER, "base": "develop"}]);
    let via_set = parse(&config_with_sets(
        &json!({"fleet": entries}),
        &json!({
            "alice": {"set": "fleet"},
        }),
    ));
    assert!(via_set.invalid.is_empty(), "{:?}", via_set.invalid);
    assert_eq!(via_set, parse(&config(&json!({"alice": entries}))));
}

#[test]
fn two_accounts_referencing_one_set_each_get_every_binding() {
    let declared = parse(&config_with_sets(
        &json!({"fleet": [{"repository": URL}, {"repository": OTHER}]}),
        &json!({"seat-1": {"set": "fleet"}, "seat-2": {"set": "fleet"}}),
    ));
    assert!(declared.invalid.is_empty(), "{:?}", declared.invalid);
    let got: Vec<_> = declared
        .bindings
        .iter()
        .map(|b| (b.account.as_str(), b.repository.as_str()))
        .collect();
    assert_eq!(
        got,
        [
            ("seat-1", URL),
            ("seat-1", OTHER),
            ("seat-2", URL),
            ("seat-2", OTHER)
        ]
    );
}

#[test]
fn an_empty_set_declares_nothing_and_is_no_error() {
    let declared =
        parse(&config_with_sets(&json!({"fleet": []}), &json!({"alice": {"set": "fleet"}})));
    assert_eq!(declared, Declared::default());
}

#[test]
fn a_set_reference_to_an_undefined_set_fails_closed_for_that_account_only() {
    let declared = parse(&config_with_sets(
        &json!({"fleet": [{"repository": URL}]}),
        &json!({"alice": {"set": "missing"}, "bob": [{"repository": OTHER}]}),
    ));
    assert_eq!(declared.bindings.len(), 1, "bob's inline list still applies");
    assert_eq!(declared.bindings[0].account, "bob");
    assert_eq!(declared.invalid.len(), 1);
    assert_eq!(declared.invalid[0].account.as_deref(), Some("alice"));
    assert!(
        declared.invalid[0]
            .message
            .starts_with(&format!("{KEY}.alice: ")),
        "{}",
        declared.invalid[0].message
    );
    assert!(
        declared.invalid[0]
            .message
            .contains("undefined set \"missing\""),
        "{}",
        declared.invalid[0].message
    );
}

#[test]
fn a_malformed_account_value_fails_closed() {
    let declared = parse(&config_with_sets(
        &json!({"fleet": [{"repository": URL}]}),
        &json!({
            "a-string": "not a list",
            "a-wrong-key": {"sets": "fleet"},
            "an-extra-key": {"set": "fleet", "base": "develop"},
            "a-non-string-set": {"set": 7},
        }),
    ));
    assert!(declared.bindings.is_empty());
    assert_eq!(declared.invalid.len(), 4);
    for invalid in &declared.invalid {
        assert!(
            invalid
                .message
                .contains(&format!("or an object {{\"set\": \"<name>\"}} referencing {SETS_KEY}")),
            "{}",
            invalid.message
        );
    }
}

#[test]
fn a_malformed_sets_block_is_reported_and_fails_every_reference() {
    let declared = parse(&config_with_sets(&json!([1]), &json!({"alice": {"set": "fleet"}})));
    assert!(declared.bindings.is_empty());
    assert_eq!(declared.invalid.len(), 2, "the block, then the reference");
    assert!(
        declared.invalid[0]
            .message
            .starts_with(&format!("{SETS_KEY}: must be an object")),
        "{}",
        declared.invalid[0].message
    );
    assert!(
        declared.invalid[1]
            .message
            .contains("undefined set \"fleet\""),
        "{}",
        declared.invalid[1].message
    );
}

#[test]
fn a_set_that_is_not_a_list_fails_only_its_referencing_accounts() {
    let declared = parse(&config_with_sets(
        &json!({"fleet": "nope", "good": [{"repository": OTHER}]}),
        &json!({"alice": {"set": "fleet"}, "bob": {"set": "good"}}),
    ));
    assert_eq!(
        declared.bindings,
        [Binding {
            account: "bob".into(),
            repository: OTHER.into(),
            base: DEFAULT_BASE.into(),
            key: "github.com/acme/gadgets".into(),
        }]
    );
    assert_eq!(declared.invalid.len(), 2, "the set, then the reference");
    assert!(
        declared.invalid[0]
            .message
            .starts_with(&format!("{SETS_KEY}.fleet: must be a list")),
        "{}",
        declared.invalid[0].message
    );
    assert!(
        declared.invalid[1].message.contains("is not a list"),
        "{}",
        declared.invalid[1].message
    );
}

/// A malformed entry shared by two accounts: each account gets its own
/// `Invalid`, and every message names both the account (`{KEY}.ACCOUNT`) and
/// the set entry path — the pass WARNs by distinct message, so both reports
/// survive its deduplication (#14699 review ask).
#[test]
fn a_malformed_set_entry_is_reported_once_per_referencing_account() {
    let declared = parse(&config_with_sets(
        &json!({"fleet": [{"repository": URL}, {"repository": "http://insecure/x/y"}]}),
        &json!({"alice": {"set": "fleet"}, "bob": {"set": "fleet"}}),
    ));
    let got: Vec<_> = declared
        .bindings
        .iter()
        .map(|b| b.account.as_str())
        .collect();
    assert_eq!(got, ["alice", "bob"], "the valid entry applies for both");
    assert_eq!(declared.invalid.len(), 2, "one Invalid per referencing account");
    let mut messages: Vec<&str> = declared
        .invalid
        .iter()
        .map(|i| i.message.as_str())
        .collect();
    messages.sort();
    for (account, message) in [("alice", messages[0]), ("bob", messages[1])] {
        assert!(message.contains(&format!("{KEY}.{account}")), "{message}");
        assert!(
            message.contains(&format!("{SETS_KEY}.fleet[1]: ")),
            "the set entry path: {message}"
        );
    }
    assert_ne!(messages[0], messages[1], "dedup by message keeps both reports");
}

#[test]
fn a_duplicate_repository_in_a_set_with_different_bases_is_refused() {
    let declared = parse(&config_with_sets(
        &json!({"fleet": [
            {"repository": URL},
            {"repository": "https://GitHub.com/acme/widgets.git", "base": "develop"},
        ]}),
        &json!({"alice": {"set": "fleet"}}),
    ));
    assert_eq!(declared.bindings.len(), 1, "the first spelling still applies");
    assert_eq!(declared.bindings[0].base, DEFAULT_BASE);
    assert_eq!(declared.invalid.len(), 1);
    assert!(
        declared.invalid[0].message.contains("different bases"),
        "{}",
        declared.invalid[0].message
    );
}

#[test]
fn an_idle_account_missing_the_repository_gets_it_registered_once() {
    let declared = parse(&config(&json!({"alice": [{"repository": URL}]})));
    let registered = Fake::new(|_| Ok(Converged::Registered));
    let mut state = ReconcileState::default();
    let index = index_of(&[]);
    let pass = registered.run(&declared, &index, &mut state, 0);
    assert_eq!(outcomes(&pass), [Outcome::Registered]);
    assert_eq!(registered.calls(), 1);

    // Converged: the next pass is told it is present.
    let present = Fake::new(|_| Ok(Converged::Present));
    assert_eq!(outcomes(&present.run(&declared, &index, &mut state, 60)), [Outcome::Present]);
}

#[test]
fn a_busy_account_is_deferred_without_a_failure_and_retried_next_pass() {
    let declared = parse(&config(&json!({"alice": [{"repository": URL}]})));
    let fake = Fake::new(|_| Err(AccountBusy("account session is busy").into()));
    let mut state = ReconcileState::default();
    let index = index_of(&[]);
    for now in [0, 60, 120] {
        assert_eq!(outcomes(&fake.run(&declared, &index, &mut state, now)), [Outcome::Deferred]);
    }
    assert_eq!(fake.calls(), 3, "retried every pass: no backoff for a busy account");
    // The worker finishes.
    *fake.answer.borrow_mut() = Box::new(|_| Ok(Converged::Registered));
    assert_eq!(outcomes(&fake.run(&declared, &index, &mut state, 180)), [Outcome::Registered]);
}

#[test]
fn an_account_without_a_binding_is_never_touched() {
    let declared = parse(&config(&json!({"alice": [{"repository": URL}]})));
    let fake = Fake::new(|b| {
        assert_eq!(b.account, "alice", "only the bound account is converged");
        Ok(Converged::Present)
    });
    let mut state = ReconcileState::default();
    fake.registered
        .borrow_mut()
        .insert("bob".into(), vec![("https://github.com/x/y".into(), "github.com/x/y".into())]);
    let pass = fake.run(&declared, &index_of(&[]), &mut state, 0);
    assert!(pass.drift.is_empty(), "bob has no binding, so no drift is reported for him");
    assert_eq!(fake.calls(), 1);
    // And nothing at all when nothing is declared.
    let none = Fake::new(|_| panic!("must not be called"));
    let pass = none.run(&Declared::default(), &index_of(&[]), &mut state, 0);
    assert_eq!(pass, Pass::default());
}

#[test]
fn a_removed_binding_deletes_nothing_and_is_reported_as_drift_once() {
    // alice still has one binding (OTHER); URL was registered and is no longer declared.
    let declared = parse(&config(&json!({"alice": [{"repository": OTHER}]})));
    let fake = Fake::new(|_| Ok(Converged::Present));
    fake.registered.borrow_mut().insert(
        "alice".into(),
        vec![
            (URL.into(), "github.com/acme/widgets".into()),
            (OTHER.into(), "github.com/acme/gadgets".into()),
        ],
    );
    let mut state = ReconcileState::default();
    let pass = fake.run(&declared, &index_of(&[]), &mut state, 0);
    assert_eq!(
        pass.drift,
        [Drift {
            account: "alice".into(),
            undeclared: vec![URL.into()],
        }]
    );
    assert_eq!(outcomes(&pass), [Outcome::Present], "nothing removed or re-registered");
    assert_eq!(
        state.bindings.drift_reported["alice"],
        [URL.to_owned()],
        "WARNed once per distinct set"
    );
    // Redeclared: the drift clears.
    let declared = parse(&config(&json!({"alice": [{"repository": OTHER}, {"repository": URL}]})));
    assert!(fake
        .run(&declared, &index_of(&[]), &mut state, 60)
        .drift
        .is_empty());
    assert!(state.bindings.drift_reported.is_empty());
}

#[test]
fn an_account_with_an_invalid_entry_reports_no_drift() {
    let declared = parse(&config(&json!({"alice": [
        {"repository": OTHER}, {"repository": "http://insecure/x/y"},
    ]})));
    let fake = Fake::new(|_| Ok(Converged::Present));
    fake.registered
        .borrow_mut()
        .insert("alice".into(), vec![(URL.into(), "github.com/acme/widgets".into())]);
    let pass = fake.run(&declared, &index_of(&[]), &mut ReconcileState::default(), 0);
    assert!(pass.drift.is_empty(), "the bad entry may be the one that names it");
}

#[test]
fn a_refusal_names_the_key_backs_off_and_does_not_hold_other_bindings() {
    let declared = parse(&config(&json!({
        "alice": [{"repository": URL}],
        "carol": [{"repository": OTHER}],
    })));
    let fake = Fake::new(|b| {
        if b.account == "alice" {
            anyhow::bail!("Codex account not found")
        }
        Ok(Converged::Registered)
    });
    let mut state = ReconcileState::default();
    let index = index_of(&[]);
    let pass = fake.run(&declared, &index, &mut state, 1_000);
    let [Outcome::Failed { error }, Outcome::Registered] = &outcomes(&pass)[..] else {
        panic!("{:?}", pass.reports)
    };
    assert!(error.starts_with(&format!("{KEY}.alice ({URL}): ")), "{error}");
    assert!(error.contains("Codex account not found"), "{error}");

    // Backoff: no call for alice until it is due; carol is converged again.
    let before = fake.calls();
    let pass = fake.run(&declared, &index, &mut state, 1_060);
    assert!(
        matches!(outcomes(&pass)[0], Outcome::BackingOff { retry_at } if retry_at == 1_000 + BACKOFF_BASE_SECS)
    );
    assert_eq!(fake.calls(), before + 1, "only carol's repeat call");
    let pass = fake.run(&declared, &index, &mut state, 1_000 + BACKOFF_BASE_SECS);
    assert!(matches!(outcomes(&pass)[0], Outcome::Failed { .. }), "due again");
}

#[test]
fn a_held_or_disabled_account_is_skipped_before_any_call() {
    let profiles = tempfile::tempdir().unwrap();
    let held: PathBuf = profiles.path().join("alice");
    std::fs::create_dir_all(&held).unwrap();
    let off = profiles.path().join("bob");
    std::fs::create_dir_all(&off).unwrap();
    let accounts = [
        descriptor("alice", &held, true),
        descriptor("bob", &off, false),
    ];
    let index = index_of(&accounts);
    session_hold::write_hold(&held, session_hold::now_unix_ms()).unwrap();

    let declared = parse(&config(&json!({
        "alice": [{"repository": URL}], "bob": [{"repository": URL}],
    })));
    let fake = Fake::new(|_| panic!("a held or disabled account is never converged"));
    let pass = fake.run(&declared, &index, &mut ReconcileState::default(), 0);
    assert_eq!(
        outcomes(&pass),
        [
            Outcome::Skipped("held (operator stop)"),
            Outcome::Skipped("account disabled")
        ]
    );
}

/// #14287: the config key is an account *reference*; `account_matches_reference`
/// accepts the email as well as the name, so the skip guards must too.
#[test]
fn an_email_spelled_key_is_skipped_when_the_account_is_disabled_or_held() {
    let profiles = tempfile::tempdir().unwrap();
    let held: PathBuf = profiles.path().join("alice");
    std::fs::create_dir_all(&held).unwrap();
    let off = profiles.path().join("bob");
    std::fs::create_dir_all(&off).unwrap();
    let mut alice = descriptor("alice", &held, true);
    alice.email = Some("alice@example.com".into());
    let mut bob = descriptor("bob", &off, false);
    bob.email = Some("Bob@Example.com".into());
    let index = index_of(&[alice, bob]);
    session_hold::write_hold(&held, session_hold::now_unix_ms()).unwrap();

    let declared = parse(&config(&json!({
        "alice@example.com": [{"repository": URL}],
        "bob@example.com": [{"repository": URL}],
    })));
    let fake = Fake::new(|_| panic!("a held or disabled account is never converged"));
    let pass = fake.run(&declared, &index, &mut ReconcileState::default(), 0);
    assert_eq!(
        outcomes(&pass),
        [
            Outcome::Skipped("held (operator stop)"),
            Outcome::Skipped("account disabled")
        ]
    );
    assert_eq!(fake.calls(), 0);
}

#[test]
fn an_email_spelled_key_for_an_enabled_account_still_converges() {
    let profiles = tempfile::tempdir().unwrap();
    let profile = profiles.path().join("alice");
    std::fs::create_dir_all(&profile).unwrap();
    let mut alice = descriptor("alice", &profile, true);
    alice.email = Some("alice@example.com".into());
    let index = index_of(&[alice]);
    let declared = parse(&config(&json!({"alice@example.com": [{"repository": URL}]})));
    let fake = Fake::new(|_| Ok(Converged::Registered));
    let pass = fake.run(&declared, &index, &mut ReconcileState::default(), 0);
    assert_eq!(outcomes(&pass), [Outcome::Registered]);
}

#[test]
fn a_stop_landing_after_the_check_is_honoured_by_the_hold_probe() {
    let profiles = tempfile::tempdir().unwrap();
    let profile = profiles.path().join("alice");
    std::fs::create_dir_all(&profile).unwrap();
    let index = index_of(&[descriptor("alice", &profile, true)]);
    let declared = parse(&config(&json!({"alice": [{"repository": URL}]})));
    let converge = |_: &str, due: &[&Binding], hold: &dyn Fn() -> anyhow::Result<()>| {
        // The operator's `stop` lands between the pass's check and the mutation.
        session_hold::write_hold(&profile, session_hold::now_unix_ms()).unwrap();
        due.iter()
            .map(|_| hold().map(|()| Converged::Registered))
            .collect()
    };
    let registered = |_: &str| Ok(None);
    let mut state = ReconcileState::default();
    let pass = converge_pass(
        &declared,
        &mut Inputs {
            index: &index,
            seat: &|_| None,
            converge_account: &converge,
            ready: &mut |_, _| Unverified,
            registered: &registered,
        },
        &mut state,
        0,
    );
    assert_eq!(outcomes(&pass), [Outcome::Skipped("held (operator stop)")]);
    assert!(
        state.bindings.memory.values().all(|m| m.failures == 0),
        "a hold is not a failure"
    );
}

/// #16550: every due binding of an idle account is converged in ONE call, with
/// per-binding backoff and failure isolation intact and reports in order.
#[test]
fn due_bindings_of_one_account_converge_in_one_batch_with_isolated_failures() {
    let declared = parse(&config(&json!({
        "alice": [{"repository": URL}, {"repository": OTHER}],
        "bob": [{"repository": URL}],
    })));
    let fake = Fake::new(|binding| {
        if binding.repository == OTHER {
            Err(anyhow::anyhow!("slug collision"))
        } else {
            Ok(Converged::Registered)
        }
    });
    let index = AccountIndex::default();
    let mut state = ReconcileState::default();
    let pass = fake.run(&declared, &index, &mut state, 0);
    assert_eq!(
        *fake.batches.borrow(),
        [("alice".to_owned(), 2), ("bob".to_owned(), 1)],
        "one batch per account"
    );
    assert!(matches!(pass.reports[0].outcome, Outcome::Registered));
    assert!(matches!(pass.reports[1].outcome, Outcome::Failed { .. }));
    assert!(matches!(pass.reports[2].outcome, Outcome::Registered));
    // The failed binding alone backs off; its registered sibling is Present next pass.
    let again = fake.run(&declared, &index, &mut state, 1);
    assert!(matches!(again.reports[1].outcome, Outcome::BackingOff { .. }));
    assert_eq!(
        fake.batches.borrow()[2..],
        [("alice".to_owned(), 1), ("bob".to_owned(), 1)],
        "the backing-off binding is not re-offered to alice's batch"
    );
}

/// #16550: an absent account fails EVERY due binding with the typed absence,
/// and each keeps its early-retry wakeup once the account appears.
#[test]
fn an_absent_account_fails_every_due_binding_and_wakes_each_early() {
    let declared = parse(&config(&json!({
        "alice": [{"repository": URL}, {"repository": OTHER}],
    })));
    let present = Rc::new(Cell::new(false));
    let exists = Rc::clone(&present);
    let fake = Fake::new(move |_| {
        if exists.get() {
            Ok(Converged::Registered)
        } else {
            Err(AccountAbsent::ActingRoots.into())
        }
    });
    let index = AccountIndex::default();
    let mut state = ReconcileState::default();
    let pass = fake.run(&declared, &index, &mut state, 0);
    assert!(pass
        .reports
        .iter()
        .all(|r| matches!(r.outcome, Outcome::Failed { .. })));
    present.set(true);
    let pass = fake.run_ready(&declared, &index, &mut state, 1, &mut |_, _| Ready);
    assert_eq!(outcomes(&pass), [Outcome::Registered, Outcome::Registered]);
    assert_eq!(*fake.batches.borrow().last().unwrap(), ("alice".to_owned(), 2));
}

/// #16550: an account name and its email alias are one seat — their due
/// bindings share one batch, and each keeps its own key for backoff/reporting.
#[test]
fn a_name_and_its_email_alias_converge_in_one_batch() {
    let declared = parse(&config(&json!({
        "alice": [{"repository": URL}],
        "alice@example.com": [{"repository": OTHER}],
    })));
    let mut alice = descriptor("alice", Path::new("/profiles/alice"), true);
    alice.email = Some("alice@example.com".into());
    let index = index_of(&[alice]);
    let fake = Fake::new(|binding| {
        if binding.repository == OTHER {
            Err(anyhow::anyhow!("slug collision"))
        } else {
            Ok(Converged::Registered)
        }
    });
    let mut state = ReconcileState::default();
    let pass = fake.run(&declared, &index, &mut state, 0);
    let batches = fake.batches.borrow();
    assert_eq!(batches.len(), 1, "one batch for one seat: {batches:?}");
    assert_eq!(batches[0].1, 2);
    assert!(matches!(pass.reports[0].outcome, Outcome::Registered));
    assert!(matches!(pass.reports[1].outcome, Outcome::Failed { .. }));
    // Backoff stays per declared key: only the alias binding is deferred.
    drop(batches);
    let again = fake.run(&declared, &index, &mut state, 1);
    assert!(matches!(again.reports[1].outcome, Outcome::BackingOff { .. }));
}

#[test]
#[serial_test::serial]
fn a_fallback_only_email_cannot_join_an_acting_seats_batch() {
    use crate::tokens_pool::{account_registry::account_inventory, paths::per_repo_accounts_file};

    let workspace = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let _profiles = crate::tokens_pool::profile_root_env::ProfileRootEnv::set(root.path());
    let profile = root.path().join("alice");
    std::fs::create_dir(&profile).unwrap();
    let inventory = || account_inventory(workspace.path(), AccountProvider::Codex).unwrap();
    let alice = inventory()
        .into_iter()
        .find(|a| a.id.name == "alice")
        .unwrap();
    let email = "old@example.test";
    let mut fallback = alice.clone();
    fallback.email = Some(email.into());
    let index = index_of(&[alice.clone(), fallback]);
    let dir = root.path().join(".private-sessions/alice");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("workspace.json"), json!({
        "schema_version": 1, "account": "alice", "profile": profile,
        "engine": "test", "container": "alice", "repository": URL, "base": "main", "volume": "test"
    }).to_string()).unwrap();

    let declared = parse(&config(&json!({
        "alice": [{"repository": URL}],
        (email): [{"repository": URL}],
    })));
    let mut acting = [(workspace.path().to_path_buf(), vec![alice])];
    let mut state = ReconcileState::default();
    let pass = super::super::converge_bindings(
        &declared,
        &index,
        &acting,
        true,
        &mut |_, _| Unverified,
        &mut state,
        0,
    );
    assert!(matches!(pass.reports[0].outcome, Outcome::Present));
    assert!(matches!(pass.reports[1].outcome, Outcome::Failed { .. }));
    assert_eq!(
        state.bindings.memory[&(email.to_owned(), declared.bindings[1].key.clone())].waiting,
        Some(WaitReason::AccountAbsent)
    );

    let registry = per_repo_accounts_file(workspace.path());
    std::fs::create_dir_all(registry.parent().unwrap()).unwrap();
    std::fs::write(
        registry,
        json!({"version": 1, "accounts": [{
            "provider": "codex", "name": "alice", "credential_kind": "codex_home",
            "credential_reference": "alice", "enabled": true, "email": email
        }]})
        .to_string(),
    )
    .unwrap();
    acting[0].1 = inventory();
    let retry = super::super::converge_bindings(
        &declared,
        &index,
        &acting,
        true,
        &mut |_, _| Unverified,
        &mut state,
        1,
    );
    assert_eq!(outcomes(&retry), [Outcome::Present, Outcome::Present]);
}

#[test]
fn absent_account_across_multiple_bindings_logs_one_warn_on_cold_start_and_recovers() {
    const THIRD: &str = "https://github.com/acme/sprockets";
    const FOURTH: &str = "https://github.com/acme/cogs";

    let declared = parse(&config(&json!({
        "alice": [{"repository": URL}, {"repository": OTHER}, {"repository": THIRD}],
        "bob": [{"repository": URL}, {"repository": OTHER}],
    })));
    let phase = Rc::new(Cell::new(0u8));
    let current = Rc::clone(&phase);
    let fake = Fake::new(move |binding| match (current.get(), binding.account.as_str()) {
        (0, _) => Err(AccountAbsent::ActingRoots.into()),
        (1, "alice") => Err(AccountAbsent::SelectedRoot.into()),
        (1, _) => Err(AccountAbsent::ActingRoots.into()),
        (2, "alice") => Ok(Converged::Registered),
        (2, _) => Err(AccountAbsent::ActingRoots.into()),
        (3, "alice") => Err(AccountAbsent::SelectedRoot.into()),
        _ => Err(AccountAbsent::ActingRoots.into()),
    });
    let index = index_of(&[]);
    let mut state = ReconcileState::default();

    let mut pass = Pass::default();
    let cold_logs = crate::test_log_capture::capture_logs(|| {
        pass = fake.run(&declared, &index, &mut state, 1_000);
    });
    assert_eq!(pass.reports.len(), 5);
    assert!(pass
        .reports
        .iter()
        .all(|r| matches!(r.outcome, Outcome::Failed { .. })));
    assert_eq!(state.bindings.memory.len(), 5);
    assert!(state.bindings.memory.values().all(|m| {
        m.failures == 1
            && m.retry_at == 1_000 + BACKOFF_BASE_SECS
            && m.waiting == Some(WaitReason::AccountAbsent)
    }));

    let cold_warns: Vec<&str> = cold_logs
        .iter()
        .filter(|(level, _)| *level == log::Level::Warn)
        .map(|(_, msg)| msg.as_str())
        .collect();
    let cold_debugs: Vec<&str> = cold_logs
        .iter()
        .filter(|(level, _)| *level == log::Level::Debug)
        .map(|(_, msg)| msg.as_str())
        .collect();
    assert_eq!(cold_warns.len(), 2, "one WARN per absent account: {cold_warns:?}");
    assert!(
        cold_warns[0].contains(&format!("{KEY}.alice (3 bindings, first {URL})"))
            && cold_warns[0].contains("retrying in 120s"),
        "{}",
        cold_warns[0]
    );
    assert!(
        cold_warns[1].contains(&format!("{KEY}.bob (2 bindings, first {URL})"))
            && cold_warns[1].contains("retrying in 120s"),
        "{}",
        cold_warns[1]
    );
    assert_eq!(cold_debugs.len(), 3, "remaining N-1 bindings at DEBUG: {cold_debugs:?}");
    assert!(cold_debugs
        .iter()
        .any(|m| m.contains(&format!("{KEY}.alice ({OTHER})"))));
    assert!(cold_debugs
        .iter()
        .any(|m| m.contains(&format!("{KEY}.alice ({THIRD})"))));
    assert!(cold_debugs
        .iter()
        .any(|m| m.contains(&format!("{KEY}.bob ({OTHER})"))));

    phase.set(1);
    let expanded = parse(&config(&json!({
        "alice": [
            {"repository": URL},
            {"repository": OTHER},
            {"repository": THIRD},
            {"repository": FOURTH},
        ],
        "bob": [{"repository": URL}, {"repository": OTHER}],
    })));
    let retry_logs = crate::test_log_capture::capture_logs(|| {
        pass = fake.run(&expanded, &index, &mut state, 1_000 + BACKOFF_BASE_SECS);
    });
    assert!(pass
        .reports
        .iter()
        .all(|r| matches!(r.outcome, Outcome::Failed { .. })));
    assert!(
        !retry_logs
            .iter()
            .any(|(level, _)| *level == log::Level::Warn),
        "same episode must not re-WARN on retry or newly added binding: {retry_logs:?}"
    );
    let retry_debugs = retry_logs
        .iter()
        .filter(|(level, _)| *level == log::Level::Debug)
        .count();
    assert_eq!(retry_debugs, 6);

    phase.set(2);
    let recovered = fake.run_ready(
        &declared,
        &index,
        &mut state,
        1_000 + BACKOFF_BASE_SECS + 1,
        &mut |account, _| {
            if account == "alice" {
                Ready
            } else {
                Missing
            }
        },
    );
    assert_eq!(
        outcomes(&recovered)[..3],
        [
            Outcome::Registered,
            Outcome::Registered,
            Outcome::Registered
        ]
    );

    phase.set(3);
    let new_episode_logs = crate::test_log_capture::capture_logs(|| {
        pass = fake.run(&declared, &index, &mut state, 1_000 + BACKOFF_BASE_SECS + 2);
    });
    let new_warns: Vec<&str> = new_episode_logs
        .iter()
        .filter(|(level, _)| *level == log::Level::Warn)
        .map(|(_, msg)| msg.as_str())
        .collect();
    let new_debugs: Vec<&str> = new_episode_logs
        .iter()
        .filter(|(level, _)| *level == log::Level::Debug)
        .map(|(_, msg)| msg.as_str())
        .collect();
    assert_eq!(new_warns.len(), 1, "new absence episode warns once: {new_warns:?}");
    assert!(new_warns[0].contains(&format!("{KEY}.alice (3 bindings, first {URL})")));
    assert_eq!(new_debugs.len(), 2, "remaining bindings debugged: {new_debugs:?}");
}

#[test]
fn distinct_per_repo_failures_for_present_account_still_warn_per_binding() {
    const THIRD: &str = "https://github.com/acme/sprockets";

    let declared = parse(&config(&json!({
        "alice": [{"repository": URL}, {"repository": OTHER}, {"repository": THIRD}],
    })));
    let phase = Rc::new(Cell::new(0u8));
    let current = Rc::clone(&phase);
    let fake = Fake::new(move |binding| match (current.get(), binding.repository.as_str()) {
        (_, URL) => Err(anyhow::anyhow!("firewalled repository")),
        (0, OTHER) => Err(anyhow::anyhow!("conflicting base")),
        (_, OTHER) => Err(anyhow::anyhow!("slug collision")),
        (_, _) => Err(anyhow::anyhow!("firewalled repository")),
    });
    let index = index_of(&[]);
    let mut state = ReconcileState::default();

    let mut pass = Pass::default();
    let first_logs = crate::test_log_capture::capture_logs(|| {
        pass = fake.run(&declared, &index, &mut state, 1_000);
    });
    assert!(pass
        .reports
        .iter()
        .all(|r| matches!(r.outcome, Outcome::Failed { .. })));
    let first_warns: Vec<&str> = first_logs
        .iter()
        .filter(|(level, _)| *level == log::Level::Warn)
        .map(|(_, msg)| msg.as_str())
        .collect();
    assert_eq!(first_warns.len(), 3, "each binding WARNs on first failure: {first_warns:?}");
    assert!(first_warns[0].contains(&format!("{KEY}.alice ({URL}): firewalled repository")));
    assert!(first_warns[1].contains(&format!("{KEY}.alice ({OTHER}): conflicting base")));
    assert!(first_warns[2].contains(&format!("{KEY}.alice ({THIRD}): firewalled repository")));

    let repeat_logs = crate::test_log_capture::capture_logs(|| {
        fake.run(&declared, &index, &mut state, 1_000 + BACKOFF_BASE_SECS);
    });
    assert!(
        !repeat_logs
            .iter()
            .any(|(level, _)| *level == log::Level::Warn),
        "unchanged per-repo failures stay at DEBUG: {repeat_logs:?}"
    );
    assert_eq!(
        repeat_logs
            .iter()
            .filter(|(level, _)| *level == log::Level::Debug)
            .count(),
        3
    );

    phase.set(1);
    let changed_logs = crate::test_log_capture::capture_logs(|| {
        fake.run(&declared, &index, &mut state, 1_000 + BACKOFF_BASE_SECS + 240);
    });
    let changed_warns: Vec<&str> = changed_logs
        .iter()
        .filter(|(level, _)| *level == log::Level::Warn)
        .map(|(_, msg)| msg.as_str())
        .collect();
    assert_eq!(changed_warns.len(), 1, "only the changed repo error WARNs: {changed_warns:?}");
    assert!(changed_warns[0].contains(&format!("{KEY}.alice ({OTHER}): slug collision")));
    assert_eq!(
        changed_logs
            .iter()
            .filter(|(level, _)| *level == log::Level::Debug)
            .count(),
        2
    );
}

/// #17464: a refusal the seat hands to every pending binding (a retained
/// stale lease) is one fact about the seat. A pass WARNs it once, naming the
/// seat — a name and its email alias are one seat, a second seat gets its own
/// WARN — while a repository-specific failure in the same batch keeps its own
/// WARN and an already-registered binding still reports `Present`. Every
/// affected binding keeps its own failure, backoff and silent unchanged retry.
#[test]
fn a_retained_stale_lease_refusal_is_warned_once_per_seat_and_pass() {
    const THIRD: &str = "https://github.com/acme/sprockets";
    const FOURTH: &str = "https://github.com/acme/cogs";

    let declared = parse(&config(&json!({
        "alice": [{"repository": URL}, {"repository": OTHER}],
        "alice@example.com": [{"repository": THIRD}, {"repository": FOURTH}],
        "bob": [{"repository": URL}, {"repository": OTHER}],
    })));
    let mut alice = descriptor("alice", Path::new("/profiles/alice"), true);
    alice.email = Some("alice@example.com".into());
    let index = index_of(&[alice]);
    // What `Lease::recover` answers while a worker outlives the job that
    // leased the seat. The next check names the newer exec, so the refusal
    // text changes from check to check.
    let retained = |exec: &str| {
        format!(
            "stale lease still has a surviving or unverified container worker \
             (container exec {exec} is running); retain lease and workspace"
        )
    };
    let phase = Rc::new(Cell::new(0u8));
    let current = Rc::clone(&phase);
    let fake =
        Fake::new(move |binding| match (binding.account.as_str(), binding.repository.as_str()) {
            ("alice", OTHER) => Ok(Converged::Present),
            (_, FOURTH) => Err(anyhow::anyhow!("slug collision")),
            (_, _) if current.get() == 0 || binding.account == "bob" => {
                Err(SeatRefused(retained("7f")).into())
            }
            (_, _) => Err(SeatRefused(retained("9a")).into()),
        });
    let mut state = ReconcileState::default();
    let failure = |outcome: &Outcome| match outcome {
        Outcome::Failed { error } => error.clone(),
        other => panic!("expected a failure, got {other:?}"),
    };
    let warned = |logs: &[(log::Level, String)]| -> Vec<String> {
        logs.iter()
            .filter(|(level, _)| *level == log::Level::Warn)
            .map(|(_, message)| message.clone())
            .collect()
    };
    let debugged = |logs: &[(log::Level, String)]| -> Vec<String> {
        logs.iter()
            .filter(|(level, _)| *level == log::Level::Debug)
            .map(|(_, message)| message.clone())
            .collect()
    };

    // First occurrence: one WARN per seat, naming the seat and the refusal.
    let mut pass = Pass::default();
    let first_logs = crate::test_log_capture::capture_logs(|| {
        pass = fake.run(&declared, &index, &mut state, 1_000);
    });
    assert_eq!(
        *fake.batches.borrow(),
        [("alice".to_owned(), 4), ("bob".to_owned(), 2)],
        "one batch per seat: the alias joins alice's"
    );
    let first = outcomes(&pass);
    assert_eq!(first[1], Outcome::Present, "an already-converged binding");
    assert_eq!(failure(&first[0]), format!("{KEY}.alice ({URL}): {}", retained("7f")));
    assert_eq!(
        failure(&first[2]),
        format!("{KEY}.alice@example.com ({THIRD}): {}", retained("7f"))
    );
    assert_eq!(
        failure(&first[3]),
        format!("{KEY}.alice@example.com ({FOURTH}): slug collision")
    );
    assert_eq!(failure(&first[4]), format!("{KEY}.bob ({URL}): {}", retained("7f")));
    assert_eq!(failure(&first[5]), format!("{KEY}.bob ({OTHER}): {}", retained("7f")));
    let warns = warned(&first_logs);
    assert_eq!(warns.len(), 3, "one per seat, plus the repository failure: {warns:?}");
    assert!(
        warns[0].contains(&format!("{KEY}.alice (2 bindings, first {URL}): {}", retained("7f")))
            && warns[0].contains("retrying in 120s"),
        "{}",
        warns[0]
    );
    assert!(
        warns[1].contains(&format!("{KEY}.alice@example.com ({FOURTH}): slug collision")),
        "the repository-specific failure keeps its own WARN: {}",
        warns[1]
    );
    assert!(
        warns[2].contains(&format!("{KEY}.bob (2 bindings, first {URL}): {}", retained("7f"))),
        "a second seat with the same refusal gets its own WARN: {}",
        warns[2]
    );
    let debugs = debugged(&first_logs);
    assert_eq!(debugs.len(), 2, "the rest of each seat's batch shares its WARN: {debugs:?}");
    assert!(debugs
        .iter()
        .any(|m| m.contains(&format!("{KEY}.alice@example.com ({THIRD}): "))));
    assert!(debugs
        .iter()
        .any(|m| m.contains(&format!("{KEY}.bob ({OTHER}): "))));
    for binding in declared
        .bindings
        .iter()
        .filter(|b| b.repository != OTHER || b.account != "alice")
    {
        let memory = &state.bindings.memory[&(binding.account.clone(), binding.key.clone())];
        assert_eq!(
            memory.failures, 1,
            "{}: each affected binding backs off on its own",
            binding.repository
        );
        assert_eq!(memory.retry_at, 1_000 + BACKOFF_BASE_SECS);
        assert_eq!(memory.waiting, None, "a seat refusal is not polled early");
    }
    let present = &state.bindings.memory
        [&(declared.bindings[1].account.clone(), declared.bindings[1].key.clone())];
    assert!(
        present.failures == 0 && present.retry_at == 0 && present.last_error.is_none(),
        "the present binding keeps no failure: {present:?}"
    );

    // Before the retry is due nothing is offered to the seat again.
    let waiting_logs = crate::test_log_capture::capture_logs(|| {
        pass = fake.run(&declared, &index, &mut state, 1_000 + BACKOFF_BASE_SECS - 1);
    });
    assert_eq!(
        outcomes(&pass),
        [
            Outcome::BackingOff { retry_at: 1_120 },
            Outcome::Present,
            Outcome::BackingOff { retry_at: 1_120 },
            Outcome::BackingOff { retry_at: 1_120 },
            Outcome::BackingOff { retry_at: 1_120 },
            Outcome::BackingOff { retry_at: 1_120 },
        ]
    );
    assert_eq!(
        fake.batches.borrow()[2..],
        [("alice".to_owned(), 1)],
        "only the present binding is re-offered"
    );
    assert!(warned(&waiting_logs).is_empty(), "{waiting_logs:?}");
    assert!(!waiting_logs
        .iter()
        .any(|(_, message)| message.contains("stale lease")));

    // An unchanged refusal retries when due and stays silent.
    let retry_logs = crate::test_log_capture::capture_logs(|| {
        pass = fake.run(&declared, &index, &mut state, 1_000 + BACKOFF_BASE_SECS);
    });
    assert_eq!(outcomes(&pass), first, "the retry reports each binding's own failure");
    assert_eq!(fake.batches.borrow()[3..], [("alice".to_owned(), 4), ("bob".to_owned(), 2)]);
    assert!(warned(&retry_logs).is_empty(), "unchanged retry: {retry_logs:?}");
    let debugs = debugged(&retry_logs);
    assert_eq!(debugs.len(), 5, "each affected binding still reports at DEBUG: {debugs:?}");
    assert!(debugs
        .iter()
        .all(|m| m.contains("stale lease") || m.contains("slug collision")));
    assert!(state
        .bindings
        .memory
        .values()
        .all(|m| m.failures == 0 || m.retry_at == 1_120 + 2 * BACKOFF_BASE_SECS));
    assert_eq!(
        state
            .bindings
            .memory
            .values()
            .map(|m| m.failures)
            .sum::<u32>(),
        10,
        "five affected bindings, two failures each"
    );

    // The next check names a newer exec on alice's seat alone: that seat
    // re-WARNs once, bob's unchanged refusal stays at DEBUG.
    phase.set(1);
    let changed_logs = crate::test_log_capture::capture_logs(|| {
        pass = fake.run(&declared, &index, &mut state, 1_120 + 2 * BACKOFF_BASE_SECS);
    });
    assert_eq!(failure(&outcomes(&pass)[0]), format!("{KEY}.alice ({URL}): {}", retained("9a")));
    assert_eq!(failure(&outcomes(&pass)[5]), format!("{KEY}.bob ({OTHER}): {}", retained("7f")));
    let warns = warned(&changed_logs);
    assert_eq!(warns.len(), 1, "only the seat whose refusal changed: {warns:?}");
    assert!(
        warns[0].contains(&format!("{KEY}.alice (2 bindings, first {URL}): {}", retained("9a")))
            && warns[0].contains("retrying in 480s"),
        "{}",
        warns[0]
    );
    let debugs = debugged(&changed_logs);
    assert_eq!(debugs.len(), 4, "{debugs:?}");
    assert!(debugs
        .iter()
        .any(|m| m.contains(&format!("{KEY}.bob ({URL}): "))));
}
