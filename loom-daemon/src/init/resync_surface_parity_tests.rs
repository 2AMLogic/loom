//! Parity tests for the resync-managed *surface* allowlist (#9345).
//!
//! `defaults/scripts/resync-installed.sh` decides which paths its own run
//! wrote; `defaults/scripts/land-resync-commit.sh` decides which paths it is
//! willing to commit. Those two lists must name the same surfaces — but they
//! are two hand-maintained `case` statements in two shell files, and they
//! silently drifted: `resync-installed.sh` grew `.agents/skills/*` (#8673),
//! the managed `.gitignore` block refresh (#4280) and the nested
//! `biome.jsonc` payloads (#6031) without `land-resync-commit.sh`'s mirror
//! following. The observable failure was `land-resync-commit.sh` refusing its
//! own sibling's ordinary output as "non-resync dirt" on every repo where
//! those surfaces existed — i.e. all of them — so the documented one-command
//! land path required manual intervention instead.
//!
//! These tests are the forcing function: adding a surface to one script
//! without the other fails CI here rather than at an operator's terminal.
//! Same reasoning, and same shape, as `credential_class_tests.rs` — shell
//! cannot `source` Rust and a consumer repo has no Rust to ask, so each copy
//! stays literal and the *agreement* is what gets machine-checked.
//!
//! #16336 adds a second agreement, at the bottom of this file: which
//! already-absent `installed_files` entries each side's manifest prune may
//! drop. The daemon decides through `surfaces::manifest_prune_eligible()`
//! over `payload::resync_roots()`, the shell through
//! `_manifest_prune_source_path()` plus the shared
//! `_is_loom_pure_copy_surface_path()`; the tests compare the two sets in
//! both directions.
//!
//! #17432 adds a third, mid-file: which surfaces the two shell STAGING
//! classifiers accept, checked against the write inventory in both
//! directions, so a surface missing from both at once cannot pass unnoticed
//! again.

use std::collections::BTreeSet;

const LAND_RESYNC_COMMIT: &str = include_str!("../../../defaults/scripts/land-resync-commit.sh");
const RESYNC_INSTALLED: &str = include_str!("../../../defaults/scripts/resync-installed.sh");

/// The patterns of the FIRST `case` arm inside `<fn_name>()`.
///
/// Deliberately tolerant of how the two scripts actually spell their arms:
/// one pattern list on a single line, or several `\`-continued lines, with
/// comment lines interleaved between `case ... in` and the arm (both forms
/// occur). Parsing stops at the `)` that closes the pattern list, so comment
/// prose containing parentheses above it cannot confuse the scan.
fn case_patterns(content: &str, fn_name: &str) -> BTreeSet<String> {
    let needle = format!("\n{fn_name}() {{\n");
    let start = content
        .find(&needle)
        .unwrap_or_else(|| panic!("{fn_name}() must be defined (as `{fn_name}() {{`)"));
    let body = &content[start + needle.len()..];

    let mut seen_case = false;
    let mut collected = String::new();
    let mut closed = false;
    for line in body.lines() {
        let t = line.trim();
        if !seen_case {
            assert!(!t.starts_with('}'), "{fn_name}() ended before any `case ... in`");
            if t.starts_with("case ") && t.ends_with(" in") {
                seen_case = true;
            }
            continue;
        }
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        collected.push(' ');
        if let Some(idx) = t.find(')') {
            collected.push_str(&t[..idx]);
            closed = true;
            break;
        }
        collected.push_str(t.trim_end_matches('\\'));
    }
    assert!(seen_case, "{fn_name}() must contain a `case ... in`");
    assert!(closed, "{fn_name}()'s first case arm must be closed with `)`");

    collected
        .split('|')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Everything `resync-installed.sh` classifies as its own output: the
/// directory-shaped "pure copy" surfaces plus the single-file cases.
fn resync_installed_surfaces() -> BTreeSet<String> {
    let mut set = case_patterns(RESYNC_INSTALLED, "_is_loom_pure_copy_surface_path");
    set.extend(case_patterns(RESYNC_INSTALLED, "collect_resync_dirt"));
    set
}

/// Literal surface paths checked via `is_ignored "<path>"` in
/// `resync-installed.sh` outside `collect_resync_dirt()` (such as hook-wiring
/// configs and install-time-only migrations).
fn resync_installed_literal_pin_surfaces() -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    for line in RESYNC_INSTALLED.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            continue;
        }
        let mut rest = trimmed;
        while let Some(idx) = rest.find("is_ignored \"") {
            let after = &rest[idx + "is_ignored \"".len()..];
            let Some(end) = after.find('"') else {
                break;
            };
            let arg = &after[..end];
            if !arg.is_empty() && !arg.contains('$') {
                set.insert(arg.to_string());
            }
            rest = &after[end + 1..];
        }
    }
    set
}

