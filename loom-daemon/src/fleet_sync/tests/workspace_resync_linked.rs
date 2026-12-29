//! A linked consumer (#16389, #16392) through the workspace pass: its
//! payload is the host's own version tree, so a release on this host leaves
//! it exactly as it is, whatever a copy-mode diff would find in it, and
//! nothing holds dispatch into it.

use std::os::unix::fs::symlink;

use super::hold_pass::{hold_pass, verdicts};
use super::*;
use crate::workspace_hold::{HoldKind, Holds, Verdict};

/// Where each link of `layout_version: 1` points inside the channel, for the
/// roots this fixture's payload ships.
const LINKS: &[(&str, &str)] = &[
    (".loom/scripts", "scripts"),
    (".loom/roles", "roles"),
    (".loom/hooks", "hooks"),
    (".loom/docs", "docs"),
    (".loom/runtimes", "runtimes"),
    (".loom/bin", "bin"),
    (".claude/commands/loom", "commands/loom"),
];

/// Switch `repo` to linked mode, as `install.sh --link` would (#16399): a
/// host channel at `<tmp>/link-root/loom/stable/` holding every payload
/// root, each link committed in place of its copy, the copy-mode files linked
/// mode omits removed, and the `L5` marker written. `copied` names the links
/// to leave as the copies they are (a partially linked consumer);
/// `host_layout` is what the channel's `layout_version` says. `stamp` is
/// extra metadata lines, for a marker that still carries a copy-mode stamp.
fn link(fx: &Fixture, repo: &Path, host_layout: u64, copied: &[&str]) {
    link_with(fx, repo, host_layout, copied, "");
}

fn link_with(fx: &Fixture, repo: &Path, host_layout: u64, copied: &[&str], stamp: &str) {
    let root = fx.tmp.path().canonicalize().unwrap().join("link-root");
    let channel = root.join("loom/stable");
    for (_, dir) in LINKS {
        write(&channel.join(dir).join(".keep"), "");
    }
    write(&channel.join("layout_version"), &format!("{host_layout}\n"));
    write(&channel.join("VERSION"), "0.19.900\n");
    for (link, dir) in LINKS {
        if copied.contains(link) {
            continue;
        }
        let _ = fs::remove_dir_all(repo.join(link));
        symlink(channel.join(dir), repo.join(link)).unwrap();
    }
    for omitted in [".loom/README.md", ".loom/pricing.json"] {
        let _ = fs::remove_file(repo.join(omitted));
    }
    let links: Vec<String> = LINKS.iter().map(|(l, _)| format!("\"{l}\"")).collect();
    write(
        &repo.join(INSTALL_METADATA_PATH),
        &format!(
            "{{\n  \"mode\": \"linked\",\n  \"link_root\": \"{}\",\n  \"channel\": \"stable\",\n  \
             \"layout_version\": 1,\n  \"min_version\": \"0.19.772\",\n{stamp}  \"links\": [{}]\n}}\n",
            root.display(),
            links.join(", ")
        ),
    );
}

/// A later release's payload: the one under test plus one more doc.
fn later_defaults(fx: &Fixture) -> PathBuf {
    fn copy(from: &Path, to: &Path) {
        fs::create_dir_all(to).unwrap();
        for entry in fs::read_dir(from).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                copy(&path, &to.join(entry.file_name()));
            } else {
                fs::copy(&path, to.join(entry.file_name())).unwrap();
            }
        }
    }
    let d = fx.tmp.path().canonicalize().unwrap().join("defaults-later");
    copy(&fx.new_defaults, &d);
    write(&d.join("docs/later.md"), "later\n");
    d
}

