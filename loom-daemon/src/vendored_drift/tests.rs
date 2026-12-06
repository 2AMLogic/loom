//! Tests for `vendored_drift`: the scanner, the pin, the comparison, the
//! allowlist, the `check` / `write_allowlist` entry points, and the fetch
//! layer against a loopback sink.

#![allow(clippy::unwrap_used, clippy::panic, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::bail;

use super::fetch::{block_on_thread, fetch_url};
use super::*;
use crate::observability::test_sink::HttpSink;

const COMMIT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// The pinned source: two shared functions, one source-only, a `case`.
const SOURCE: &str = r#"#!/usr/bin/env bash
# upstream header
set -u

shared_identical() {
    echo identical
}

shared_modified() {
    echo "source version"
}

source_only() {
    echo source-only
}

case "$1" in
    a) echo a ;;
esac
"#;

fn pin_line(source: &str) -> String {
    format!(
        "# {PIN_MARKER} repo=example/source tag=v1.0.0 commit={COMMIT} path=lib/guard.sh sha256={}",
        sha256_hex(source.as_bytes())
    )
}

/// The vendored body. Every `..._trap` / `awk_function` / `not_a_fn` /
/// `inner_nested` spelling looks like a function definition and is not one
/// at file scope.
fn vendored_body() -> String {
    r#"TOP="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

_AWK='
# not a shell comment
function awk_function(   a, b) {
    print "}"
}
'

shared_identical() {
    echo identical
}

shared_modified() {
    echo "vendored $(echo "inner") version"
}

heredoc_user() {
    cat <<EOF
not_a_fn() {
}
EOF
    cat <<'QUOTED'
    another_trap() {
QUOTED
}

outer() {
    inner_nested() {
        echo nested
    }
    inner_nested
}

if [[ -d "$TOP" ]]; then
    block_scoped() {
        echo "${#TOP}"
    }
fi

function keyword_defined() {
    echo keyword
}

vendored_only() (
    case "$1" in
        a|b) echo a ;;
        *) echo other ;;
    esac
)

TOP_LEVEL_AWK=$(cat <<'AWK'
BEGIN { print "{" }
AWK
)

outer "$@"
"#
    .to_string()
}

fn vendored() -> String {
    format!(
        "#!/usr/bin/env bash\n# vendored copy of lib/guard.sh\n#\n{}\n# prose mentioning fake() {{ in a comment\n\n{}",
        pin_line(SOURCE),
        vendored_body()
    )
}

fn names(units: &[Unit]) -> Vec<&str> {
    units
        .iter()
        .filter(|u| u.kind == UnitKind::Function)
        .map(|u| u.name.as_str())
        .collect()
}

fn unit<'a>(units: &'a [Unit], name: &str) -> &'a Unit {
    units
        .iter()
        .find(|u| u.name == name)
        .unwrap_or_else(|| panic!("no unit {name}"))
}

fn deltas_between(vendored_text: &str, source_text: &str) -> Vec<Delta> {
    compare(&parse_units(vendored_text).unwrap(), &parse_units(source_text).unwrap())
}

/// The allowlist as `write-allowlist` would produce it for the fixtures.
fn baseline_allowlist() -> String {
    let pin = Pin::parse(&vendored()).unwrap();
    render_allowlist(&pin, &deltas_between(&vendored(), SOURCE), "guard.sh")
}

fn judged(vendored_text: &str, source_text: &str, allowlist_text: &str) -> Vec<Finding> {
    let deltas = deltas_between(vendored_text, source_text);
    let allowlist = Allowlist::parse(allowlist_text).unwrap();
    evaluate(&deltas, &allowlist, &Pin::parse(vendored_text).unwrap())
}

// ---------------------------------------------------------------------------
// Scanner
// ---------------------------------------------------------------------------

