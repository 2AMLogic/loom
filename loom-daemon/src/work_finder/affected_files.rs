//! The Affected-Files surface of an issue body (issue #9781): the backtick
//! paths a Curator lists under `## Affected Files`, and the path-shape rules
//! that decide what counts as a path. Shared by [`check`], Curator's
//! Affected-Files preflight (#9400), which reads the same section against the
//! build base.
//!
//! The same-tick file-overlap gate (#9781) runs on the step tick
//! (`step_dispatch::tick`, #17750): a Builder step whose surface intersects
//! work its repo already has this tick — an in-flight or `loom:building`
//! item, or a Builder the tick started — is deferred, not spawned, so two
//! same-repo issues that edit the same files are never built in parallel and
//! cost a Doctor rebase cycle as soon as the first PR merges (#4161). A
//! scheduling signal only: no label, hold, or stacking edge (#3729), and no
//! priority exempts a candidate (#11508). A verified red-main fix (#9244) is
//! never deferred: it is what lets the repo merge again. An unknown surface
//! (no section, "To be determined", no paths) neither blocks nor occupies.

use std::collections::{BTreeMap, BTreeSet, HashMap};

pub mod check;

/// The set of file paths a Curator body names under `## Affected Files`, or
/// `None` when the surface is unknown (no section or no paths).
#[must_use]
pub fn affected_surface(body: &str) -> Option<BTreeSet<String>> {
    let mut in_section = false;
    let mut paths = BTreeSet::new();
    for line in body.lines() {
        let t = line.trim_start();
        if t.starts_with('#') {
            let title = t.trim_start_matches('#').trim().to_ascii_lowercase();
            in_section = t.starts_with("##") && title.starts_with("affected files");
            continue;
        }
        if in_section {
            paths.extend(backticked(line).filter_map(|s| as_path(&s)));
        }
    }
    (!paths.is_empty()).then_some(paths)
}

/// Every backtick-quoted span on `line`.
fn backticked(line: &str) -> impl Iterator<Item = String> + '_ {
    line.split('`')
        .enumerate()
        .filter(|(i, _)| i % 2 == 1)
        .map(|(_, s)| s.trim().to_string())
}

/// Extensions a slash-less span must end in to count as a root-level file
/// (`CLAUDE.md`, `Cargo.toml`). Without this, `WorkItem.body`, `Type.ALL` or
/// `v0.19.1` would read as paths and over-defer (#9781 review).
const ROOT_FILE_EXTS: &[&str] = &[
    "rs", "md", "sh", "ts", "tsx", "js", "jsx", "mjs", "cjs", "json", "yml", "yaml", "toml", "py",
    "txt", "lock", "html", "css", "sql", "go", "rb", "cfg", "ini", "xml", "svg",
];

/// Extensionless root files a slash-less span may name exactly (`Dockerfile`,
/// `VERSION`). Matched case-sensitively and whole, so an identifier such as
/// `version` or `Makefiles` still reads as not path-shaped.
const ROOT_FILE_NAMES: &[&str] = &[
    "Dockerfile",
    "Containerfile",
    "Makefile",
    "GNUmakefile",
    "Justfile",
    "Procfile",
    "Gemfile",
    "Rakefile",
    "Brewfile",
    "Vagrantfile",
    "VERSION",
    "LICENSE",
    "CODEOWNERS",
    ".gitignore",
    ".gitattributes",
    ".dockerignore",
    ".editorconfig",
];

/// `span` as a repo-relative file path, or `None` when it is not path-shaped
/// (an identifier, a code snippet, a bare word). A trailing `:line` is dropped.
/// A span with a `/` is a path; one without must end in a known file
/// extension ([`ROOT_FILE_EXTS`]) or be a known extensionless root file
/// ([`ROOT_FILE_NAMES`]).
fn as_path(span: &str) -> Option<String> {
    let base = match span.rsplit_once(':') {
        Some((head, tail)) if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) => head,
        _ => span,
    };
    let base = base.trim_start_matches("./");
    if base.is_empty() || base.contains(char::is_whitespace) || base.contains("::") {
        return None;
    }
    let has_ext = base.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.is_empty() && ROOT_FILE_EXTS.contains(&ext.to_ascii_lowercase().as_str())
    });
    (base.contains('/') || has_ext || ROOT_FILE_NAMES.contains(&base)).then(|| base.to_string())
}

/// The paths present in both surfaces, sorted.
#[must_use]
pub fn overlap(a: &BTreeSet<String>, b: &BTreeSet<String>) -> Vec<String> {
    a.intersection(b).cloned().collect()
}

/// One workspace's same-tick overlap state (#9781): every drawable item's
/// `## Affected Files` surface, and the surface the repo's in-flight and
/// `loom:building` items occupy already.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Surfaces {
    /// Each drawable item's paths, by issue number. An item with an unknown
    /// surface is absent.
    pub surfaces: BTreeMap<u32, BTreeSet<String>>,
    /// The paths the repo's in-flight and `loom:building` items occupy.
    pub occupied: BTreeSet<String>,
}

/// The same-tick overlap gate's state across a tick's rounds (#9781): the
/// surface the Builders the tick has started occupy, by workspace. A spawn
/// that started — it runs, or is still starting — occupies; a refused one
/// does not.
#[derive(Debug, Clone, Default)]
pub struct OverlapGate {
    occupied: HashMap<usize, BTreeSet<String>>,
}

impl OverlapGate {
    /// The paths `item` of workspace `idx` shares with its repo's occupied
    /// surface: in-flight and `loom:building` items, plus the Builders this
    /// tick already started there. Empty when the step may be spawned: the
    /// item's surface is unknown, or nothing intersects.
    #[must_use]
    pub fn defer(&self, idx: usize, surfaces: &Surfaces, item: u32) -> Vec<String> {
        let Some(own) = surfaces.surfaces.get(&item) else {
            return Vec::new();
        };
        match self.occupied.get(&idx) {
            Some(started) if !started.is_empty() => {
                let mut taken = surfaces.occupied.clone();
                taken.extend(started.iter().cloned());
                overlap(own, &taken)
            }
            _ => overlap(own, &surfaces.occupied),
        }
    }

    /// `item`'s Builder step started in workspace `idx`: its surface occupies
    /// the repo for the rest of the tick.
    pub fn occupy(&mut self, idx: usize, surfaces: &Surfaces, item: u32) {
        if let Some(own) = surfaces.surfaces.get(&item) {
            self.occupied
                .entry(idx)
                .or_default()
                .extend(own.iter().cloned());
        }
    }
}

/// A `deferred_file_overlap` row's detail (#9781): `file overlap: a, b`, one
/// line, at most 160 characters.
#[must_use]
pub fn defer_detail(shared: &[String]) -> String {
    const MAX: usize = 160;
    let detail = format!("file overlap: {}", shared.join(", "));
    if detail.chars().count() <= MAX {
        return detail;
    }
    let mut cut: String = detail.chars().take(MAX - 1).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "affected_files_tests.rs"]
mod tests;
