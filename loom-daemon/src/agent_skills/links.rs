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

// Edit only parsed inline links. Keep the original label (including inline
// code), angle delimiters and optional link title when replacing a fragment.
fn rewrite_links(
    content: &str,
    mut replace: impl FnMut(&str, &str, &str, &str) -> Option<String>,
) -> String {
    let mut out = String::new();
    let mut copied = 0;
    for (event, range) in Parser::new_ext(content, Options::ENABLE_TABLES).into_offset_iter() {
        let Event::Start(Tag::Link {
            link_type: LinkType::Inline,
            dest_url,
            ..
        }) = event
        else {
            continue;
        };
        let raw = &content[range.clone()];
        let Some((label, target)) = raw.strip_prefix('[').and_then(|s| s.rsplit_once("](")) else {
            continue;
        };
        let prefix_len = target.len() - target.trim_start().trim_start_matches('<').len();
        let (prefix, value) = target.split_at(prefix_len);
        let Some(suffix) = value.strip_prefix(dest_url.as_ref()) else {
            continue;
        };
        if let Some(new_link) = replace(label, &dest_url, prefix, suffix) {
            out.push_str(&content[copied..range.start]);
            out.push_str(&new_link);
            copied = range.end;
        }
    }
    out.push_str(&content[copied..]);
    out
}
