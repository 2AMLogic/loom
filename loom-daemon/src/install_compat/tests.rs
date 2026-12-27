#![allow(clippy::unwrap_used)]

use super::*;
use crate::install_compat_harness::{
    floors_above_claim, hard_floors, installed_shell_files, invoked_files_from_source,
    optional_subs, parse_detector_list, subcommand_unrecognized,
};
use crate::test_git_helpers::run as git;
use std::path::PathBuf;

/// Today's `.loom/install-metadata.json` shape (this repo, 2026-10-07): no
/// `requires_daemon`, plus keys the contract does not read.
const TODAY: &str = r#"{
  "loom_version": "0.19.876",
  "loom_commit": "5956544463c35b9708afe5750451deb68f5e6628",
  "install_date": "2026-04-21",
  "installed_files": [
    ".claude/README.md",
    "CLAUDE.md"
  ],
  "last_resync": "2026-10-07",
  "loom_source_remote": "https://github.com/rjwalters/loom.git"
}"#;

fn v(s: &str) -> Version {
    Version::parse(s).unwrap()
}

fn meta(loom_version: Option<&str>, requires_daemon: Option<&str>) -> InstallMeta {
    InstallMeta {
        loom_version: loom_version.map(str::to_string),
        requires_daemon: requires_daemon.map(str::to_string),
        ..InstallMeta::default()
    }
}

/// running 0.19.876, supports_installed 0.19.500, no floor.
fn daemon() -> DaemonCompat {
    DaemonCompat {
        running: v("0.19.876"),
        supports_installed: v("0.19.500"),
        floor: None,
    }
}

// ---- Version ----------------------------------------------------------------

#[test]
fn version_parses_strict_major_minor_patch() {
    assert_eq!(
        Version::parse("0.19.876"),
        Some(Version {
            major: 0,
            minor: 19,
            patch: 876
        })
    );
    assert_eq!(Version::parse(" v1.2.3\n"), Some(v("1.2.3")));
    for bad in [
        "",
        "unknown",
        "1.2",
        "1.2.3.4",
        "1.2.x",
        "1.2.3-rc1",
        "1..3",
        "-1.2.3",
    ] {
        assert_eq!(Version::parse(bad), None, "{bad:?}");
    }
}

#[test]
fn version_orders_numerically_not_lexically() {
    assert!(v("0.19.100") > v("0.19.99"));
    assert!(v("1.0.0") > v("0.99.999"));
    assert_eq!(v("0.19.876").next_patch(), v("0.19.877"));
    assert_eq!(v("0.19.876").to_string(), "0.19.876");
}

// ---- InstallMeta ------------------------------------------------------------

#[test]
fn todays_metadata_parses_and_owes_a_resync() {
    let m = InstallMeta::parse(TODAY).unwrap();
    assert_eq!(m, meta(Some("0.19.876"), None));
    assert_eq!(classify(&m, &DaemonCompat::this_binary(None).unwrap()), Compat::ResyncOwed);
}

