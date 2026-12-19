//! Resolve Markdown links after each source document has its final set of pages.

use super::{strip_leading_frontmatter, FenceState, GeneratedSkill};
use pulldown_cmark::{Event, LinkType, Options, Parser, Tag};
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

type Sections = BTreeMap<String, (PathBuf, String)>;

#[derive(Default)]
pub(super) struct SectionIndex {
    // Every part shares the original document's fragment namespace.
    documents: Vec<Sections>,
    document_for_part: BTreeMap<PathBuf, usize>,
}

pub(super) fn headings(text: &str) -> impl Iterator<Item = &str> {
    let mut fence = FenceState::default();
    text.lines().filter_map(move |line| {
        if fence.step(line) {
            return None;
        }
        let title = line.trim_start_matches('#');
        let level = line.len() - title.len();
        (1..=6)
            .contains(&level)
            .then(|| title.strip_prefix(' '))
            .flatten()
    })
}

// Match the repository's scripts/check-doc-tocs.sh slug rules. Duplicate
// headings are numbered in the source document and independently on each page.
pub(super) fn heading_id(title: &str, used: &mut BTreeSet<String>) -> String {
    static INLINE_LINK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\[([^\]]*)\]\([^)]*\)").unwrap());
    let label = INLINE_LINK.replace_all(title, "$1");
    let base: String = label
        .trim()
        .chars()
        .filter_map(|ch| match ch {
            ' ' => Some('-'),
            '_' | '-' | '0'..='9' | 'a'..='z' | 'A'..='Z' => Some(ch.to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    let mut id = base.clone();
    for n in 1.. {
        if used.insert(id.clone()) {
            break;
        }
        id = format!("{base}-{n}");
    }
    id
}

impl SectionIndex {
    pub(super) fn add(&mut self, source: &str, parts: &[GeneratedSkill]) {
        let mut source_headings = headings(source);
        let mut source_ids = BTreeSet::new();
        let mut sections = Sections::new();
        for (i, part) in parts.iter().enumerate() {
            self.document_for_part
                .insert(part.out_path.clone(), self.documents.len());
            let mut page_ids = BTreeSet::new();
            let mut has_index = i == 0 && parts.len() > 1;
            for title in headings(strip_leading_frontmatter(&part.content)) {
                let id = heading_id(title, &mut page_ids);
                if has_index && title == "Split Reference Parts" {
                    has_index = false;
                    continue;
                }
                if let Some(original) = source_headings.next() {
                    sections
                        .insert(heading_id(original, &mut source_ids), (part.out_path.clone(), id));
                }
            }
        }
        self.documents.push(sections);
    }

    fn resolve_fragment(&self, current: &Path, dest: &str) -> Option<String> {
        let (file, anchor) = dest.split_once('#')?;
        let mut entry = current.to_owned();
        if !file.is_empty() {
            entry.pop();
            for component in Path::new(file).components() {
                match component {
                    Component::CurDir => {}
                    Component::ParentDir => {
                        entry.pop();
                    }
                    Component::Normal(name) => entry.push(name),
                    _ => return None,
                }
            }
        }
        let sections = &self.documents[*self.document_for_part.get(&entry)?];
        let (page, id) = sections.get(anchor)?;
        let filename = page.file_name()?.to_str()?;
        let href = if page == &entry {
            file.to_string()
        } else if let Some((dir, _)) = file.rsplit_once('/') {
            format!("{dir}/{filename}")
        } else {
            filename.to_string()
        };
        Some(format!("{href}#{id}"))
    }

    pub(super) fn resolve(&self, skill: &GeneratedSkill) -> String {
        rewrite_links(&skill.content, |label, dest, prefix, suffix| {
            let href = self.resolve_fragment(&skill.out_path, dest)?;
            (href != dest).then(|| format!("[{label}]({prefix}{href}{suffix}"))
        })
    }
}

/// Shared installs may be mounted outside the consumer. Express repository
/// document destinations relative to the workspace before indexing headings.
pub(super) fn workspace_documents(content: &str) -> String {
    rewrite_links(content, |label, dest, _, _| {
        let path = dest.strip_prefix("../../../")?;
        let (file, section) = path.split_once('#').unwrap_or((path, ""));
        let literal = format!("`{file}`");
        let mut workspace = format!("workspace {literal}");
        if !section.is_empty() {
            workspace.push_str(&format!(" section `#{section}`"));
        }
        Some(if let Some(rest) = label.strip_prefix(&literal) {
            format!("{workspace}{rest}")
        } else {
            format!("{label} ({workspace})")
        })
    })
}

/// Interpret command paths from the parser's destination, not raw Markdown.
/// Accept sibling paths and the two workspace spellings used in role prompts.
pub(super) fn command_destination(dest: &str) -> Option<(String, &str)> {
    let fragment = dest.find('#').unwrap_or(dest.len());
    let (file, fragment) = dest.split_at(fragment);
    if file.contains(':') || file.starts_with('/') {
        return None;
    }
    let mut parts = Vec::new();
    for part in file.split('/') {
        match part {
            "." | "" => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    let name = match parts.as_slice() {
        [name]
        | [".claude", "commands", "loom", name]
        | ["defaults", ".claude", "commands", "loom", name] => name.strip_suffix(".md")?,
        _ => return None,
    };
    Some((name.to_owned(), fragment))
}

fn markdown(content: &str) -> Parser<'_> {
    Parser::new_ext(content, Options::ENABLE_TABLES)
}

pub(super) fn command_links(content: &str) -> impl Iterator<Item = String> + '_ {
    markdown(content).filter_map(|event| {
        let Event::Start(Tag::Link { dest_url, .. }) = event else {
            return None;
        };
        command_destination(&dest_url).map(|(stem, _)| stem)
    })
}

// Work from the parsed URL, but retain the authored label, delimiters and title.
//
// Normalize reference-style links to inline when moving their destination. The
// original definition could land in a different page after reference chunking.
pub(super) fn rewrite_links(
    content: &str,
    mut replace: impl FnMut(&str, &str, &str, &str) -> Option<String>,
) -> String {
    let mut out = String::new();
    let mut copied = 0;
    for (event, range) in markdown(content).into_offset_iter() {
        let Event::Start(Tag::Link {
            link_type,
            dest_url,
            title,
            ..
        }) = event
        else {
            continue;
        };
        let raw = &content[range.clone()];
        let Some(raw) = raw.strip_prefix('[') else {
            continue;
        };
        let new_link = match link_type {
            LinkType::Inline => raw.rmatch_indices("](").find_map(|(i, _)| {
                let target = &raw[i + 2..];
                let raw_dest = target
                    .trim_start()
                    .strip_prefix('<')
                    .unwrap_or(target.trim_start());
                let prefix = &target[..target.len() - raw_dest.len()];
                if let Some(suffix) = raw_dest
                    .strip_prefix(dest_url.as_ref())
                    .filter(|s| s.starts_with([')', '>']) || s.starts_with(char::is_whitespace))
                {
                    replace(&raw[..i], &dest_url, prefix, suffix)
                } else {
                    // Entities and backslash escapes can change the URL that
                    // pulldown reports. Confirm the delimiter before rendering
                    // that link from the parser's decoded values.
                    let probe = format!("[x]({target}");
                    let Some((
                        Event::Start(Tag::Link {
                            dest_url: url,
                            title: t,
                            ..
                        }),
                        span,
                    )) = markdown(&probe).into_offset_iter().nth(1)
                    else {
                        return None;
                    };
                    (span.end == probe.len() && url == dest_url && t == title)
                        .then(|| replace(&raw[..i], &dest_url, "<", &inline_suffix(&title, ">")))
                        .flatten()
                }
            }),
            LinkType::Reference | LinkType::Collapsed | LinkType::Shortcut => {
                let label = match link_type {
                    LinkType::Reference => raw.rsplit_once("][").map(|(label, _)| label),
                    LinkType::Collapsed => raw.strip_suffix("][]"),
                    _ => raw.strip_suffix(']'),
                };
                label.and_then(|label| replace(label, &dest_url, "", &inline_suffix(&title, "")))
            }
            _ => None,
        };
        if let Some(new_link) = new_link {
            out.push_str(&content[copied..range.start]);
            out.push_str(&new_link);
            copied = range.end;
        }
    }
    out.push_str(&content[copied..]);
    out
}

fn inline_suffix(title: &str, closing_delimiter: &str) -> String {
    if title.is_empty() {
        format!("{closing_delimiter})")
    } else {
        let title = title
            .replace('&', "&amp;")
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        format!("{closing_delimiter} \"{title}\")")
    }
}