/// The acceptance criterion: a linked consumer, met by a host on a newer
/// release whose payload differs from the copy it had, is W0, gets no resync
/// commit, and keeps the marker the installer wrote. The same after the host
/// rolls again, and again after a restart.
#[test]
fn a_linked_consumer_is_current_whatever_the_host_runs_and_is_never_resynced() {
    let fx = Fixture::new(STALE);
    fx.push_from_seed("switch to linked mode", |seed| link(&fx, seed, 1, &[]));
    let commits = fx.origin_commits();
    let marker = fx.origin_file(INSTALL_METADATA_PATH);

    // A host on a release whose payload differs from the copied one (`a.sh`,
    // `docs/new.md`): to a copy consumer this is W1 and one resync commit.
    let host = Host::new(&fx, "host-a");
    let pass = host.pass();
    let report = only(&pass);
    assert_eq!(report.state, WState::W0, "{report:?}");
    assert!(reason(report).contains("linked install (layout 1)"), "{}", reason(report));
    assert_eq!(report.installed, None, "a linked marker records no version");
    assert_eq!(fx.origin_commits(), commits, "no resync commit");
    assert_eq!(
        fx.origin_file(INSTALL_METADATA_PATH),
        marker,
        "no copy-mode stamp is written into the marker"
    );
    assert!(host.resync_worktrees().is_empty());
    assert!(fx.forge.calls.borrow().is_empty(), "no claim was asked for");

    // The host rolls to a later release: still nothing.
    let rolled = Host::running(&fx, "host-b", "0.19.900", later_defaults(&fx));
    let pass = rolled.pass();
    let report = only(&pass);
    assert_eq!(report.state, WState::W0, "{report:?}");
    assert_eq!(fx.origin_commits(), commits, "still no resync commit after the roll");
    assert_eq!(fx.origin_file(INSTALL_METADATA_PATH), marker);

    // The next tick, and the first one after a restart, write nothing either.
    rolled.advance(INTERVAL);
    assert_eq!(only(&rolled.pass()).state, WState::W0);
    *rolled.memory.borrow_mut() = Memory::default();
    assert_eq!(only(&rolled.pass()).state, WState::W0);
    assert_eq!(fx.origin_commits(), commits);
    assert_eq!(fx.origin_file(INSTALL_METADATA_PATH), marker);
}

/// Nothing holds a linked consumer, on either copy, whatever the host runs.
/// `Holds` is the state `workspace_hold::apply` publishes from; `hold_for`,
/// which every dispatch path asks, agrees.
#[test]
fn a_linked_consumer_holds_no_dispatch_whatever_the_host_runs() {
    let fx = Fixture::new(STALE);
    fx.push_from_seed("switch to linked mode", |seed| link(&fx, seed, 1, &[]));
    let mut holds = Holds::default();

    let host = Host::new(&fx, "host-a");
    let seen = hold_pass(&host, None, &mut holds);
    assert_eq!(verdicts(&seen), (Verdict::Clear, Verdict::Clear));
    assert!(holds.holds().is_empty(), "no dispatch hold");
    assert!(crate::workspace_hold::hold_for(&host.root).is_none());

    let rolled = Host::running(&fx, "host-b", "0.19.900", later_defaults(&fx));
    let seen = hold_pass(&rolled, None, &mut holds);
    assert_eq!(verdicts(&seen), (Verdict::Clear, Verdict::Clear));
    assert!(holds.holds().is_empty(), "no dispatch hold after the roll");
    assert!(holds.demand().is_none(), "and no roll demand");
    assert!(crate::workspace_hold::hold_for(&rolled.root).is_none());
}

/// The misfire this issue is about, in reverse: a copy consumer held (W4)
/// is switched to linked mode. No resync of this daemon's would ever have
/// cleared that hold, and none is needed: the next pass clears it.
#[test]
fn a_hold_from_before_the_consumer_was_linked_clears() {
    let fx = Fixture::new(Seed {
        version: "0.19.900",
        requires: Some("0.19.890"),
        ..STALE
    });
    let host = Host::new(&fx, "host-a");
    let mut holds = Holds::default();
    let w4 = Verdict::Hold(HoldKind::DaemonTooOld);
    let seen = hold_pass(&host, None, &mut holds);
    assert_eq!(verdicts(&seen), (w4, w4));
    assert_eq!(holds.holds().len(), 1);

    fx.push_from_seed("switch to linked mode", |seed| link(&fx, seed, 1, &[]));
    // The checkout catches up with the default branch, as the checkout step
    // would bring it.
    git(&host.root, &["fetch", "--quiet", "origin"]);
    git(&host.root, &["reset", "--hard", "--quiet", "origin/main"]);
    let seen = hold_pass(&host, None, &mut holds);
    assert_eq!(verdicts(&seen), (Verdict::Clear, Verdict::Clear));
    assert!(holds.holds().is_empty(), "the hold cleared");
    assert!(holds.demand().is_none());
}