#[test]
fn scanner_extracts_file_scope_functions_and_the_rest() {
    let units = parse_units(&vendored()).unwrap();
    assert_eq!(
        names(&units),
        [
            "shared_identical",
            "shared_modified",
            "heredoc_user",
            "outer",
            "block_scoped",
            "keyword_defined",
            "vendored_only",
        ]
    );
    let top = &units[0];
    assert_eq!(top.kind, UnitKind::TopLevel);
    assert_eq!(top.line, 7, "first kept top-level line is the TOP= assignment");
    // Keep the outer bytes verbatim, including a function defined inside an if.
    let mut expected = vendored_body();
    for fun in units.iter().filter(|u| u.kind == UnitKind::Function) {
        expected = expected.replace(&fun.text, &format!("{}() {{}}", fun.name));
    }
    assert_eq!(top.text, expected);

    assert_eq!(
        unit(&units, "shared_identical").text,
        "shared_identical() {\n    echo identical\n}"
    );
    assert_eq!(unit(&units, "shared_identical").line, 16);
    let vendored_only = unit(&units, "vendored_only").text.clone();
    assert!(vendored_only.starts_with("vendored_only() (\n"), "{vendored_only}");
    assert!(vendored_only.ends_with("    esac\n)"), "{vendored_only}");
    assert!(unit(&units, "keyword_defined")
        .text
        .starts_with("function keyword_defined() {"));
    assert!(unit(&units, "outer").text.contains("inner_nested() {"));
    assert_eq!(unit(&units, "block_scoped").line, 42);
}

#[test]
fn scanner_is_not_fooled_by_function_like_text_outside_code() {
    let units = parse_units(&vendored()).unwrap();
    let all = names(&units);
    for trap in [
        "awk_function",
        "not_a_fn",
        "another_trap",
        "inner_nested",
        "fake",
    ] {
        assert!(!all.contains(&trap), "{trap} is not a file-scope function");
    }
}

#[test]
fn scanner_handles_dash_heredocs_ansi_c_quotes_continuations_and_arithmetic() {
    let text = "fn() {\n    cat <<-EOF\n\tbody } $x\n\tEOF\n    echo $'a\\'b' \\\n      c\n    (( shift = 1 << 3 ))\n    x=$((1 << 3))\n    y=$(case $z in a) echo a ;; esac)\n}\n";
    let units = parse_units(text).unwrap();
    assert_eq!(names(&units), ["fn"]);
    let top = unit(&units, TOPLEVEL);
    assert_eq!(top.line, 1);
    assert_eq!(top.text, "fn() {}\n");
}

#[test]
fn scanner_handles_case_patterns_inside_subshells_and_paren_bodies() {
    let text = "a() (\n  case $1 in\n    (x|y) echo xy ;;\n    z) echo z ;;\n  esac\n)\n[[ $1 == y ]] && case $2 in b) echo b ;; esac\nb() { x=$(( (1 + 2) * 3 )); }\n";
    let units = parse_units(text).unwrap();
    assert_eq!(names(&units), ["a", "b"]);
    assert_eq!(
        unit(&units, "a").text,
        "a() (\n  case $1 in\n    (x|y) echo xy ;;\n    z) echo z ;;\n  esac\n)"
    );
}

#[test]
fn scanner_fails_closed_on_input_it_cannot_close() {
    assert!(parse_units("fn() {\n  echo x\n")
        .unwrap_err()
        .to_string()
        .contains("unterminated function `fn`"));
    assert!(parse_units("x='abc\n")
        .unwrap_err()
        .to_string()
        .contains("unterminated single quote"));
    assert!(parse_units("cat <<EOF\nbody\n")
        .unwrap_err()
        .to_string()
        .contains("unterminated heredoc"));
    assert!(parse_units("echo \"${x")
        .unwrap_err()
        .to_string()
        .contains("unterminated double quote"));
    assert!(parse_units("echo ${x}\n}\n")
        .unwrap_err()
        .to_string()
        .contains("unbalanced braces"));
}

#[test]
fn scanner_rejects_a_function_defined_twice_at_file_scope() {
    let err = parse_units("a() { x; }\na() { y; }\n")
        .unwrap_err()
        .to_string();
    assert!(err.contains("`a` is defined twice"), "{err}");
}

// ---------------------------------------------------------------------------
// Pin
// ---------------------------------------------------------------------------