#[test]
fn land_allowlist_matches_resync_installed_surfaces() {
    assert_eq!(
        case_patterns(LAND_RESYNC_COMMIT, "is_resync_surface_path"),
        resync_installed_surfaces(),
        "defaults/scripts/land-resync-commit.sh's is_resync_surface_path() has drifted from \
         defaults/scripts/resync-installed.sh's own surface classification \
         (_is_loom_pure_copy_surface_path + collect_resync_dirt). A surface resync writes but \
         land refuses is an operator-visible break in the documented land path (#9345); a \
         surface land accepts but resync never writes lets unrelated dirt into a \
         `chore: resync` commit. Keep the two lists identical."
    );
}

#[test]
fn the_two_surfaces_9345_reported_missing_are_present() {
    // Named explicitly so a future "simplification" of either list cannot
    // quietly drop the pair that caused the incident.
    let land = case_patterns(LAND_RESYNC_COMMIT, "is_resync_surface_path");
    for required in [".agents/skills/*", ".gitignore"] {
        assert!(
            land.contains(required),
            "{required} must stay in land-resync-commit.sh's is_resync_surface_path() (#9345)"
        );
    }
}

// ---------- staging parity (#17432) ----------
//
// The tests above pin which surfaces each side WRITES. Which surfaces each
// STAGING classifier accepts is a third pair of hand-maintained lists:
// `collect_resync_dirt()` decides what resync's own printed `git add --`
// recipe names, `is_resync_surface_path()` what land-resync-commit.sh will
// commit. `land_allowlist_matches_resync_installed_surfaces` compares those
// two with each other only, so `.agents/hooks.json` was missing from both at
// once: the run that had just written the registration printed a recipe
// without it and warned about its own output, and the landing helper refused
// it as "non-resync dirt" (#17432). Here the ground truth is the write
// inventory -- the roots the daemon resync diffs, which the #10895 test ties
// to the script -- and the agreement is checked in both directions: a surface
// a resync writes is staged by both classifiers or is declared below, and
// nothing else is staged.

/// Inventory surfaces that neither shell classifier stages, each with why.
/// An exact path, never a pattern: a declaration cannot make a neighbour
/// eligible.
const NOT_STAGED: &[(&str, &str)] = &[
    (
        ".claude/settings.json",
        "the repo's own settings: the resync only merges Loom's hook entries into it \
         (#13793), and staging the whole file would carry an operator's uncommitted \
         permission or hook edit into a `chore: resync` commit",
    ),
    (
        ".loom/AGENTS.md",
        "the shell only creates it when absent (#13576) and never rewrites a present copy; \
         neither staging classifier has ever named it, the difference \
         test-resync-pr-upstream-defects.sh already records between its own classifier and \
         land's list (#17435)",
    ),
    (
        ".loom/credentials.md.example",
        "a root only because surface_roots() walks defaults/.loom/, like its prune \
         declaration above; the shell resync has no writer for it",
    ),
];

/// The manifest entry that stands for an inventory surface: a child of a
/// root the payload populates with files UNDER it, the root's own path
/// otherwise (see `tree_roots`).
fn inventory_entry(surface: &str, trees: &BTreeSet<String>) -> String {
    if trees.contains(surface) {
        format!("{surface}/probe")
    } else {
        surface.to_string()
    }
}