/// The hold misfire itself: a linked consumer whose marker still carries a
/// copy-mode stamp, as a daemon before this fix wrote into it. That stamp
/// never follows the channel, so under a floor above it a copy would be W3,
/// and held on both copies. A linked consumer is not, whatever the stamp
/// says: its files are the host's, not the ones the stamp describes.
#[test]
fn a_linked_consumer_with_a_stale_copy_stamp_in_its_marker_is_not_held() {
    let fx = Fixture::new(STALE);
    fx.push_from_seed("switch to linked mode over an old stamp", |seed| {
        link_with(
            &fx,
            seed,
            1,
            &[],
            "  \"loom_version\": \"0.19.100\",\n  \"requires_daemon\": null,\n",
        )
    });
    let host = Host::new(&fx, "host-a");
    let floor = Some("0.19.850");
    let before = fx.origin_head();

    let pass = host.pass_with(Mode::Write, &|| Ok(()), floor);
    let report = only(&pass);
    assert_eq!(report.state, WState::W0, "{report:?}");
    // #17974: a resync would owe this marker a floor (it records none over
    // files that match the payload). A linked consumer's files are the
    // host's, so the gate refuses it before the floor is read: the marker is
    // never restamped, and nothing is claimed.
    assert_eq!(fx.origin_head(), before, "no floor commit over a linked consumer");
    assert!(fx
        .origin_file(INSTALL_METADATA_PATH)
        .contains("\"requires_daemon\": null"));
    assert!(fx.forge.calls.borrow().is_empty());

    let mut holds = Holds::default();
    let seen = hold_pass(&host, floor, &mut holds);
    assert_eq!(verdicts(&seen), (Verdict::Clear, Verdict::Clear));
    assert!(holds.holds().is_empty(), "no W3 hold on a linked consumer");
    assert!(holds.demand().is_none());
}

/// #16408 still holds a linked checkout whose link root is missing on this
/// host: its links are judged before its marker, so a linked consumer's
/// clear (its files are the host's) never hides a host with nothing behind
/// them. The pass itself still writes nothing over it.
#[test]
fn a_linked_consumer_whose_link_root_is_missing_on_this_host_is_still_held() {
    let fx = Fixture::new(STALE);
    fx.push_from_seed("switch to linked mode", |seed| link(&fx, seed, 1, &[]));
    // The host loses its link root: every committed link dangles.
    fs::remove_dir_all(fx.tmp.path().canonicalize().unwrap().join("link-root")).unwrap();
    let commits = fx.origin_commits();
    let host = Host::new(&fx, "host-a");
    let pass = host.pass();
    let report = only(&pass);
    assert_eq!(report.state, WState::Skipped, "{report:?}");
    assert!(reason(report).contains("dangles"), "{}", reason(report));
    assert_eq!(fx.origin_commits(), commits, "no resync commit");

    let mut holds = Holds::default();
    let seen = hold_pass(&host, None, &mut holds);
    assert_eq!(verdicts(&seen), (Verdict::Clear, Verdict::Hold(HoldKind::LinkRootMissing)));
    assert_eq!(holds.holds().len(), 1, "held on the checkout copy");
    assert!(holds.demand().is_none(), "and no roll demand");
}

/// A partially linked consumer, one root left as the copy it was, is not
/// resynced either way: skipped, naming that root, and never overwritten.
/// The copied root is not a W3/W4 copy either, so nothing is held.
#[test]
fn a_partially_linked_consumer_is_skipped_naming_the_copied_root() {
    let fx = Fixture::new(STALE);
    fx.push_from_seed("switch to linked mode, roles left copied", |seed| {
        link(&fx, seed, 1, &[".loom/roles"])
    });
    let commits = fx.origin_commits();
    // The copied root is a directory in the committed tree, not a link.
    let roles = git(&fx.origin, &["ls-tree", "refs/heads/main", "--", ".loom/roles"]);
    assert!(roles.starts_with("040000 "), "{roles}");

    let host = Host::new(&fx, "host-a");
    let pass = host.pass();
    let report = only(&pass);
    assert_eq!(report.state, WState::Skipped, "{report:?}");
    assert!(
        reason(report).contains(".loom/roles is a real directory, not a symlink"),
        "{}",
        reason(report)
    );
    assert_eq!(fx.origin_commits(), commits, "no resync commit");
    assert!(host.resync_worktrees().is_empty());
    assert!(fx.forge.calls.borrow().is_empty());

    let mut holds = Holds::default();
    let seen = hold_pass(&host, None, &mut holds);
    assert_eq!(verdicts(&seen), (Verdict::Clear, Verdict::Clear));
    assert!(holds.holds().is_empty());
}

/// A layout the host channel has moved past: the consumer needs
/// `install.sh --link`, so the pass says so and writes nothing, rather than
/// resync a copy over a linked install.
#[test]
fn a_layout_the_host_channel_no_longer_has_is_named_and_left_alone() {
    let fx = Fixture::new(STALE);
    fx.push_from_seed("switch to linked mode", |seed| link(&fx, seed, 2, &[]));
    let commits = fx.origin_commits();

    let host = Host::new(&fx, "host-a");
    let pass = host.pass();
    let report = only(&pass);
    assert_eq!(report.state, WState::Skipped, "{report:?}");
    assert!(
        reason(report)
            .contains("layout_version 1 differs from the host channel's 2; run install.sh --link"),
        "{}",
        reason(report)
    );
    assert_eq!(fx.origin_commits(), commits, "no resync commit");
    assert!(host.resync_worktrees().is_empty());
}
