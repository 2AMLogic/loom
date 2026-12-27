//! The `skills.config` override a short-contract Codex launch gets (#17934).
//!
//! It leaves out every `loom-*` skill a workspace installs and keeps the skill
//! rules the caller passed for the launch. Codex keeps only the last
//! `skills.config`, so both have to be in the one array.
//! <https://developers.openai.com/codex/skills>

use std::path::Path;

/// Names of the installed `loom-*` skills. A copied install puts them in
/// `.agents/skills`, a linked one in the `loom` link inside it.
fn loom_skills(workspace: &Path) -> Vec<String> {
    let mut names: Vec<String> = [".agents/skills", ".agents/skills/loom"]
        .into_iter()
        .filter_map(|root| std::fs::read_dir(workspace.join(root)).ok())
        .flatten()
        .flatten()
        .filter(|entry| entry.path().join("SKILL.md").is_file())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with("loom-"))
        .collect();
    names.sort();
    names.dedup();
    names
}

/// The `key=value` of every `-c` / `--config` in `args`, in order.
fn config_overrides(args: &[String]) -> Vec<&str> {
    let mut found = Vec::new();
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        if arg == "-c" || arg == "--config" {
            found.extend(args.next());
        } else if let Some(rest) = arg.strip_prefix("--config=") {
            found.push(rest);
        } else if let Some(rest) = arg.strip_prefix("-c") {
            found.push(rest.strip_prefix('=').unwrap_or(rest));
        }
    }
    found
}

/// The caller's effective `skills.config` entries, read as Codex reads them: a
/// later override replaces an earlier one, and `skills={…}` replaces the whole
/// table. `None` when the value is not an array, which Codex itself rejects.
fn caller_rules(args: &[String]) -> Option<Vec<toml::Value>> {
    let mut config: Option<toml::Value> = None;
    for (key, value) in config_overrides(args)
        .into_iter()
        .filter_map(|pair| pair.split_once('='))
    {
        let key = key.trim();
        if key != "skills" && key != "skills.config" {
            continue;
        }
        let mut parsed = toml::from_str::<toml::Table>(&format!("v={}", value.trim()))
            .ok()
            .and_then(|mut table| table.remove("v"));
        if key == "skills" {
            parsed = parsed?.as_table()?.get("config").cloned();
        } else {
            parsed = Some(parsed?);
        }
        config = parsed;
    }
    match config {
        None => Some(Vec::new()),
        Some(toml::Value::Array(rules)) => Some(rules),
        Some(_) => None,
    }
}

/// `skills.config=[…]` for a launch in `workspace` with the caller's `args`.
/// `None` when there is nothing to add: no `loom-*` skill, or a caller value
/// that is left for Codex to report. The caller's entries come last, so theirs
/// win.
pub(crate) fn override_value(workspace: &Path, args: &[String]) -> Option<String> {
    let names = loom_skills(workspace);
    if names.is_empty() {
        return None;
    }
    let mut rules: Vec<String> = names
        .iter()
        .map(|name| format!("{{name={name:?},enabled=false}}"))
        .collect();
    rules.extend(caller_rules(args)?.iter().map(ToString::to_string));
    Some(format!("skills.config=[{}]", rules.join(",")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let skill = dir.path().join(".agents/skills/loom-judge");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "x").unwrap();
        dir
    }

    /// The `(name, enabled)` rules Codex would be given.
    fn rules(args: &[&str]) -> Vec<(String, bool)> {
        let args: Vec<String> = args.iter().map(ToString::to_string).collect();
        let value = override_value(workspace().path(), &args).unwrap();
        let table: toml::Table = toml::from_str(&value).unwrap();
        table["skills"]["config"]
            .as_array()
            .unwrap()
            .iter()
            .map(|rule| {
                (rule["name"].as_str().unwrap().to_string(), rule["enabled"].as_bool().unwrap())
            })
            .collect()
    }

    fn loom() -> (String, bool) {
        ("loom-judge".into(), false)
    }

    #[test]
    fn a_callers_rules_are_kept_beside_the_exclusions_however_spelled() {
        let value = r#"skills.config=[{name="acme-lint",enabled=false}]"#;
        let spaced = r#"skills.config = [ {name="acme-lint", enabled=false}, ]"#;
        let table = r#"skills={config=[{name="acme-lint",enabled=false}]}"#;
        let (attached, equals) = (format!("-c{value}"), format!("-c={value}"));
        let long = format!("--config={value}");
        for args in [
            &["-c", value][..],
            &["--config", spaced],
            &[&attached],
            &[&equals],
            &[&long],
            &["-c", table],
        ] {
            assert_eq!(rules(args), [loom(), ("acme-lint".into(), false)], "{args:?}");
        }
    }

    #[test]
    fn arguments_that_only_mention_skills_change_nothing() {
        for args in [
            &[
                "-o",
                "skills-report.md",
                "-c",
                "model_reasoning_effort=high",
            ][..],
            &["-c", "skills.include_instructions=true"],
            &["-c", "skills.config=[]"],
            &["--", "-c", r#"skills.config=[{name="a",enabled=false}]"#],
        ] {
            assert_eq!(rules(args), [loom()], "{args:?}");
        }
    }

    #[test]
    fn the_last_override_wins_and_a_non_array_is_left_to_codex() {
        let first = r#"skills.config=[{name="a",enabled=false}]"#;
        let last = r#"skills.config=[{name="b",enabled=false}]"#;
        assert_eq!(rules(&["-c", first, "-c", last]), [loom(), ("b".into(), false)]);
        let bad = vec!["-c".to_string(), "skills.config=nope".to_string()];
        assert_eq!(override_value(workspace().path(), &bad), None);
    }
}