/// Every surface a resync writes is staged by both shell classifiers, or is
/// declared in [`NOT_STAGED`] with a reason that cannot rot; and no pattern
/// either classifier stages names a surface no resync writes.
#[test]
fn every_resync_surface_is_staged_by_both_shell_classifiers_or_declared() {
    use super::payload::surfaces::INSTALL_TIME_ONLY;

    let defaults = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../defaults");
    let mut inventory = super::payload::resync_roots(&defaults);
    inventory.push(crate::install_compat::INSTALL_METADATA_PATH.to_string());
    let trees = tree_roots(&inventory);

    let land = case_patterns(LAND_RESYNC_COMMIT, "is_resync_surface_path");
    let resync = resync_installed_surfaces();
    let declared: BTreeSet<&str> = NOT_STAGED.iter().map(|(p, _)| *p).collect();

    for surface in &inventory {
        let entry = inventory_entry(surface, &trees);
        let staged = matches_arm(&entry, &land) && matches_arm(&entry, &resync);
        assert!(
            staged || declared.contains(surface.as_str()),
            "a resync writes {surface}, but the shell staging classifiers do not both name \
             it (land-resync-commit.sh's is_resync_surface_path(): {}, \
             resync-installed.sh's collect_resync_dirt()/_is_loom_pure_copy_surface_path(): \
             {}). The run's printed `git add --` recipe leaves the file out and \
             land-resync-commit.sh refuses it as \"non-resync dirt\" (#17432). Add it to \
             both, or declare it in NOT_STAGED with why.",
            if matches_arm(&entry, &land) {
                "names it"
            } else {
                "omits it"
            },
            if matches_arm(&entry, &resync) {
                "names it"
            } else {
                "omits it"
            },
        );
    }

    // A declaration is exact and current: the surface is still written, is
    // still staged by neither classifier, and says why.
    for (surface, reason) in NOT_STAGED {
        assert!(!reason.trim().is_empty(), "{surface} needs a reason");
        assert!(
            inventory.iter().any(|r| r == surface),
            "{surface} is declared not staged, but no resync writes it any more; drop the \
             declaration"
        );
        let entry = inventory_entry(surface, &trees);
        assert!(
            !matches_arm(&entry, &land) && !matches_arm(&entry, &resync),
            "{surface} is declared not staged, but a shell classifier names it now; drop \
             the declaration"
        );
    }

    // And nothing else: a pattern both classifiers happen to agree on is not
    // evidence that a resync writes it.
    for pattern in land.union(&resync) {
        let root = pattern.trim_end_matches("/*");
        assert!(
            inventory.iter().any(|r| r == root)
                || INSTALL_TIME_ONLY.iter().any(|(p, _)| *p == root),
            "the shell staging classifiers name {pattern}, which no resync writes: an \
             unrelated path would become eligible for a `chore: resync` commit"
        );
    }
}

/// Named explicitly, so a future "simplification" of either list -- or a new
/// entry in [`NOT_STAGED`] -- cannot quietly drop the one surface #17432 is
/// about.
#[test]
fn the_registration_17432_reported_missing_is_staged_by_both_classifiers() {
    let path = ".agents/hooks.json";
    for (script, patterns) in [
        (
            "defaults/scripts/land-resync-commit.sh's is_resync_surface_path()",
            case_patterns(LAND_RESYNC_COMMIT, "is_resync_surface_path"),
        ),
        (
            "defaults/scripts/resync-installed.sh's collect_resync_dirt()",
            case_patterns(RESYNC_INSTALLED, "collect_resync_dirt"),
        ),
    ] {
        assert!(matches_arm(path, &patterns), "{path} must stay in {script} (#17432)");
    }
    assert!(
        !NOT_STAGED.iter().any(|(p, _)| *p == path),
        "{path} is the registration resync itself writes; declaring it not staged \
         reintroduces #17432"
    );
}

