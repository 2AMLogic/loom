//! The Affected-Files surface of an issue body (issue #9781): the backtick
//! paths a Curator lists under `## Affected Files`, and the path-shape rules
//! that decide what counts as a path. Shared by [`check`], Curator's
//! Affected-Files preflight (#9400), which reads the same section against the
//! build base.
//!
//! The same-tick file-overlap gate this module was written for — deferring a
//! candidate whose surface intersected work its repo already had this tick —
//! went with the `loom:issue` scheduling tick (#17747); the step engine
//! orders steps by its own draw.

use std::collections::BTreeSet;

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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "affected_files_tests.rs"]
mod tests;
