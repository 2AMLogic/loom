//! Repository regressions for extracting a role's procedures into reference pages.
//! Run against the shipped sources, before shared references are copied into bundles.
use super::{
    discover_names,
    links::{heading_id, headings},
    FenceState,
};
use pulldown_cmark::{Event, Options, Parser, Tag};
use regex::Regex;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

fn prompts() -> BTreeMap<String, String> {
    let defaults = Path::new(env!("CARGO_MANIFEST_DIR")).join("../defaults");
    let commands = defaults.join(".claude/commands/loom");
    discover_names(&defaults)
        .unwrap()
        .into_iter()
        .map(|name| {
            let source = fs::read_to_string(commands.join(format!("{name}.md"))).unwrap();
            (name, source)
        })
        .collect()
}

fn family(name: &str) -> &str {
    name.split('-').next().unwrap()
}

#[test]
fn long_procedure_rows_are_not_copied_within_a_role() {
    // Two substantial consecutive lines of prose (including list/table rows)
    // distinguish copied procedures from individual reminders or shell recipes.
    let sources = prompts();
    let mut seen = BTreeMap::new();
    let mut duplicates = Vec::new();
    for (name, body) in &sources {
        let mut fence = FenceState::default();
        let mut previous = None;
        for (i, raw) in body.lines().enumerate() {
            let line = raw.trim_start().trim_start_matches("> ").trim_start();
            if line.is_empty() {
                continue;
            }
            if fence.step(line) || line.len() <= 140 {
                previous = None;
                continue;
            }
            if let Some((first_number, first)) = previous.replace((i + 1, line)) {
                let location = format!("{name}.md:{first_number}");
                if let Some(other) = seen.insert((family(name), first, line), location.clone()) {
                    duplicates.push(format!("{other} and {location}"));
                }
            }
        }
    }
    assert!(duplicates.is_empty(), "copied procedure rows:\n{}", duplicates.join("\n"));
}

fn words(text: &str) -> String {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

#[test]
fn quoted_section_references_point_to_the_owning_prompt() {
    // A quoted phrase may describe prose. Only diagnose a misplaced citation
    // when the named role has a matching heading in a different file.
    let forward =
        Regex::new(r#"([\w-]+)\.md`?(?:['’]s)?\s*(?:§|→|->)?\s*["“]([^"”\n]{4,100})["”]"#).unwrap();
    let reverse =
        Regex::new(r#"["“]([^"”\n]{4,100})["”]\s+(?:sections?\s+)?(?:of|in)\s+`?([\w-]+)\.md"#)
            .unwrap();
    let sources = prompts();
    let titles: BTreeMap<_, Vec<_>> = sources
        .iter()
        .map(|(name, body)| (name.as_str(), headings(body).map(words).collect()))
        .collect();
    let mut misplaced = Vec::new();
    for (source, body) in &sources {
        let citations = forward
            .captures_iter(body)
            .map(|c| (c[1].to_owned(), c[2].to_owned()))
            .chain(
                reverse
                    .captures_iter(body)
                    .map(|c| (c[2].to_owned(), c[1].to_owned())),
            );
        for (target, section) in citations {
            let Some(named_titles) = titles.get(target.as_str()) else {
                continue;
            };
            let phrase = words(&section);
            let owns = |headings: &[String]| {
                headings.iter().any(|h| {
                    h == &phrase || h.strip_prefix(&phrase).is_some_and(|s| s.starts_with(' '))
                })
            };
            if owns(named_titles) {
                continue;
            }
            if let Some((owner, _)) = titles
                .iter()
                .find(|(name, h)| family(name) == family(&target) && owns(h))
            {
                misplaced
                    .push(format!("{source}.md cites {target}.md for {section:?}; see {owner}.md"));
            }
        }
    }
    assert!(misplaced.is_empty(), "misplaced section references:\n{}", misplaced.join("\n"));
}

#[test]
fn sibling_markdown_links_resolve_to_real_sections() {
    let sources = prompts();
    let anchors: BTreeMap<_, _> = sources
        .iter()
        .map(|(name, body)| {
            let mut ids = BTreeSet::new();
            for title in headings(body) {
                heading_id(title, &mut ids);
            }
            (name.as_str(), ids)
        })
        .collect();
    let mut broken = Vec::new();
    for (source, body) in &sources {
        for event in Parser::new_ext(body, Options::ENABLE_TABLES) {
            let Event::Start(Tag::Link { dest_url, .. }) = event else {
                continue;
            };
            let Some((file, id)) = dest_url.split_once('#') else {
                continue;
            };
            let Some(target) = file.strip_suffix(".md") else {
                continue;
            };
            if anchors.get(target).is_some_and(|ids| !ids.contains(id)) {
                broken.push(format!("{source}.md: {dest_url}"));
            }
        }
    }
    assert!(broken.is_empty(), "broken section links:\n{}", broken.join("\n"));
}