/// Does the daemon resync cover the script's surface pattern `pattern`
/// (`.loom/hooks/*`, `.gitignore`)? Covered means one of the roots the
/// payload diff walks, or the stamp it writes itself.
fn daemon_covers(pattern: &str, roots: &[String]) -> bool {
    let path = pattern.trim_end_matches("/*");
    path == crate::install_compat::INSTALL_METADATA_PATH || roots.iter().any(|r| r == path)
}

/// #10895 (the "one table" ask of #8952): every surface `resync-installed.sh`
/// writes is either refreshed by the daemon resync (`payload::surfaces`) or
/// named in its install-time-only list with a reason. A surface added to the
/// script and to neither fails here, instead of silently staying stale in
/// every repo once the script stops being run fleet-wide.
#[test]
fn every_script_surface_is_covered_by_the_daemon_or_declared_install_time_only() {
    use super::payload::surfaces::{EXTRA_SURFACES, INSTALL_TIME_ONLY};

    let defaults = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../defaults");
    let roots = super::payload::resync_roots(&defaults);
    let install_time: BTreeSet<&str> = INSTALL_TIME_ONLY.iter().map(|(p, _)| *p).collect();

    let literal_pins = resync_installed_literal_pin_surfaces();
    for expected in [
        "package.json",
        ".claude/settings.json",
        ".agents/hooks.json",
    ] {
        assert!(
            literal_pins.contains(expected),
            "expected literal is_ignored surface {expected} in resync-installed.sh: {literal_pins:?}"
        );
    }

    let script_surfaces: BTreeSet<String> = resync_installed_surfaces()
        .into_iter()
        .chain(literal_pins)
        .collect();

    let undecided: Vec<String> = script_surfaces
        .into_iter()
        .filter(|p| !daemon_covers(p, &roots) && !install_time.contains(p.as_str()))
        .collect();
    assert!(
        undecided.is_empty(),
        "resync-installed.sh writes {undecided:?}, which the daemon resync neither covers \
         (loom-daemon/src/init/payload/surfaces.rs: EXTRA_SURFACES) nor declares install-time \
         only (INSTALL_TIME_ONLY, with a reason). Decide it in one of the two."
    );

    for (path, reason) in INSTALL_TIME_ONLY {
        assert!(!reason.trim().is_empty(), "{path} needs a reason");
        assert!(
            !roots.iter().any(|r| r == path),
            "{path} is declared install-time only but the daemon resync diffs it"
        );
    }
    // The surfaces #10895 moved under the daemon stay there, and the ones it
    // deliberately left stay declared.
    for covered in [
        ".agents/skills",
        ".gitignore",
        ".loom/CLAUDE.md",
        ".claude/biome.jsonc",
        ".claude/agents",
        ".claude/settings.json",
        ".agents/hooks.json",
    ] {
        assert!(EXTRA_SURFACES.iter().any(|s| s.path == covered), "{covered}");
    }
    for left in [
        ".loom/config.json",
        "package.json",
        "CLAUDE.md",
        ".gitattributes",
    ] {
        assert!(install_time.contains(left), "{left}");
    }
}

/// The operator-facing copy of the same recipe. `.loom/docs/troubleshooting.md`
/// is a tracked symlink to this file, so an operator on any consumer repo
/// reads (and copy-pastes) exactly these bytes — which makes a stale recipe
/// here just as live a leak path as one the script prints itself.
const TROUBLESHOOTING_DOC: &str = include_str!("../../../defaults/docs/troubleshooting.md");