#[test]
fn sha256_matches_the_reference_vector() {
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn pin_parses_from_the_leading_comment_block_and_renders_back() {
    let pin = Pin::parse(&vendored()).unwrap();
    assert_eq!(pin.repo, "example/source");
    assert_eq!(pin.tag, "v1.0.0");
    assert_eq!(pin.commit, COMMIT);
    assert_eq!(pin.path, "lib/guard.sh");
    assert_eq!(pin.sha256, sha256_hex(SOURCE.as_bytes()));
    assert_eq!(
        pin.raw_url(),
        format!("https://raw.githubusercontent.com/example/source/{COMMIT}/lib/guard.sh")
    );
    assert_eq!(pin.describe(), format!("example/source@{COMMIT} (v1.0.0)"));
    assert_eq!(Pin::parse(&format!("# {}\n", pin.render())).unwrap(), pin);
    assert_eq!(Pin::parse(&format!("#!/bin/bash\n#   {}\n", pin.render())).unwrap(), pin);
}

#[test]
fn pin_ignores_a_marker_after_the_first_line_of_code() {
    let text = format!("echo start\n{}\n", pin_line(SOURCE));
    let err = Pin::parse(&text).unwrap_err().to_string();
    assert!(err.contains("no `loom-vendor-pin` line"), "{err}");
    // A quoted mention inside the header is not the pin either.
    let quoted = format!("# see `{}` docs\n", pin_line(SOURCE).trim_start_matches("# "));
    assert!(Pin::parse(&quoted).is_err());
}

#[test]
fn pin_rejects_malformed_fields() {
    let base = pin_line(SOURCE);
    let bad = |from: &str, to: &str| base.replace(from, to);
    for text in [
        bad("commit=aaaaaaaa", "commit=aaaa"),
        bad("repo=example/source", "repo=example"),
        bad("repo=example/source", "repo=a/b/c"),
        bad("path=lib/guard.sh", "path=/lib/guard.sh"),
        bad("path=lib/guard.sh", "path=../guard.sh"),
        bad("sha256=", "sha256=zz"),
        bad("tag=v1.0.0", "tag=v1.0.0 extra=1"),
        bad("tag=v1.0.0 ", "tag "),
        bad("tag=v1.0.0", "tag=v1.0.0 tag=v1.0.0"),
        format!("{base}\n{base}"),
    ] {
        assert!(Pin::parse(&text).is_err(), "accepted: {text}");
    }
}

#[test]
fn allowlist_path_appends_to_the_whole_file_name() {
    assert_eq!(
        allowlist_path_for(Path::new("defaults/hooks/guard-destructive-generic.sh")),
        PathBuf::from("defaults/hooks/guard-destructive-generic.sh.allowlist")
    );
    assert_eq!(allowlist_path_for(Path::new("guard")), PathBuf::from("guard.allowlist"));
}

// ---------------------------------------------------------------------------
// Comparison and stats
// ---------------------------------------------------------------------------

#[test]
fn compare_classifies_every_differing_unit_in_vendored_file_order() {
    let deltas = deltas_between(&vendored(), SOURCE);
    let summary: Vec<(&str, DeltaKind)> =
        deltas.iter().map(|d| (d.name.as_str(), d.kind)).collect();
    assert_eq!(
        summary,
        vec![
            (TOPLEVEL, DeltaKind::Modified),
            ("shared_modified", DeltaKind::Modified),
            ("heredoc_user", DeltaKind::VendoredOnly),
            ("outer", DeltaKind::VendoredOnly),
            ("block_scoped", DeltaKind::VendoredOnly),
            ("keyword_defined", DeltaKind::VendoredOnly),
            ("vendored_only", DeltaKind::VendoredOnly),
            ("source_only", DeltaKind::SourceOnly),
        ]
    );
    let modified = &deltas[1];
    assert_eq!(modified.line, Some(20));
    let expected = sha256_hex(
        unit(&parse_units(&vendored()).unwrap(), "shared_modified")
            .text
            .as_bytes(),
    );
    assert_eq!(modified.vendored.as_deref(), Some(expected.as_str()));
    let source_only = deltas.last().unwrap();
    assert_eq!(source_only.line, None);
    assert!(source_only.vendored.is_none());
}

#[test]
fn stats_count_functions_and_leave_the_top_level_out() {
    let stats = Stats::of(
        &parse_units(&vendored()).unwrap(),
        &parse_units(SOURCE).unwrap(),
        &deltas_between(&vendored(), SOURCE),
    );
    assert_eq!(
        stats,
        Stats {
            shared: 2,
            identical: 1,
            modified: 2,
            vendored_only: 5,
            source_only: 1,
        }
    );
}

#[test]
fn identical_copies_have_no_deltas() {
    let twin = format!("{}\n{}", pin_line(SOURCE), SOURCE);
    assert!(deltas_between(&twin, SOURCE).is_empty());
}

// ---------------------------------------------------------------------------
// Allowlist and findings
// ---------------------------------------------------------------------------

#[test]
fn a_fresh_allowlist_passes_round_trips_and_is_deterministic() {
    let pin = Pin::parse(&vendored()).unwrap();
    let deltas = deltas_between(&vendored(), SOURCE);
    let text = render_allowlist(&pin, &deltas, "guard.sh");
    let allowlist = Allowlist::parse(&text).unwrap();
    assert_eq!(allowlist.pin, pin);
    assert_eq!(allowlist.entries.len(), 8);
    assert_eq!(allowlist.entries[1].name, "shared_modified");
    assert_eq!(allowlist.entries[1].vendored, deltas[1].vendored);
    assert_eq!(allowlist.entries[1].source, deltas[1].source);
    assert!(evaluate(&deltas, &allowlist, &pin).is_empty());
    assert_eq!(render_allowlist(&pin, &deltas, "guard.sh"), text);

    let empty = render_allowlist(&pin, &[], "guard.sh");
    assert!(empty.contains("No deltas"));
    assert_eq!(Allowlist::parse(&empty).unwrap().entries.len(), 0);
}

#[test]
fn a_hand_edit_to_an_identical_function_is_unlisted_and_named_first() {
    let edited = vendored().replace("    echo identical\n", "    echo tampered\n");
    assert_ne!(edited, vendored());
    let findings = judged(&edited, SOURCE, &baseline_allowlist());
    assert_eq!(findings.len(), 1);
    let Finding::Unlisted { delta } = &findings[0] else {
        panic!("{:?}", findings[0]);
    };
    assert_eq!(delta.name, "shared_identical");
    assert_eq!(delta.kind, DeltaKind::Modified);
    assert_eq!(delta.line, Some(16));
    let line = render_finding(&findings[0], "guard.sh");
    assert!(
        line.starts_with("DRIFT: function \"shared_identical\" (guard.sh:16) is modified and is not in the allowlist"),
        "{line}"
    );
    let summary =
        render_summary(&findings, &Pin::parse(&edited).unwrap(), &Stats::default(), "guard.sh");
    assert!(
        summary.contains("first: function \"shared_identical\" (guard.sh:16)"),
        "{summary}"
    );
    assert!(summary.contains("1 divergence(s)"));
}

#[test]
fn a_hand_edit_to_an_allowlisted_function_fails_on_its_vendored_hash() {
    let edited = vendored().replace("vendored $(echo", "vendored twice $(echo");
    let findings = judged(&edited, SOURCE, &baseline_allowlist());
    assert_eq!(findings.len(), 1);
    let Finding::Changed {
        name,
        side,
        recorded,
        found,
        ..
    } = &findings[0]
    else {
        panic!("{:?}", findings[0]);
    };
    assert_eq!(name, "shared_modified");
    assert_eq!(*side, Side::Vendored);
    assert_ne!(recorded, found);
    let line = render_finding(&findings[0], "guard.sh");
    assert!(
        line.contains(
            "function \"shared_modified\" (guard.sh:20) changed since it was allowlisted"
        ),
        "{line}"
    );
}

#[test]
fn edits_to_top_level_code_and_to_a_vendored_only_function_fail_too() {
    let allowlist = baseline_allowlist();
    let pin = Pin::parse(&vendored()).unwrap();

    let top_edited = vendored().replace("outer \"$@\"\n", "outer \"$@\" --flag\n");
    let findings = judged(&top_edited, SOURCE, &allowlist);
    assert_eq!(findings.len(), 1);
    assert!(
        matches!(&findings[0], Finding::Changed { name, side: Side::Vendored, .. } if name == TOPLEVEL)
    );
    let line = render_finding(&findings[0], "guard.sh");
    assert!(line.contains("the top-level code (guard.sh:7) changed"), "{line}");
    let summary = render_summary(&findings, &pin, &Stats::default(), "guard.sh");
    assert!(summary.contains("first: the top-level code (guard.sh:7)"), "{summary}");

    let fn_edited = vendored().replace("        *) echo other ;;\n", "        *) echo other2 ;;\n");
    let findings = judged(&fn_edited, SOURCE, &allowlist);
    assert_eq!(findings.len(), 1);
    assert!(
        matches!(&findings[0], Finding::Changed { name, side: Side::Vendored, .. } if name == "vendored_only")
    );
}

#[test]
fn adding_or_removing_a_function_fails() {
    let allowlist = baseline_allowlist();

    let added =
        vendored().replace("outer \"$@\"\n", "brand_new() {\n    echo x\n}\n\nouter \"$@\"\n");
    let findings = judged(&added, SOURCE, &allowlist);
    assert!(
        matches!(&findings[0], Finding::Changed { name, side: Side::Vendored, .. } if name == TOPLEVEL)
    );
    assert_eq!(findings.len(), 2);
    assert!(
        matches!(&findings[1], Finding::Unlisted { delta } if delta.name == "brand_new" && delta.kind == DeltaKind::VendoredOnly)
    );

    let summary =
        render_summary(&findings, &Pin::parse(&added).unwrap(), &Stats::default(), "guard.sh");
    assert!(summary.contains("first: function \"brand_new\""), "{summary}");

    let removed =
        vendored().replace(&unit(&parse_units(&vendored()).unwrap(), "vendored_only").text, "");
    let findings = judged(&removed, SOURCE, &allowlist);
    assert!(
        matches!(&findings[0], Finding::Changed { name, side: Side::Vendored, .. } if name == TOPLEVEL)
    );
    assert_eq!(findings.len(), 2);
    assert!(matches!(&findings[1], Finding::Stale { entry } if entry.name == "vendored_only"));
    let line = render_finding(&findings[1], "guard.sh");
    assert!(line.contains("stale allowlist entry `vendored-only vendored_only`"), "{line}");

    let removed_modified =
        vendored().replace(&unit(&parse_units(&vendored()).unwrap(), "shared_modified").text, "");
    let findings = judged(&removed_modified, SOURCE, &allowlist);
    assert!(
        matches!(&findings[0], Finding::Changed { name, side: Side::Vendored, .. } if name == TOPLEVEL)
    );
    assert_eq!(findings.len(), 2);
    assert!(matches!(
        &findings[1],
        Finding::KindChanged { delta, recorded }
            if delta.name == "shared_modified"
                && delta.kind == DeltaKind::SourceOnly
                && *recorded == DeltaKind::Modified
    ));
}

#[test]
fn a_gained_function_changes_kind() {
    let gained = vendored()
        .replace("outer \"$@\"\n", "source_only() {\n    echo local take\n}\n\nouter \"$@\"\n");
    let findings = judged(&gained, SOURCE, &baseline_allowlist());
    assert!(
        matches!(&findings[0], Finding::Changed { name, side: Side::Vendored, .. } if name == TOPLEVEL)
    );
    assert_eq!(findings.len(), 2);
    assert!(
        matches!(&findings[1], Finding::KindChanged { delta, recorded } if delta.name == "source_only" && delta.kind == DeltaKind::Modified && *recorded == DeltaKind::SourceOnly)
    );
    let line = render_finding(&findings[1], "guard.sh");
    assert!(line.contains("now is modified, but is allowlisted as source-only"), "{line}");
}

#[test]
fn a_changed_pinned_source_fails_on_the_source_hash() {
    let source_v2 = SOURCE.replace("source version", "source version 2");
    let bumped = vendored().replace(&pin_line(SOURCE), &pin_line(&source_v2));
    assert_ne!(bumped, vendored());
    let findings = judged(&bumped, &source_v2, &baseline_allowlist());
    assert_eq!(findings.len(), 2);
    assert!(
        matches!(&findings[0], Finding::Changed { name, side: Side::Source, .. } if name == "shared_modified")
    );
    assert!(matches!(&findings[1], Finding::PinMismatch { .. }));
    let line = render_finding(&findings[0], "guard.sh");
    assert!(line.contains("changed in the pinned source since it was allowlisted"), "{line}");
}

#[test]
fn a_pin_bump_alone_fails_until_the_allowlist_is_rewritten() {
    let bumped = vendored().replace("tag=v1.0.0", "tag=v1.0.1");
    let findings = judged(&bumped, SOURCE, &baseline_allowlist());
    assert_eq!(findings.len(), 1);
    let Finding::PinMismatch { allowlist, header } = &findings[0] else {
        panic!("{:?}", findings[0]);
    };
    assert_eq!(allowlist.tag, "v1.0.0");
    assert_eq!(header.tag, "v1.0.1");
    let line = render_finding(&findings[0], "guard.sh");
    assert!(line.contains("written against example/source@"), "{line}");

    // Rewriting it against the new pin clears the finding.
    let pin = Pin::parse(&bumped).unwrap();
    let rewritten = render_allowlist(&pin, &deltas_between(&bumped, SOURCE), "guard.sh");
    assert!(judged(&bumped, SOURCE, &rewritten).is_empty());
}

#[test]
fn allowlist_rejects_malformed_entries() {
    let head = format!("# {}\n", Pin::parse(&vendored()).unwrap().render());
    let h = "0".repeat(64);
    let good_modified = format!("modified foo vendored={h} source={h}");
    for bad in [
        "bogus foo".to_string(),
        "modified foo".to_string(),
        format!("modified foo vendored={h}"),
        format!("modified foo source={h}"),
        format!("vendored-only foo vendored={h} source={h}"),
        "vendored-only foo".to_string(),
        format!("source-only foo vendored={h}"),
        "source-only foo".to_string(),
        format!("modified foo vendored={} source={h}", &h[..63]),
        format!("modified foo vendored={h} source={h} extra={h}"),
        "modified foo source".to_string(),
        "modified <foo>".to_string(),
    ] {
        let err = Allowlist::parse(&format!("{head}{bad}\n"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("allowlist line 2"), "{bad}: {err}");
    }
    let dup = Allowlist::parse(&format!("{head}{good_modified}\n{good_modified}\n"))
        .unwrap_err()
        .to_string();
    assert!(dup.contains("allowlist line 3: `foo` is listed twice"), "{dup}");
    assert!(Allowlist::parse(&format!("{head}{good_modified}\n")).is_ok());
    // No pin, or a pin outside the header.
    assert!(Allowlist::parse("# only prose\n").is_err());
    assert!(Allowlist::parse(&format!("{good_modified}\n{head}")).is_err());
}

// ---------------------------------------------------------------------------
// Entry points
// ---------------------------------------------------------------------------

struct Fixture {
    dir: tempfile::TempDir,
    vendored_path: PathBuf,
    allowlist_path: PathBuf,
}

impl Fixture {
    fn new(vendored_text: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let vendored_path = dir.path().join("guard.sh");
        let allowlist_path = dir.path().join("guard.sh.allowlist");
        std::fs::write(&vendored_path, vendored_text).unwrap();
        Self {
            dir,
            vendored_path,
            allowlist_path,
        }
    }

    fn set_vendored(&self, text: &str) {
        std::fs::write(&self.vendored_path, text).unwrap();
    }

    fn set_allowlist(&self, text: &str) {
        std::fs::write(&self.allowlist_path, text).unwrap();
    }

    fn target(&self) -> Target<'_> {
        Target {
            vendored_path: &self.vendored_path,
            vendored_label: "guard.sh",
            allowlist_path: &self.allowlist_path,
        }
    }
}

fn serving_source(_: &Pin) -> Result<Vec<u8>> {
    Ok(SOURCE.as_bytes().to_vec())
}

fn unreachable(_: &Pin) -> Result<Vec<u8>> {
    bail!("connection refused")
}

#[test]
fn check_passes_on_main_and_fails_on_a_hand_edit_of_the_vendored_copy() {
    let fx = Fixture::new(&vendored());
    assert!(!fx.allowlist_path.exists());

    let written = write_allowlist(&fx.target(), SourceSpec::Fetch, &mut serving_source);
    assert_eq!(written.exit_code(), EXIT_OK, "{written:?}");
    assert!(fx.allowlist_path.exists());
    assert!(written
        .stdout()
        .contains("8 entries: 2 modified, 5 vendored-only, 1 source-only"));

    let pass = check(&fx.target(), SourceSpec::Fetch, &mut serving_source);
    assert_eq!(pass.exit_code(), EXIT_OK, "{pass:?}");
    assert_eq!(pass.stderr(), "");
    assert!(
        pass.stdout().starts_with(
            "vendored-drift: OK — guard.sh is within its allowlist against example/source@"
        ),
        "{}",
        pass.stdout()
    );
    assert!(pass.stdout().contains("1 of 2 shared functions identical"));

    fx.set_vendored(&vendored().replace("    echo identical\n", "    echo tampered\n"));
    let drift = check(&fx.target(), SourceSpec::Fetch, &mut serving_source);
    assert_eq!(drift.exit_code(), EXIT_DRIFT);
    assert_eq!(drift.stdout(), "");
    assert!(
        drift
            .stderr()
            .contains("DRIFT: function \"shared_identical\" (guard.sh:16)"),
        "{}",
        drift.stderr()
    );
    assert!(drift
        .stderr()
        .contains("vendored-drift: FAIL — 1 divergence(s)"));

    fx.set_vendored(&vendored());
    let again = check(&fx.target(), SourceSpec::Fetch, &mut serving_source);
    assert_eq!(again.exit_code(), EXIT_OK, "{again:?}");
}

/// Exercise the same entry points as CI, starting with an empty reviewed delta.
fn check_top_level_edit(source: &str, edited: &str) {
    let pin = pin_line(source);
    let fx = Fixture::new(&format!("{pin}\n{source}"));
    let mut fetch = |_: &Pin| Ok(source.as_bytes().to_vec());
    let base = write_allowlist(&fx.target(), SourceSpec::Fetch, &mut fetch);
    assert_eq!(base.exit_code(), EXIT_OK, "{base:?}");
    assert!(Allowlist::parse(&std::fs::read_to_string(&fx.allowlist_path).unwrap())
        .unwrap()
        .entries
        .is_empty());
    fx.set_vendored(&format!("{pin}\n{edited}"));
    let changed = check(&fx.target(), SourceSpec::Fetch, &mut fetch);
    assert_eq!(changed.exit_code(), EXIT_DRIFT, "{changed:?}");
    assert!(changed.stderr().contains("top-level code"));
}

#[test]
fn moving_a_definition_across_its_call_is_drift() {
    check_top_level_edit(
        "announce() { echo ready; }\nannounce\n",
        "announce\nannounce() { echo ready; }\n",
    );
}

#[test]
fn top_level_heredocs_and_multiline_quotes_keep_literal_whitespace() {
    let source = "cat <<'END'\napple\n\npear  \nEND\nvalue='first\nsecond \n'\n";
    for edited in [
        source.replace("apple\n\n", "apple\n"),
        source.replace("pear  ", "pear"),
        source.replace("second ", "second"),
        source.replace("apple\n", "apple\r\n"),
    ] {
        check_top_level_edit(source, &edited);
    }
}

#[test]
fn check_fails_closed_when_the_pin_is_unreachable() {
    let fx = Fixture::new(&vendored());
    fx.set_allowlist(&baseline_allowlist());
    let out = check(&fx.target(), SourceSpec::Fetch, &mut unreachable);
    assert_eq!(out.exit_code(), EXIT_COULD_NOT_RUN);
    let Outcome::CouldNotRun { reason } = &out else {
        panic!("{out:?}");
    };
    assert_eq!(reason, "vendored-drift: could not run: connection refused");
    assert_eq!(out.stdout(), "");
    assert!(out
        .stderr()
        .starts_with("vendored-drift: could not run: connection refused"));
}

#[test]
fn check_fails_closed_on_a_sha256_mismatch() {
    let fx = Fixture::new(&vendored());
    fx.set_allowlist(&baseline_allowlist());
    let mut wrong =
        |_: &Pin| -> Result<Vec<u8>> { Ok(b"#!/usr/bin/env bash\necho something else\n".to_vec()) };
    let out = check(&fx.target(), SourceSpec::Fetch, &mut wrong);
    assert_eq!(out.exit_code(), EXIT_COULD_NOT_RUN);
    let Outcome::CouldNotRun { reason } = &out else {
        panic!("{out:?}");
    };
    assert!(reason.contains("PIN-SHA256-MISMATCH"), "{reason}");
    assert!(reason.contains(pin_line(SOURCE).split("sha256=").nth(1).unwrap()), "{reason}");
}

#[test]
fn check_fails_closed_without_a_pin_without_an_allowlist_or_on_a_bad_allowlist() {
    let no_pin = Fixture::new(&vendored_body());
    let out = check(&no_pin.target(), SourceSpec::Fetch, &mut unreachable);
    assert_eq!(out.exit_code(), EXIT_COULD_NOT_RUN);
    assert!(out.stderr().contains("no `loom-vendor-pin` line"), "{}", out.stderr());

    let no_allowlist = Fixture::new(&vendored());
    let out = check(&no_allowlist.target(), SourceSpec::Fetch, &mut serving_source);
    assert_eq!(out.exit_code(), EXIT_COULD_NOT_RUN);
    assert!(out.stderr().contains("allowlist"), "{}", out.stderr());

    let bad_allowlist = Fixture::new(&vendored());
    bad_allowlist.set_allowlist(&format!("{}\ngarbage line\n", baseline_allowlist()));
    let out = check(&bad_allowlist.target(), SourceSpec::Fetch, &mut serving_source);
    assert_eq!(out.exit_code(), EXIT_COULD_NOT_RUN);
    assert!(out.stderr().contains("allowlist line"), "{}", out.stderr());
}

#[test]
fn a_source_file_replaces_the_fetch_but_not_the_digest_check() {
    let fx = Fixture::new(&vendored());
    fx.set_allowlist(&baseline_allowlist());
    let source_path = fx.dir.path().join("source.sh");
    std::fs::write(&source_path, SOURCE).unwrap();
    let pass = check(&fx.target(), SourceSpec::File(&source_path), &mut unreachable);
    assert_eq!(pass.exit_code(), EXIT_OK, "{pass:?}");

    std::fs::write(&source_path, "echo not the pinned source\n").unwrap();
    let out = check(&fx.target(), SourceSpec::File(&source_path), &mut unreachable);
    assert_eq!(out.exit_code(), EXIT_COULD_NOT_RUN);
    assert!(out.stderr().contains("PIN-SHA256-MISMATCH"));
}

#[test]
fn write_allowlist_refuses_to_write_when_the_pin_is_unreachable() {
    let fx = Fixture::new(&vendored());
    let out = write_allowlist(&fx.target(), SourceSpec::Fetch, &mut unreachable);
    assert_eq!(out.exit_code(), EXIT_COULD_NOT_RUN);
    assert!(!fx.allowlist_path.exists());
}

#[test]
fn write_allowlist_shrinks_to_empty_once_the_copy_is_re_vendored() {
    let fx = Fixture::new(&vendored());
    write_allowlist(&fx.target(), SourceSpec::Fetch, &mut serving_source);
    let twin = format!("{}\n{}", pin_line(SOURCE), SOURCE);
    fx.set_vendored(&twin);
    let written = write_allowlist(&fx.target(), SourceSpec::Fetch, &mut serving_source);
    assert_eq!(written.exit_code(), EXIT_OK, "{written:?}");
    let text = std::fs::read_to_string(&fx.allowlist_path).unwrap();
    assert!(text.contains("No deltas"));
    assert!(!text.contains("\nmodified "), "{text}");
    let pass = check(&fx.target(), SourceSpec::Fetch, &mut serving_source);
    assert_eq!(pass.exit_code(), EXIT_OK, "{pass:?}");
    assert!(pass.stdout().contains("3 of 3 shared functions identical"));
}

// ---------------------------------------------------------------------------
// Fetch layer
// ---------------------------------------------------------------------------

#[test]
fn release_tag_must_exist_and_peel_to_the_pinned_commit() {
    use crate::test_git_helpers::{commit_file, run};
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    run(repo, &["init", "-q"]);
    let mut pin = Pin::parse(&vendored()).unwrap();
    pin.commit = commit_file(repo, "guard.sh", SOURCE, "source");
    run(repo, &["tag", "lightweight"]);
    run(repo, &["tag", "-a", "release/v1", "-m", "annotated release"]);
    let remote = repo.to_str().unwrap();
    for tag in ["lightweight", "release/v1"] {
        pin.tag = tag.to_string();
        super::fetch::verify_release_tag(&pin, remote).unwrap();
    }
    run(repo, &["branch", "only-a-branch"]);
    for tag in ["missing", "only-a-branch", "release/v1^{}"] {
        pin.tag = tag.to_string();
        assert!(super::fetch::verify_release_tag(&pin, remote).is_err());
    }
    let original = pin.commit.clone();
    commit_file(repo, "notes", "same source, new commit", "retag");
    run(repo, &["tag", "-f", "lightweight"]);
    pin.tag = "lightweight".to_string();
    assert!(super::fetch::verify_release_tag(&pin, remote)
        .unwrap_err()
        .to_string()
        .contains(&original));
    pin.tag = "release/v1".to_string();
    pin.commit = run(repo, &["rev-parse", "refs/tags/release/v1"]);
    assert!(super::fetch::verify_release_tag(&pin, remote)
        .unwrap_err()
        .to_string()
        .contains("resolves to"));
}

#[test]
fn fetch_returns_the_body_on_a_success_status() {
    let sink = HttpSink::answering(200, "hello");
    let url = format!("{}/owner/repo/commit/path", sink.base_url());
    let got = block_on_thread(fetch_url(url, 1, Duration::ZERO))
        .unwrap()
        .unwrap();
    assert_eq!(got, b"hello");
    assert_eq!(sink.requests().len(), 1);
}

#[test]
fn fetch_treats_a_404_as_an_unreachable_pin_without_retrying() {
    let sink = HttpSink::answering(404, "Not Found");
    let url =
        format!("{}/owner/repo/0000000000000000000000000000000000000000/path", sink.base_url());
    let err = block_on_thread(fetch_url(url, 3, Duration::ZERO))
        .unwrap()
        .unwrap_err()
        .to_string();
    assert!(err.contains("pin unreachable") && err.contains("404"), "{err}");
    assert_eq!(sink.requests().len(), 1);
}

#[test]
fn fetch_gives_up_after_its_attempts_on_server_errors() {
    let sink = HttpSink::answering(503, "unavailable");
    let url = format!("{}/x", sink.base_url());
    let err = block_on_thread(fetch_url(url, 3, Duration::ZERO))
        .unwrap()
        .unwrap_err()
        .to_string();
    assert!(err.contains("after 3 attempt(s)") && err.contains("503"), "{err}");
    assert_eq!(sink.requests().len(), 3);
}