#[test]
fn metadata_parses_new_fields_nulls_and_empty_object() {
    let m =
        InstallMeta::parse(r#"{"loom_version":"0.19.877","requires_daemon":"0.19.772"}"#).unwrap();
    assert_eq!(m, meta(Some("0.19.877"), Some("0.19.772")));
    let m = InstallMeta::parse(r#"{"loom_version":null,"requires_daemon":null}"#).unwrap();
    assert_eq!(m, InstallMeta::default());
    assert_eq!(InstallMeta::parse("{}").unwrap(), InstallMeta::default());
    assert!(InstallMeta::parse("[]").is_err());
    assert!(InstallMeta::parse(r#"{"requires_daemon": 5}"#).is_err());
}

// ---- classify: one test per variant, then the boundaries --------------------

#[test]
fn classify_compatible() {
    assert_eq!(
        classify(&meta(Some("0.19.870"), Some("0.19.772")), &daemon()),
        Compat::Compatible
    );
}

#[test]
fn classify_resync_owed() {
    // Absent requires_daemon (every repo before #10716).
    assert_eq!(classify(&meta(Some("0.19.870"), None), &daemon()), Compat::ResyncOwed);
    // Absent or unparseable loom_version.
    assert_eq!(classify(&meta(None, Some("0.19.772")), &daemon()), Compat::ResyncOwed);
    assert_eq!(
        classify(&meta(Some("unknown"), Some("0.19.772")), &daemon()),
        Compat::ResyncOwed
    );
    // Unparseable requires_daemon.
    assert_eq!(
        classify(&meta(Some("0.19.870"), Some("garbage")), &daemon()),
        Compat::ResyncOwed
    );
    assert_eq!(classify(&InstallMeta::default(), &daemon()), Compat::ResyncOwed);
}

/// #17974: over files that equal a payload, the recorded floor has to cover
/// the payload's, or a daemon between the two clears the gate. It is raised,
/// never lowered, and a value that is not a version is no floor.
#[test]
fn floor_owed_raises_to_the_payload_and_never_lowers() {
    let payload = v("0.20.189");
    // Below the payload's: owed, by as much as it was behind.
    assert_eq!(floor_owed(Some("0.20.34"), payload), Some(payload));
    assert_eq!(floor_owed(Some("0.20.188"), payload), Some(payload));
    // No floor on record, in each spelling the contract treats as none.
    for none in [None, Some(""), Some("  "), Some("unknown"), Some("soon")] {
        assert_eq!(floor_owed(none, payload), Some(payload), "{none:?}");
    }
    // Covering it: nothing owed, at or above.
    assert_eq!(floor_owed(Some("0.20.189"), payload), None);
    assert_eq!(floor_owed(Some(" v0.20.189\n"), payload), None);
    assert_eq!(floor_owed(Some("0.20.193"), payload), None);
    assert_eq!(floor_owed(Some("1.0.0"), payload), None);
}

/// #17974: what a daemon between the two minima sees. The copied workspace
/// (`requires_daemon` 0.20.34 over 0.20.189's files) is compatible with a
/// 0.20.187 host, which then runs a prompt calling a verb it lacks; once the
/// floor is what the payload stamps, the same host is held as W4, and a
/// daemon at the floor is dispatched.
#[test]
fn a_raised_floor_holds_a_daemon_between_the_two_minima() {
    let stale = meta(Some("0.20.193"), Some("0.20.34"));
    let raised = meta(Some("0.20.193"), Some("0.20.189"));
    let between = DaemonCompat {
        running: v("0.20.187"),
        supports_installed: v(SUPPORTS_INSTALLED),
        floor: None,
    };
    assert_eq!(classify(&stale, &between), Compat::Compatible);
    assert_eq!(classify(&raised, &between), Compat::NeedsNewerDaemon);
    let at_floor = DaemonCompat {
        running: v("0.20.189"),
        ..between
    };
    assert_eq!(classify(&raised, &at_floor), Compat::Compatible);
}

#[test]
fn held_back_paths_make_an_otherwise_compatible_install_owe_a_resync() {
    // #14434: the stamp advanced past a file the resync withheld.
    let m = InstallMeta::parse(
        r#"{"loom_version":"0.19.870","requires_daemon":"0.19.772","held_back":[".loom/scripts/x.sh"]}"#,
    )
    .unwrap();
    assert_eq!(m.held_back, vec![".loom/scripts/x.sh".to_string()]);
    assert_eq!(classify(&m, &daemon()), Compat::ResyncOwed);
    // Absent or empty `held_back` leaves the classification alone.
    let clean = InstallMeta::parse(
        r#"{"loom_version":"0.19.870","requires_daemon":"0.19.772","held_back":[]}"#,
    )
    .unwrap();
    assert_eq!(classify(&clean, &daemon()), Compat::Compatible);
}

#[test]
fn held_back_is_absent_or_an_array_of_strings_and_outranks_nothing() {
    // What `InstallMeta::parse` documents: absent or `[]` parses, and anything
    // that is not an array of strings is not metadata.
    assert_eq!(InstallMeta::parse(r#"{"held_back":[]}"#).unwrap(), InstallMeta::default());
    assert!(InstallMeta::parse(r#"{"held_back":null}"#).is_err());
    assert!(InstallMeta::parse(r#"{"held_back":"hooks/guard.sh"}"#).is_err());
    assert!(InstallMeta::parse(r#"{"held_back":["hooks/guard.sh",5]}"#).is_err());

    // The version floor and the newer-daemon check still win over it.
    let held = |loom_version: &str, requires_daemon: &str| {
        InstallMeta::parse(&format!(
            r#"{{"loom_version":"{loom_version}","requires_daemon":"{requires_daemon}","held_back":["hooks/guard.sh"]}}"#
        ))
        .unwrap()
    };
    assert_eq!(classify(&held("0.19.400", "0.19.300"), &daemon()), Compat::InstalledTooOld);
    assert_eq!(classify(&held("0.19.900", "0.19.890"), &daemon()), Compat::NeedsNewerDaemon);
}

#[test]
fn classify_installed_too_old() {
    assert_eq!(
        classify(&meta(Some("0.19.400"), Some("0.19.300")), &daemon()),
        Compat::InstalledTooOld
    );
    // Too old wins over the migration rule: no requires_daemon does not excuse it.
    assert_eq!(classify(&meta(Some("0.19.400"), None), &daemon()), Compat::InstalledTooOld);
}

#[test]
fn classify_needs_newer_daemon() {
    assert_eq!(
        classify(&meta(Some("0.19.900"), Some("0.19.890")), &daemon()),
        Compat::NeedsNewerDaemon
    );
    // Wins even without a usable loom_version, and over "too old".
    assert_eq!(classify(&meta(None, Some("0.19.877")), &daemon()), Compat::NeedsNewerDaemon);
    assert_eq!(
        classify(&meta(Some("0.19.1"), Some("0.20.0")), &daemon()),
        Compat::NeedsNewerDaemon
    );
}

#[test]
fn classify_boundary_loom_version_equal_to_supports_installed_is_compatible() {
    assert_eq!(
        classify(&meta(Some("0.19.500"), Some("0.19.400")), &daemon()),
        Compat::Compatible
    );
    assert_eq!(
        classify(&meta(Some("0.19.499"), Some("0.19.400")), &daemon()),
        Compat::InstalledTooOld
    );
}

#[test]
fn classify_boundary_requires_daemon_equal_to_running_is_compatible() {
    assert_eq!(
        classify(&meta(Some("0.19.876"), Some("0.19.876")), &daemon()),
        Compat::Compatible
    );
    assert_eq!(
        classify(&meta(Some("0.19.877"), Some("0.19.877")), &daemon()),
        Compat::NeedsNewerDaemon
    );
}

#[test]
fn classify_boundary_floor_applies_to_installed_versions() {
    let floored = DaemonCompat {
        floor: Some(v("0.19.800")),
        ..daemon()
    };
    assert_eq!(
        classify(&meta(Some("0.19.800"), Some("0.19.772")), &floored),
        Compat::Compatible
    );
    assert_eq!(
        classify(&meta(Some("0.19.799"), Some("0.19.772")), &floored),
        Compat::InstalledTooOld
    );
    // A floor below supports_installed does not loosen it.
    let low = DaemonCompat {
        floor: Some(v("0.1.0")),
        ..daemon()
    };
    assert_eq!(
        classify(&meta(Some("0.19.499"), Some("0.19.400")), &low),
        Compat::InstalledTooOld
    );
}

#[test]
fn classify_identical_versions_everywhere_is_compatible() {
    let same = DaemonCompat {
        running: v("0.19.876"),
        supports_installed: v("0.19.876"),
        floor: Some(v("0.19.876")),
    };
    assert_eq!(classify(&meta(Some("0.19.876"), Some("0.19.876")), &same), Compat::Compatible);
}

// ---- this binary's claims ---------------------------------------------------

#[test]
fn this_binarys_claims_are_versions_and_not_from_the_future() {
    let d = DaemonCompat::this_binary(None).unwrap();
    assert!(d.supports_installed <= d.running.next_patch());
    assert!(v(REQUIRES_DAEMON) <= d.running.next_patch());
}

/// #17032: the ee request-changes handoff is a verb contract a shipped
/// prompt reads. `champion-hold ratification` answers `doctor` and prints
/// its key columns from 0.20.93 (#16715); an older daemon answers `stands`
/// for a head the ee key rejected. v0.20.93 through v0.20.98 shipped that
/// prompt with `requires_daemon` 0.20.92, so a 0.20.92 host was compatible
/// with a 0.20.95 workspace. This payload's claim has to keep covering the
/// handoff, so that pair is held and the host asked to roll.
#[test]
fn requires_daemon_covers_the_ratification_handoff() {
    let handoff = v("0.20.93");
    assert!(
        v(REQUIRES_DAEMON) >= handoff,
        "REQUIRES_DAEMON {REQUIRES_DAEMON} is below loom-daemon {handoff}, the first release \
         whose champion-hold ratification verb answers doctor"
    );
    let stale = DaemonCompat {
        running: v("0.20.92"),
        supports_installed: v(SUPPORTS_INSTALLED),
        floor: None,
    };
    // What v0.20.95 shipped: the hole the incident went through.
    assert_eq!(classify(&meta(Some("0.20.95"), Some("0.20.92")), &stale), Compat::Compatible);
    // The same workspace as this payload stamps it: held, and a roll demand.
    let installed = meta(Some("0.20.95"), Some(REQUIRES_DAEMON));
    assert_eq!(classify(&installed, &stale), Compat::NeedsNewerDaemon);
    // A daemon at the claim carries the handoff and is dispatched.
    let capable = DaemonCompat {
        running: v(REQUIRES_DAEMON),
        ..stale
    };
    assert_eq!(classify(&installed, &capable), Compat::Compatible);
}

const CHAMPION_RECENCY_MINIMUM: &str = "0.20.189";

/// #17966: the short Champion contract (`defaults/roles/minimal/champion.md`,
/// the one the default `auto` profile runs) gates every merge on
/// `champion-hold recency` (#17869), which v0.20.188 lacks. A workspace
/// recording 0.20.34 could dispatch a worker that lacks the verb, one
/// possible cause of the `facts_unread` failures. The payload's claim must
/// cover the verb so such a worker is held and asked to roll.
#[test]
fn requires_daemon_covers_the_champion_hold_recency_gate() {
    let recency = v(CHAMPION_RECENCY_MINIMUM);
    assert!(
        v(REQUIRES_DAEMON) >= recency,
        "REQUIRES_DAEMON {REQUIRES_DAEMON} is below loom-daemon {recency}, the first release \
         with champion-hold recency"
    );
    let stale = DaemonCompat {
        running: v("0.20.188"),
        supports_installed: v(SUPPORTS_INSTALLED),
        floor: None,
    };
    // A workspace recording 0.20.34 is compatible even with a worker that
    // lacks the verb.
    assert_eq!(classify(&meta(Some("0.20.192"), Some("0.20.34")), &stale), Compat::Compatible);
    // The same workspace as this payload stamps it: held, and a roll demand.
    let installed = meta(Some("0.20.192"), Some(REQUIRES_DAEMON));
    assert_eq!(classify(&installed, &stale), Compat::NeedsNewerDaemon);
    // A daemon at the claim carries the verb and is dispatched.
    let capable = DaemonCompat {
        running: v(REQUIRES_DAEMON),
        ..stale
    };
    assert_eq!(classify(&installed, &capable), Compat::Compatible);
}

/// #17966: the source checkout must always cover the published Champion
/// recency requirement. A new claim for exactly the next patch is
/// provisional until the version bump publishes it (#17974). Once the
/// source version reaches the claim, its stamp must cover that claim too.
fn source_stamp_covers_floor(recorded: Version, claim: Version, release: Version) -> bool {
    recorded >= v(CHAMPION_RECENCY_MINIMUM) && (recorded >= claim || claim == release.next_patch())
}

#[test]
fn this_repos_install_metadata_covers_requires_daemon() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(INSTALL_METADATA_PATH);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let meta = InstallMeta::parse(&text).unwrap();
    let recorded = meta
        .requires_daemon
        .as_deref()
        .and_then(Version::parse)
        .unwrap_or_else(|| panic!("{} records no requires_daemon: {text}", path.display()));
    let claim = v(REQUIRES_DAEMON);
    let release = v(env!("CARGO_PKG_VERSION"));
    assert!(
        source_stamp_covers_floor(recorded, claim, release),
        "{} records requires_daemon {recorded} at source version {release}; the stamp must \
         cover Champion recency ({CHAMPION_RECENCY_MINIMUM}) and the published floor {claim}. \
         Only the next patch's floor can wait for the version bump.",
        path.display()
    );
}

#[test]
fn the_source_stamp_may_wait_for_only_the_provisional_next_patch_floor() {
    let release = v("1.0.0");
    let next = release.next_patch();
    let previous_floor = v(CHAMPION_RECENCY_MINIMUM);
    assert!(source_stamp_covers_floor(previous_floor, next, release));
    assert!(!source_stamp_covers_floor(v("0.20.34"), next, release));
    assert!(!source_stamp_covers_floor(previous_floor, next.next_patch(), release));
    assert!(!source_stamp_covers_floor(previous_floor, release, release));
    assert!(!source_stamp_covers_floor(previous_floor, next, next));
    assert!(source_stamp_covers_floor(next, next, next));
}

#[test]
fn strict_base_install_requires_a_newer_daemon_than_0_20_121() {
    // main at fd239a566 already built as 0.20.121 and still held a BEHIND
    // branch without updating it. The installed Judge and Champion rely on that update.
    let installed = meta(Some(REQUIRES_DAEMON), Some(REQUIRES_DAEMON));
    let old_executor = DaemonCompat {
        running: v("0.20.121"),
        supports_installed: v(SUPPORTS_INSTALLED),
        floor: None,
    };
    assert_eq!(classify(&installed, &old_executor), Compat::NeedsNewerDaemon);
}

#[test]
fn protected_second_review_prompts_require_a_newer_daemon_than_0_20_139() {
    let installed = meta(Some("0.20.140"), Some(REQUIRES_DAEMON));
    let released_daemon = DaemonCompat {
        running: v("0.20.139"),
        ..daemon()
    };
    assert_eq!(classify(&installed, &released_daemon), Compat::NeedsNewerDaemon);
}

#[test]
fn guide_plan_comparison_requires_a_newer_daemon_than_0_20_151() {
    let installed = meta(Some(REQUIRES_DAEMON), Some(REQUIRES_DAEMON));
    let released_daemon = DaemonCompat {
        running: v("0.20.151"),
        ..daemon()
    };
    assert_eq!(classify(&installed, &released_daemon), Compat::NeedsNewerDaemon);
}

/// #17754: `champion-protected-merge.md` calls `main-ci-watch register`, and
/// the verb (#16776) reached `main` after v0.20.175 was cut. A daemon of
/// 0.20.175 or older refuses it as unrecognized, so this payload's claim has
/// to hold that host and ask it to roll.
#[test]
fn protected_merge_prompt_requires_a_newer_daemon_than_0_20_175() {
    let installed = meta(Some(REQUIRES_DAEMON), Some(REQUIRES_DAEMON));
    let released_daemon = DaemonCompat {
        running: v("0.20.175"),
        supports_installed: v(SUPPORTS_INSTALLED),
        floor: None,
    };
    assert_eq!(classify(&installed, &released_daemon), Compat::NeedsNewerDaemon);
    // A daemon at the claim carries the verb and is dispatched.
    let capable = DaemonCompat {
        running: v(REQUIRES_DAEMON),
        ..released_daemon
    };
    assert_eq!(classify(&installed, &capable), Compat::Compatible);
}

#[test]
fn requires_daemon_line_keeps_the_shape_the_installer_reads() {
    // scripts/install/loom-source-path.sh reads this line with sed.
    let line = format!("\npub const REQUIRES_DAEMON: &str = \"{REQUIRES_DAEMON}\";\n");
    assert!(include_str!("../install_compat.rs").contains(&line));
}

#[test]
fn invoked_file_markers_parse_back_to_the_constant() {
    let parsed = invoked_files_from_source(include_str!("../install_compat.rs")).unwrap();
    assert_eq!(parsed, DAEMON_INVOKED_INSTALLED_FILES);
    assert_eq!(invoked_files_from_source("pub const X: u8 = 1;"), None);
}

#[test]
fn every_invoked_file_ships_in_defaults() {
    let defaults = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../defaults");
    for f in DAEMON_INVOKED_INSTALLED_FILES {
        let rel = f.strip_prefix(".loom/").unwrap();
        assert!(defaults.join(rel).is_file(), "{f} is not shipped as defaults/{rel}");
    }
}

/// #10868: the CI harness makes the same check (`install-compat check`), but
/// in a job that is not required. This is the copy `cargo test` runs. It uses
/// the harness's own walk and floor parser, so the two cannot disagree about
/// which files count.
#[test]
fn no_shipped_hard_floor_is_above_requires_daemon() {
    let defaults = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../defaults");
    let scripts = installed_shell_files(&defaults).unwrap();
    let floors = scripts
        .iter()
        .filter_map(|f| std::fs::read_to_string(f).ok())
        .flat_map(|text| hard_floors(&text))
        .count();
    assert!(
        floors > 0,
        "found no `# requires-daemon: <sub> >= <version>` floor under {} ({} shell files): \
         the walk or the marker changed, and this test would pass on anything",
        defaults.display(),
        scripts.len()
    );
    let over = floors_above_claim(&defaults, &scripts, v(REQUIRES_DAEMON));
    assert!(
        over.is_empty(),
        "raise REQUIRES_DAEMON in install_compat.rs to the highest floor \
         (defaults/docs/release-cadence.md, \"Compatibility contract\"):\n{}",
        over.join("\n")
    );
}

#[test]
fn a_floor_above_the_claim_is_reported_and_test_suites_are_not_walked() {
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("defaults");
    std::fs::create_dir_all(tree.join("scripts/tests")).unwrap();
    std::fs::write(
        tree.join("scripts/a.sh"),
        "# requires-daemon: forge >= 0.19.707\n# requires-daemon: lease >= 0.19.900\n",
    )
    .unwrap();
    std::fs::write(tree.join("scripts/tests/t.sh"), "# requires-daemon: x >= 9.9.9\n").unwrap();
    std::fs::write(tree.join("scripts/notes.md"), "# requires-daemon: y >= 9.9.9\n").unwrap();
    let scripts = installed_shell_files(&tree).unwrap();
    assert_eq!(scripts, [tree.join("scripts/a.sh")]);

    let over = floors_above_claim(&tree, &scripts, v("0.19.772"));
    assert_eq!(over.len(), 1, "{over:?}");
    assert!(over[0].contains("defaults/scripts/a.sh"), "{over:?}");
    assert!(over[0].contains("lease >= 0.19.900"), "{over:?}");
    assert!(over[0].contains("above REQUIRES_DAEMON 0.19.772"), "{over:?}");

    // At the floor is not above it.
    assert!(floors_above_claim(&tree, &scripts, v("0.19.900")).is_empty());
}

// ---- harness parsing --------------------------------------------------------

#[test]
fn markers_split_into_hard_floors_and_optional() {
    let text = "\
# requires-daemon: forge >= 0.19.707   note
    # requires-daemon: merge-pr >= 0.19.763
# requires-daemon: release-explain optional  degrades
# requires-daemon: <subcommand> >= <version>   template line
echo '# requires-daemon: not-a-marker >= 9.9.9'
";
    assert_eq!(
        hard_floors(text),
        vec![
            ("forge".to_string(), v("0.19.707")),
            ("merge-pr".to_string(), v("0.19.763"))
        ]
    );
    assert_eq!(optional_subs(text).into_iter().collect::<Vec<_>>(), vec!["release-explain"]);
}

#[test]
fn detector_list_lines_parse_to_file_and_subcommand() {
    let out = "/tmp/x/defaults/scripts/a.sh:12\tforge\ndefaults/hooks/b.sh:3\tsecret-scan\njunk\n";
    assert_eq!(
        parse_detector_list(out),
        vec![
            (PathBuf::from("/tmp/x/defaults/scripts/a.sh"), "forge".to_string()),
            (PathBuf::from("defaults/hooks/b.sh"), "secret-scan".to_string()),
        ]
    );
}

#[test]
fn only_claps_refusal_counts_as_a_missing_subcommand() {
    assert!(subcommand_unrecognized(
        "error: unrecognized subcommand 'gh-shim'\n\nUsage: loom-daemon [COMMAND]\n"
    ));
    // A pre-clap subcommand's own usage, exit 2, is present.
    assert!(!subcommand_unrecognized("usage: loom-daemon gh-shim path|session-env|status\n"));
    assert!(!subcommand_unrecognized(""));
}

// ---- reader -----------------------------------------------------------------

fn repo_with_origin_main(metadata: Option<&str>) -> tempfile::TempDir {
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path();
    git(dir, &["init", "-q", "-b", "main"]);
    std::fs::write(dir.join("README"), "x\n").unwrap();
    if let Some(m) = metadata {
        std::fs::create_dir(dir.join(".loom")).unwrap();
        std::fs::write(dir.join(INSTALL_METADATA_PATH), m).unwrap();
    }
    git(dir, &["add", "-A"]);
    git(
        dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            "init",
        ],
    );
    git(dir, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    tmp
}

#[test]
fn reader_reads_the_default_branch_not_the_working_tree() {
    let repo = repo_with_origin_main(Some(TODAY));
    // A local edit the default branch does not carry is invisible to the reader.
    std::fs::write(repo.path().join(INSTALL_METADATA_PATH), r#"{"loom_version":"9.9.9"}"#).unwrap();
    let m = read_default_branch(repo.path()).unwrap().unwrap();
    assert_eq!(m, meta(Some("0.19.876"), None));
}

#[test]
fn reader_prefers_origin_head() {
    let repo = repo_with_origin_main(Some(TODAY));
    let dir = repo.path();
    std::fs::write(
        dir.join(INSTALL_METADATA_PATH),
        r#"{"loom_version":"0.19.900","requires_daemon":"0.19.880"}"#,
    )
    .unwrap();
    git(
        dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qam",
            "trunk",
        ],
    );
    git(dir, &["update-ref", "refs/remotes/origin/trunk", "HEAD"]);
    git(
        dir,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/trunk",
        ],
    );
    assert_eq!(
        read_default_branch(dir).unwrap().unwrap(),
        meta(Some("0.19.900"), Some("0.19.880"))
    );
}

#[test]
fn reader_returns_none_without_metadata_and_errors_without_a_branch() {
    let repo = repo_with_origin_main(None);
    assert_eq!(read_default_branch(repo.path()).unwrap(), None);
    git(repo.path(), &["update-ref", "-d", "refs/remotes/origin/main"]);
    assert!(read_default_branch(repo.path()).is_err());
    assert!(read_at_ref(repo.path(), "no-such-ref").is_err());
}

#[test]
fn reader_rejects_malformed_metadata() {
    let repo = repo_with_origin_main(Some("{not json"));
    assert!(read_default_branch(repo.path()).is_err());
}

/// Pins the `capabilities --json` / `install-compat show --json` schema
/// (#12939). The shell side reads `payload_identity` and `schema_version`;
/// removing or renaming a key is a `CAPABILITIES_SCHEMA_VERSION` bump.
#[test]
fn capabilities_json_schema_is_pinned() {
    let d = daemon();
    let obj = capabilities_json(&d, None);
    let mut keys: Vec<&str> = obj
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "classification",
            "installed",
            "invoked_files",
            "payload_identity",
            "requires_daemon",
            "running",
            "schema_version",
            "supports_installed",
            "tools_commands",
        ]
    );
    assert_eq!(obj["schema_version"], CAPABILITIES_SCHEMA_VERSION);
    assert_eq!(obj["payload_identity"], payload_identity());
    assert!(obj["installed"].is_null() && obj["classification"].is_null());

    let m = meta(Some("0.19.700"), Some(REQUIRES_DAEMON));
    let with = capabilities_json(&d, Some(&m));
    assert_eq!(with["installed"]["loom_version"], "0.19.700");
    assert!(with["classification"].is_string());
}