#[test]
fn no_exclusion_based_staging_recipe_anywhere_an_operator_would_run_one() {
    // #9141: the `--output` next-steps recipe used to be
    // `git add -A -- . ':!.loom/tokens*' …` — an exclusion list, which stages
    // every path nobody thought to list. That is the shape of command behind
    // commit a9da48c2, which swept a whole `.loom/tokens.shadow-disabled-<ts>/`
    // token-pool copy (21 live `.token` files) into a resync commit because
    // the exclusion named `.loom/tokens` and the copy was its sibling. The
    // replacement stages an allowlist of the exact paths the run wrote, so
    // this asserts the exclusion form never comes back — in either of the two
    // places the recipe is published: the script's printed next steps, and
    // the troubleshooting doc's copy-pasteable block.
    //
    // Shell COMMENT lines are exempt for resync-installed.sh only, and only
    // because a line starting with `#` is a comment in its entirety — it
    // cannot be executed, printed, or copy-pasted into a working command, so
    // the retired recipe can still be NAMED there in the prose explaining why
    // it was retired. The doc has no such exemption: every line of it is
    // readable prose an operator may lift.
    for (source, content, allow_shell_comments) in [
        ("defaults/scripts/resync-installed.sh", RESYNC_INSTALLED, true),
        ("defaults/docs/troubleshooting.md", TROUBLESHOOTING_DOC, false),
    ] {
        for (line_no, line) in content.lines().enumerate() {
            if allow_shell_comments && line.trim_start().starts_with('#') {
                continue;
            }
            assert!(
                !line.contains("git add -A -- ."),
                "{}:{} reintroduces an exclusion-based staging recipe \
                 (`git add -A -- . ':!…'`). Stage an allowlist of the paths the run actually \
                 wrote instead — an exclusion list leaks every credential path nobody \
                 listed (#9141).",
                source,
                line_no + 1
            );
        }
    }
}

// ---------- prune-eligibility parity (#16336) ----------
//
// The tests above pin which surfaces each side WRITES. Which already-absent
// `installed_files` entries each side DROPS is a second hand-maintained list
// on each side: `payload::stale_manifest_entries()` asks
// `surfaces::manifest_prune_eligible()` over `payload::resync_roots()`, and
// the script's `prune_stale_manifest_entries()` asks
// `_manifest_prune_source_path()` plus the shared
// `_is_loom_pure_copy_surface_path()`. Neither list is derivable from the
// other, so again the agreement is what gets machine-checked.

/// A surface the daemon's prune may drop an already-absent entry of that the
/// script's prune never touches. `.loom/credentials.md.example` is a root the
/// daemon diffs only because `surface_roots()` walks `defaults/.loom/`, which
/// the shell's classifier names tree by tree; its entry outlives the file on
/// the shell side. Declared here rather than patched into the legacy script:
/// a file the release still ships is restored before any prune could reach
/// its entry, so the daemon dropping a stale one is the accurate side.
const DAEMON_ONLY_PRUNE_SURFACES: &[&str] = &[".loom/credentials.md.example"];

/// Every pattern of EVERY `case` arm inside `<fn_name>()`, the catch-all `*`
/// arm dropped. [`case_patterns`] reads the first arm only, which is all the
/// surface classifiers need; `_manifest_prune_source_path()` has one arm per
/// surface plus comments between them, so this reads on to the `esac`.
/// Anything between an arm's `)` and its `;;` is that arm's body, never a
/// pattern.
fn all_case_patterns(content: &str, fn_name: &str) -> BTreeSet<String> {
    let needle = format!("\n{fn_name}() {{\n");
    let start = content
        .find(&needle)
        .unwrap_or_else(|| panic!("{fn_name}() must be defined (as `{fn_name}() {{`)"));
    let body = &content[start + needle.len()..];

    let mut seen_case = false;
    let mut closed = false;
    let mut in_arm = false;
    let mut header = String::new();
    let mut patterns: BTreeSet<String> = BTreeSet::new();
    for line in body.lines() {
        let t = line.trim();
        if in_arm {
            in_arm = !(t == ";;" || t.ends_with(";;"));
            continue;
        }
        if !seen_case {
            assert!(!t.starts_with('}'), "{fn_name}() ended before any `case ... in`");
            if t.starts_with("case ") && t.ends_with(" in") {
                seen_case = true;
            }
            continue;
        }
        if t == "esac" {
            closed = true;
            break;
        }
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let Some(idx) = t.find(')') else {
            header.push_str(t.trim_end_matches('\\'));
            continue;
        };
        header.push_str(&t[..idx]);
        patterns.extend(
            header
                .split('|')
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(str::to_string),
        );
        header.clear();
        in_arm = !t[idx + 1..].contains(";;");
    }
    assert!(seen_case, "{fn_name}() must contain a `case ... in`");
    assert!(closed, "{fn_name}()'s case must be closed with `esac`");
    patterns.into_iter().filter(|p| p.as_str() != "*").collect()
}

