//! Coverage for the Affected-Files surface parser (#9781).

use std::collections::BTreeSet;

use super::affected_surface;

fn body(paths: &[&str]) -> String {
    let list: String = paths.iter().map(|p| format!("- `{p}` — edit\n")).collect();
    format!("intro\n\n### Affected Files\n\n{list}\n### Other\n\n- `ignored/outside.rs`\n")
}

fn set(paths: &[&str]) -> BTreeSet<String> {
    paths.iter().map(|p| (*p).to_string()).collect()
}

#[test]
fn parser_extracts_backticked_paths_and_treats_the_rest_as_unknown() {
    let s = affected_surface(&body(&["a/b.rs", "c.md"])).unwrap();
    assert_eq!(s, set(&["a/b.rs", "c.md"]), "section only; identifiers excluded");
    assert_eq!(affected_surface("### Affected Files\n\nTo be determined\n"), None);
    assert_eq!(affected_surface("no section, `a/b.rs` here"), None);
    assert_eq!(affected_surface("## Affected Files\n\n- a/b.rs unquoted\n"), None);
    assert_eq!(affected_surface("## Affected Files\n- `shape_queue` and `Qd::X`\n"), None);
    assert_eq!(
        affected_surface("## Affected Files\n- `src/x.rs:120`\n").unwrap(),
        set(&["src/x.rs"])
    );
}

#[test]
fn slashless_spans_need_a_known_file_extension() {
    let s = affected_surface(
        "## Affected Files\n- `WorkItem.body` via `PickSkipReason.ALL` since `v0.19.1`\n- `CLAUDE.md`, `Cargo.toml`\n",
    )
    .unwrap();
    assert_eq!(s, set(&["CLAUDE.md", "Cargo.toml"]), "identifiers and versions are not paths");
    assert_eq!(affected_surface("## Affected Files\n- `WorkItem.body`\n"), None);
    assert_eq!(
        affected_surface("## Affected Files\n- `src/Type.weird`\n").unwrap(),
        set(&["src/Type.weird"]),
        "a `/` alone makes it a path"
    );
}

#[test]
fn extensionless_root_files_are_paths_but_identifiers_are_not() {
    let s = affected_surface(
        "## Affected Files\n- `Dockerfile`, `Makefile`, `VERSION`, `./LICENSE`\n- `version`, `Makefiles`, `dockerfile`\n",
    )
    .unwrap();
    assert_eq!(s, set(&["Dockerfile", "Makefile", "VERSION", "LICENSE"]));
    assert_eq!(affected_surface("## Affected Files\n- `version` and `Makefiles`\n"), None);
}