/// The surfaces `prune_stale_manifest_entries()` drops an already-absent
/// entry of: every arm of `_manifest_prune_source_path()` and of the shared
/// `_is_loom_pure_copy_surface_path()`, less the skills arm. That arm is
/// approved only for a `SKILL.md` `retire_agent_skills()` removed in this very
/// run (`RETIRED_AGENT_SKILL_PATHS`): a skill entry absent before the run
/// stays, since the marker that proved it Loom's went with the file. The
/// daemon excludes `Rule::MarkerGatedSkills` for the same reason.
fn shell_prune_surfaces() -> BTreeSet<String> {
    let mut set = all_case_patterns(RESYNC_INSTALLED, "_manifest_prune_source_path");
    set.extend(all_case_patterns(RESYNC_INSTALLED, "_is_loom_pure_copy_surface_path"));
    set.remove(".agents/skills/*");
    set
}

/// The manifest entry that stands for a script arm pattern: a child of a
/// `/*` pattern, the exact path otherwise.
fn probe(pattern: &str) -> String {
    pattern
        .strip_suffix("/*")
        .map_or_else(|| pattern.to_string(), |dir| format!("{dir}/probe"))
}

/// Does `entry` match one of the script's arm patterns? `/*` matches anything
/// under the directory, as bash's `*` matches the rest of the word.
fn matches_arm(entry: &str, patterns: &BTreeSet<String>) -> bool {
    patterns.iter().any(|p| {
        p.strip_suffix('*')
            .map_or(p == entry, |prefix| entry.starts_with(prefix))
    })
}

/// Every surface the script's prune reconciles is one the daemon's prune may
/// touch: under a root the daemon resync diffs, and accepted by
/// `manifest_prune_eligible()`. A surface added to the script alone would
/// leave the daemon keeping, in every repo the script no longer runs in, the
/// very over-claim #14012 named.
#[test]
fn every_shell_prune_surface_is_prunable_by_the_daemon() {
    use super::payload::linked_roots::within;
    use super::payload::surfaces;

    let defaults = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../defaults");
    let roots = super::payload::resync_roots(&defaults);
    let shell = shell_prune_surfaces();

    // The conditional-copy surfaces of #16336, named so a "simplification"
    // of the arms cannot quietly take them out of the comparison.
    for surface in [
        ".claude/README.md",
        ".github/CONFIGURATION.md",
        ".claude/agents/*",
    ] {
        assert!(
            shell.contains(surface),
            "{surface} must stay in resync-installed.sh's _manifest_prune_source_path()"
        );
    }

    for pattern in &shell {
        let entry = probe(pattern);
        assert!(
            roots.iter().any(|r| within(&entry, r)),
            "resync-installed.sh prunes an already-absent entry on {pattern} ({entry}), but no \
             root the daemon resync diffs covers it (payload::resync_roots): the stale entry \
             outlives every daemon resync. Cover it in EXTRA_SURFACES or the payload step."
        );
        assert!(
            surfaces::manifest_prune_eligible(&entry),
            "resync-installed.sh prunes an already-absent entry on {pattern} ({entry}), but \
             surfaces::manifest_prune_eligible() refuses it: the daemon keeps the entry the \
             script drops."
        );
    }
}

/// Which of `roots` the payload populates with files UNDER them -- so an
/// entry there is a child -- as opposed to the root's own path. Read off a
/// materialization of the real payload, not off `defaults/`: a managed dir is
/// sourced from `defaults/<name>/` rather than `defaults/.loom/<name>/`, and
/// the conditional trees are populated only when the workspace has the
/// directory, so a bare workspace is given each.
fn tree_roots(roots: &[String]) -> BTreeSet<String> {
    use super::payload::linked_roots::within;
    use super::payload::surfaces::{Rule, EXTRA_SURFACES};
    use super::payload::{materialize_with, Payload, Stamp};
    use crate::install_compat::Version;

    let defaults = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../defaults");
    let stamp = Stamp {
        version: Version::parse("0.19.990").unwrap(),
        commit: Some("b".repeat(40)),
        requires_daemon: "0.19.772".to_string(),
        release_build: true,
    };
    let tmp = tempfile::TempDir::new().unwrap();
    let ws = tmp.path().join("ws");
    for surface in EXTRA_SURFACES {
        if matches!(surface.rule, Rule::CopyTreeIfDir | Rule::MarkerGatedSkills) {
            std::fs::create_dir_all(ws.join(surface.path)).unwrap();
        }
    }
    let staged = materialize_with(&Payload::from_defaults(defaults, stamp), &ws)
        .unwrap()
        .added;
    roots
        .iter()
        .filter(|r| staged.iter().any(|p| p != *r && within(p, r)))
        .cloned()
        .collect()
}

/// And the other way: every root the daemon resync diffs whose entries
/// `manifest_prune_eligible()` accepts is a surface the script's prune
/// reconciles, or is declared in [`DAEMON_ONLY_PRUNE_SURFACES`]. A surface
/// added to `EXTRA_SURFACES` or `defaults/.loom/` alone would make the two
/// prunes disagree in every consumer repo, with nothing to signal it.
#[test]
fn every_daemon_prune_surface_is_the_scripts_or_declared_daemon_only() {
    use super::payload::surfaces;

    let defaults = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../defaults");
    let roots = super::payload::resync_roots(&defaults);
    let trees = tree_roots(&roots);
    let shell = shell_prune_surfaces();

    for root in &roots {
        // A tree root's entries are its children; a file root's entry is the
        // root itself. `within()` accepts both, so the probe is the one that
        // can actually be listed.
        let entry = if trees.contains(root) {
            format!("{root}/probe")
        } else {
            root.clone()
        };
        if !surfaces::manifest_prune_eligible(&entry) {
            continue;
        }
        assert!(
            matches_arm(&entry, &shell) || DAEMON_ONLY_PRUNE_SURFACES.contains(&root.as_str()),
            "the daemon prunes an already-absent entry on {root} ({entry}) that \
             resync-installed.sh's _manifest_prune_source_path() never touches, so the two \
             prunes disagree. Add the arm to the script, or declare the surface in \
             DAEMON_ONLY_PRUNE_SURFACES with why."
        );
    }

    // The declaration cannot rot: each surface is still a root, still
    // eligible, and still absent from the script.
    for surface in DAEMON_ONLY_PRUNE_SURFACES.iter().copied() {
        assert!(
            roots.iter().any(|r| r == surface),
            "{surface} is declared daemon-only but the daemon resync no longer diffs it; drop \
             the declaration"
        );
        assert!(
            surfaces::manifest_prune_eligible(surface),
            "{surface} is declared daemon-only but manifest_prune_eligible() refuses it; drop \
             the declaration"
        );
        assert!(
            !matches_arm(surface, &shell),
            "{surface} is declared daemon-only but _manifest_prune_source_path() now covers \
             it; drop the declaration"
        );
    }
}

/// What neither prune touches, on both sides: a marker-gated skill (the
/// script approves one only for a same-run retirement), a re-rendered guide,
/// and a surface the repo co-owns. An entry for any of them -- listed by an
/// older release, or by mistake -- stays.
#[test]
fn the_surfaces_neither_prune_touches_agree() {
    use super::payload::surfaces;

    let shell = shell_prune_surfaces();
    for entry in [
        ".agents/skills/loom-old/SKILL.md",
        ".loom/CLAUDE.md",
        ".loom/AGENTS.md",
        ".gitignore",
        ".github/labels.yml",
        ".claude/settings.json",
        ".agents/hooks.json",
    ] {
        assert!(!surfaces::manifest_prune_eligible(entry), "the daemon prunes {entry}");
        assert!(!matches_arm(entry, &shell), "resync-installed.sh prunes {entry}");
    }
}
