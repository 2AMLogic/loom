//! Generates `.agents/skills/loom-<name>/SKILL.md` and progressive-disclosure
//! `references/<subdoc>.md` files from Loom's command/role prompts (issues
//! #8673, #17278).
//!
//! Why: `.claude/commands/loom/<name>.md` (with symlinks from `.loom/roles/`
//! for daemon roles, see `defaults/roles/README.md`) is Loom's single source of
//! truth for role prompts and operator slash commands, exposed to Claude Code
//! as `/loom:<name>`. Codex, Antigravity (`agy`), Kimi Code, Mistral Vibe, and
//! Grok discover skills at `.agents/skills/<name>/SKILL.md`, the cross-vendor
//! Agent Skills convention (`runtime-adapters.md` §5).
//!
//! Layout (#17278):
//! - **Top-level skills** (`.agents/skills/loom-<name>/SKILL.md`): only
//!   invocable roles and operator commands (sources WITHOUT
//!   `disable-model-invocation: true` in their leading frontmatter).
//! - **Reference sub-documents** (`.agents/skills/loom-<parent>/references/*.md`):
//!   sources WITH `disable-model-invocation: true` are packaged inside their
//!   owning skill's `references/` directory (prefix-matched `<parent>-*`, or
//!   copied into each referencing skill's `references/` bundle for cross-role
//!   shared references) instead of polluting the top-level skill listing.
//! - **Size limits**: every generated `SKILL.md` MUST stay within
//!   [`MAX_SKILL_BYTES`] / [`MAX_SKILL_LINES`] (Antigravity preloads skills up
//!   to 24 KB), and every generated `references/*.md` MUST stay within
//!   [`MAX_REF_BYTES`] / [`MAX_REF_LINES`] (one `read_file` page). Oversized
//!   reference docs are deterministically chunked at heading boundaries;
//!   oversized `SKILL.md` prompts fail generation/check so prompt bloat never
//!   silently truncates.
//!
//! Each generated file carries a [`MARKER`] line (`SKILL.md` immediately after
//! its YAML frontmatter; `references/*.md` on line 1). Install/resync tooling
//! MUST check for that marker before overwriting or retiring an installed
//! file — a file without the marker is consumer-authored and must be left
//! alone. A removal MUST prove it by position ([`is_generated`]): a file that
//! merely quotes the marker is the consumer's too (#17962).

mod links;
#[cfg(test)]
mod prompt_audit;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

/// The line every generated file carries as its ownership signal (`SKILL.md`
/// immediately after YAML frontmatter; `references/*.md` on line 1).
/// Install/resync tooling gates overwrites and retirements on this marker's
/// presence in the DESTINATION file — never on the source being generated.
/// A retirement proves it by position: [`is_generated`].
pub const MARKER: &str = "<!-- loom-managed-skill -->";

/// Where the generator writes [`MARKER`] in a generated file. The line is
/// the file's ownership signal only there ([`is_generated`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerSite {
    /// A skill's own `SKILL.md`: the line right after its closed YAML
    /// frontmatter (`---` on line 1, closing on the next `---` line).
    SkillMd,
    /// A page beside the skill (`references/*.md`): line 1.
    Page,
}

impl MarkerSite {
    /// The site of the file at `path` under the skills directory
    /// `skills_root`, by its role: only `<skill>/SKILL.md` is a skill's entry
    /// point. A `SKILL.md` deeper down (`<skill>/references/SKILL.md`) is a
    /// page like any other.
    #[must_use]
    pub fn of(skills_root: &Path, path: &Path) -> Self {
        let within_skill = path
            .strip_prefix(skills_root)
            .ok()
            .map(|rel| rel.components().skip(1).collect::<PathBuf>());
        if within_skill.is_some_and(|rest| rest == Path::new("SKILL.md")) {
            Self::SkillMd
        } else {
            Self::Page
        }
    }
}

/// Whether `text` has the shape the generator writes: [`MARKER`] as a whole
/// line at `site`. That position, not the marker's presence, is what lets
/// tooling remove a file as Loom's own: a consumer's note may quote the
/// marker in a fence or mid-line. A CRLF checkout of a generated file still
/// qualifies, since one trailing `\r` ends the line and is not content;
/// nothing else is trimmed, and a `SKILL.md` needs its closed frontmatter —
/// the generator writes neither a bare marker on line 1 nor an unclosed `---`.
#[must_use]
pub fn is_generated(text: &str, site: MarkerSite) -> bool {
    let mut lines = text.split('\n').map(bare_line);
    match site {
        MarkerSite::Page => lines.next() == Some(MARKER),
        MarkerSite::SkillMd => {
            if lines.next() != Some("---") {
                return false;
            }
            // The frontmatter closes on the next `---` line; the marker
            // follows it.
            lines.any(|line| line == "---") && lines.next() == Some(MARKER)
        }
    }
}

/// The line without the `\r` a CRLF checkout leaves on it.
fn bare_line(line: &str) -> &str {
    line.strip_suffix('\r').unwrap_or(line)
}

/// Maximum byte size for a top-level `SKILL.md` (below Antigravity's 24 KB
/// `/skill` preload limit, leaving headroom).
pub const MAX_SKILL_BYTES: usize = 22_000;

/// Maximum line count for a top-level `SKILL.md`.
pub const MAX_SKILL_LINES: usize = 700;

/// Maximum byte size for a generated `references/*.md` file (fits in a single
/// `read_file` call).
pub const MAX_REF_BYTES: usize = 42_000;

/// Maximum line count for a generated `references/*.md` file.
pub const MAX_REF_LINES: usize = 750;

/// Historical top-level `.agents/skills/loom-<subdoc>` directories retired in
/// #17278 when `disable-model-invocation: true` reference sub-documents moved
/// under `.agents/skills/loom-<parent>/references/*.md`. Listed explicitly for
/// cleanup auditing alongside `retire_agent_skills` / `stage_skills` marker
/// retirement.
pub const RETIRED_SUBDOC_SKILL_DIRS: &[&str] = &[
    "loom-builder-complexity",
    "loom-builder-pr",
    "loom-builder-worktree",
    "loom-cargo-target-isolation",
    "loom-ci-refusals-reference",
    "loom-comment-body-literal-path",
    "loom-curator-estimate",
    "loom-curator-rate-budget",
    "loom-guide-documents",
    "loom-hermit-patterns",
    "loom-judge-ci-pending",
    "loom-judge-ci-red",
    "loom-judge-claims",
    "loom-judge-docs-only-fast-path",
    "loom-judge-env-gap",
    "loom-judge-fallback",
    "loom-judge-merge-conflicts",
    "loom-judge-pr-linking",
    "loom-judge-reference",
    "loom-judge-review-reconciliation",
    "loom-judge-trivial-fixes",
    "loom-judge-verdicts",
    "loom-orphan-stack-replacement",
    "loom-resync-pr-upstream-defects",
];

/// Byte headroom reserved inside each chunked reference part for header/index
/// metadata.
const CHUNK_BYTE_HEADROOM: usize = 3_000;

/// Line headroom reserved inside each chunked reference part for header/index
/// metadata.
const CHUNK_LINE_HEADROOM: usize = 80;

/// One generated file under `<defaults_dir>/.agents/skills/`.
#[derive(Debug, Clone)]
pub struct GeneratedSkill {
    /// For top-level skills: bare name, e.g. `"builder"` (frontmatter becomes
    /// `loom-builder`). For reference files: `"<parent>/references/<stem>"`
    /// so `loom-<parent>` remains the unique top-level skill identifier.
    pub name: String,
    /// Absolute path the generated content should be written to.
    pub out_path: PathBuf,
    /// Full generated file content.
    pub content: String,
}

/// Parsed leading YAML frontmatter metadata from a source `.md` file.
#[derive(Debug, Clone, Default)]
struct ParsedFrontmatter<'a> {
    disable_model_invocation: bool,
    description: Option<String>,
    body: &'a str,
}

/// Parse a leading YAML frontmatter block (`---` … `---` or `...`), returning
/// flags, optional `description`, and the remaining body slice.
fn parse_leading_frontmatter(source: &str) -> ParsedFrontmatter<'_> {
    let mut lines = source.split('\n');
    let first = lines.next().unwrap_or("");
    if first.trim_end_matches('\r') != "---" {
        return ParsedFrontmatter {
            body: source,
            ..Default::default()
        };
    }
    let mut offset = first.len() + 1;
    let mut fm_lines = Vec::new();
    let mut closed = false;
    for line in lines {
        offset += line.len() + 1;
        let trimmed = line.trim_end_matches('\r');
        if matches!(trimmed, "---" | "...") {
            closed = true;
            break;
        }
        fm_lines.push(trimmed);
    }
    if !closed {
        return ParsedFrontmatter {
            body: source,
            ..Default::default()
        };
    }

    let mut disable_model_invocation = false;
    let mut description = None;
    for line in fm_lines {
        let trimmed = line.trim();
        if let Some(val) = trimmed.strip_prefix("disable-model-invocation:") {
            if val.trim().eq_ignore_ascii_case("true") {
                disable_model_invocation = true;
            }
        } else if let Some(val) = trimmed.strip_prefix("description:") {
            let unquoted = unquote_yaml_scalar(val.trim());
            if !unquoted.is_empty() {
                description = Some(unquoted);
            }
        }
    }

    ParsedFrontmatter {
        disable_model_invocation,
        description,
        body: source.get(offset..).unwrap_or(""),
    }
}

fn unquote_yaml_scalar(s: &str) -> String {
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let inner = &s[1..s.len() - 1];
        return inner.replace("\\\"", "\"").replace("\\\\", "\\");
    }
    if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        return s[1..s.len() - 1].replace("''", "'");
    }
    s.to_string()
}

/// Discover role/command stems from `<defaults_dir>/roles/*.md` (excluding
/// `README.md`) unioned with `<defaults_dir>/.claude/commands/loom/*.md`.
///
/// Requires `<defaults_dir>/roles/` to be readable so non-Loom trees still fail
/// with [`GenerateError::RolesDirUnreadable`]. Sorted for deterministic output.
pub fn discover_names(defaults_dir: &Path) -> std::io::Result<Vec<String>> {
    let roles_dir = defaults_dir.join("roles");
    let mut names = BTreeSet::new();
    collect_md_stems(&roles_dir, true, &mut names)?;

    let commands_dir = defaults_dir.join(".claude").join("commands").join("loom");
    if commands_dir.is_dir() {
        collect_md_stems(&commands_dir, false, &mut names)?;
    }

    Ok(names.into_iter().collect())
}

fn collect_md_stems(
    dir: &Path,
    skip_readme: bool,
    out: &mut BTreeSet<String>,
) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if skip_readme && stem == "README" {
            continue;
        }
        out.insert(stem.to_string());
    }
    Ok(())
}

/// Derive the one-line `description:` frontmatter field for a skill.
///
/// Precedence:
/// 1. `json_sidecar` (`defaults/roles/<name>.json`) `description` field.
/// 2. Source YAML frontmatter `description:` field (if present).
/// 3. First non-blank paragraph after the first `# ` heading, collapsed to a
///    single line.
#[must_use]
pub fn derive_description(source: &str, json_sidecar: Option<&str>) -> Option<String> {
    if let Some(json_text) = json_sidecar {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(json_text) {
            if let Some(d) = value.get("description").and_then(|d| d.as_str()) {
                let trimmed = d.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    let parsed = parse_leading_frontmatter(source);
    if let Some(d) = parsed.description {
        return Some(d);
    }
    first_paragraph_after_h1(parsed.body)
}

/// The first non-blank paragraph after the file's first `# ` heading,
/// collapsed to one line (internal whitespace runs squashed to single
/// spaces). Returns `None` when there is no heading or no body text follows.
fn first_paragraph_after_h1(source: &str) -> Option<String> {
    let mut lines = source.lines();
    for line in lines.by_ref() {
        if line.starts_with("# ") {
            break;
        }
    }
    let mut para: Vec<&str> = Vec::new();
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !para.is_empty() {
                break;
            }
            continue;
        }
        para.push(trimmed);
    }
    if para.is_empty() {
        None
    } else {
        Some(para.join(" "))
    }
}

/// Escape backslashes and double quotes for a double-quoted YAML scalar.
#[must_use]
pub fn yaml_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Strip a leading YAML frontmatter block (`---` … `---`) from a source file,
/// returning the body that follows it. Returns the input unchanged when there
/// is no leading block.
#[must_use]
pub fn strip_leading_frontmatter(source: &str) -> &str {
    parse_leading_frontmatter(source).body
}

/// Legacy helper kept for direct callers/tests: rewrite flat sibling-skill
/// links `](<name>.md)` to `](../loom-<name>/SKILL.md)`.
#[must_use]
pub fn rewrite_sibling_skill_links(source_content: &str, names: &[String]) -> String {
    let mut out = source_content.to_string();
    for name in names {
        out = out.replace(&format!("]({name}.md#"), &format!("](../loom-{name}/SKILL.md#"));
        out = out.replace(&format!("]({name}.md)"), &format!("](../loom-{name}/SKILL.md)"));
    }
    out
}

/// Location of the file being rendered inside `.agents/skills/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputLocation<'a> {
    TopLevel { owner: &'a str },
    Reference { owner: &'a str },
}

/// Target location inside `.agents/skills/` for a known source stem.
#[derive(Debug, Clone)]
enum TargetKind {
    TopLevel(String),
    Reference { primary_owner: String },
}

/// Compute the relative link path from `from` to `target_stem` inside `.agents/skills/`.
fn relative_target_path(
    from: OutputLocation<'_>,
    target_stem: &str,
    targets: &BTreeMap<String, TargetKind>,
    local_refs: &BTreeSet<String>,
) -> Option<String> {
    let target = targets.get(target_stem)?;
    let (from_owner, in_refs) = match from {
        OutputLocation::TopLevel { owner } => (owner, false),
        OutputLocation::Reference { owner } => (owner, true),
    };
    Some(match target {
        TargetKind::TopLevel(name) => {
            if !in_refs && from_owner == name {
                "SKILL.md".to_string()
            } else if in_refs && from_owner == name {
                "../SKILL.md".to_string()
            } else if in_refs {
                format!("../../loom-{name}/SKILL.md")
            } else {
                format!("../loom-{name}/SKILL.md")
            }
        }
        TargetKind::Reference { primary_owner } => {
            if local_refs.contains(target_stem) {
                if in_refs {
                    format!("./{target_stem}.md")
                } else {
                    format!("./references/{target_stem}.md")
                }
            } else if in_refs {
                format!("../../loom-{primary_owner}/references/{target_stem}.md")
            } else {
                format!("../loom-{primary_owner}/references/{target_stem}.md")
            }
        }
    })
}

/// Rewrite links, `.claude/commands/loom/` paths, and `/loom:<name>` command
/// invocations for a generated skill or reference file.
fn rewrite_content_for_skill(
    source_content: &str,
    from: OutputLocation<'_>,
    top_level: &BTreeSet<String>,
    targets: &BTreeMap<String, TargetKind>,
    local_refs: &BTreeSet<String>,
) -> String {
    // Sort names longest-first so a prefix never eclipses a longer stem in
    // prose scans.
    let mut all_stems: Vec<&String> = targets.keys().collect();
    all_stems.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));

    let linked = links::rewrite_links(source_content, |label, dest, prefix, suffix| {
        let (stem, fragment) = links::command_destination(dest)?;
        let path = relative_target_path(from, &stem, targets, local_refs)?;
        Some(format!("[{label}]({prefix}{path}{fragment}{suffix}"))
    });
    let mut out = String::with_capacity(linked.len());
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;
    let mut is_shell_fence = false;

    for segment in linked.split_inclusive('\n') {
        let trimmed_start = segment.trim_start_matches(' ');
        let indent = segment.len() - trimmed_start.len();
        let line_no_nl = trimmed_start.trim_end_matches(&['\r', '\n'][..]);
        let ch = line_no_nl.as_bytes().first().copied().map(char::from);
        let ticks = ch.map_or(0, |fc| {
            if indent <= 3 && (fc == '`' || fc == '~') {
                line_no_nl.bytes().take_while(|b| *b == fc as u8).count()
            } else {
                0
            }
        });

        if in_fence {
            if ticks >= fence_len && ch == Some(fence_char) && line_no_nl[ticks..].trim().is_empty()
            {
                in_fence = false;
                is_shell_fence = false;
                out.push_str(segment);
                continue;
            }
            if is_shell_fence {
                // Inside shell/bash fences: rewrite `/loom:<top_level>` command
                // invocations, but preserve `.claude/commands/loom/...` paths
                // because bash blocks may inspect installed paths or resync maps.
                out.push_str(&rewrite_slash_commands(segment, top_level));
            } else {
                out.push_str(&rewrite_prose_line(
                    segment, from, top_level, targets, local_refs, &all_stems,
                ));
            }
            continue;
        }

        if ticks >= 3 {
            in_fence = true;
            fence_char = ch.unwrap_or('`');
            fence_len = ticks;
            let lang = line_no_nl[ticks..].trim().to_ascii_lowercase();
            is_shell_fence = matches!(lang.as_str(), "bash" | "sh" | "zsh" | "shell");
            out.push_str(segment);
            continue;
        }

        out.push_str(&rewrite_prose_line(
            segment, from, top_level, targets, local_refs, &all_stems,
        ));
    }

    links::workspace_documents(&out)
}

fn rewrite_prose_line(
    line: &str,
    from: OutputLocation<'_>,
    top_level: &BTreeSet<String>,
    targets: &BTreeMap<String, TargetKind>,
    local_refs: &BTreeSet<String>,
    all_stems: &[&String],
) -> String {
    let mut s = line.to_string();

    for stem in all_stems {
        let Some(rel) = relative_target_path(from, stem, targets, local_refs) else {
            continue;
        };
        // Rewrite literal workspace paths in prose, separate from Markdown links.
        for prefix in ["defaults/.claude/commands/loom/", ".claude/commands/loom/"] {
            let pat = format!("{prefix}{stem}.md");
            if s.contains(&pat) {
                s = s.replace(&pat, &rel);
            }
        }
    }

    rewrite_slash_commands(&s, top_level)
}

/// Rewrite native skill invocations while preserving the literal commands
/// passed in Claude's `-p` / `--print` prompt argument.
fn rewrite_slash_commands(input: &str, top_level: &BTreeSet<String>) -> String {
    const PREFIX: &str = "/loom:";
    static PRINT_PROMPT_PREFIX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?:^|[\s`])(?:-p|--print)(?:[ \t]+|=)["']?$"#).unwrap());
    if !input.contains(PREFIX) {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find(PREFIX) {
        let before = &rest[..idx];
        out.push_str(before);
        let after = &rest[idx + PREFIX.len()..];
        let name_len = after
            .bytes()
            .take_while(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
            .count();
        let candidate = &after[..name_len];
        let next_byte = after.as_bytes().get(name_len).copied();
        let at_boundary = !matches!(next_byte, Some(b'_' | b'A'..=b'Z'));
        // Preserve the verbatim cross-runtime ownership sentence (`This /loom:sweep pre-flighted #...`, #11863).
        let is_verbatim_sweep_proof =
            before.ends_with("This ") && after.starts_with("sweep pre-flighted");
        if name_len > 0
            && at_boundary
            && top_level.contains(candidate)
            && !is_verbatim_sweep_proof
            && !PRINT_PROMPT_PREFIX.is_match(before)
        {
            out.push_str("/loom-");
            out.push_str(candidate);
            rest = &after[name_len..];
        } else {
            out.push_str(PREFIX);
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// Render the full generated `SKILL.md` content for top-level skill `name`.
#[must_use]
pub fn render_skill_md(name: &str, description: &str, source_content: &str) -> String {
    let esc = yaml_escape(description);
    format!(
        "---\n\
         name: loom-{name}\n\
         description: \"{esc}\"\n\
         ---\n\
         {MARKER}\n\
         <!-- GENERATED FILE — DO NOT EDIT DIRECTLY.\n\
         \x20    Produced by `loom-daemon generate-agent-skills` from\n\
         \x20    defaults/.claude/commands/loom/{name}.md (the same source Claude Code\n\
         \x20    reads as /loom:{name} via .claude/commands/loom/). This is the\n\
         \x20    cross-vendor skill-discovery surface (.agents/skills/<name>/SKILL.md)\n\
         \x20    read natively by Codex, Antigravity, Kimi Code, Mistral Vibe, and Grok —\n\
         \x20    see runtime-adapters.md §5. To change this file, edit the source above\n\
         \x20    and re-run the generator; CI (`loom-daemon generate-agent-skills\n\
         \x20    --check`) fails if this file is stale. -->\n\
         \n\
         {source_content}",
    )
}

/// Render a generated `references/<ref_name>.md` content for `parent` skill.
#[must_use]
pub fn render_reference_md(parent: &str, src_name: &str, body_content: &str) -> String {
    format!(
        "{MARKER}\n\
         <!-- GENERATED FILE — DO NOT EDIT DIRECTLY.\n\
         \x20    Produced by `loom-daemon generate-agent-skills` from\n\
         \x20    defaults/.claude/commands/loom/{src_name}.md for skill loom-{parent}.\n\
         \x20    See runtime-adapters.md §5. To change this file, edit the source above\n\
         \x20    and re-run the generator; CI (`loom-daemon generate-agent-skills\n\
         \x20    --check`) fails if this file is stale. -->\n\
         \n\
         {body_content}",
    )
}

fn line_count(text: &str) -> usize {
    text.lines().count()
}

/// Split an oversized reference body at `## ` / `### ` / blank-line boundaries
/// (never inside a fenced code block) so each part stays under
/// [`MAX_REF_BYTES`] and [`MAX_REF_LINES`].
fn chunk_reference_body(parent: &str, src_name: &str, body: &str) -> Vec<(String, String)> {
    let single = render_reference_md(parent, src_name, body);
    if single.len() <= MAX_REF_BYTES && line_count(&single) <= MAX_REF_LINES {
        return vec![(src_name.to_string(), single)];
    }

    let max_part_bytes = MAX_REF_BYTES.saturating_sub(CHUNK_BYTE_HEADROOM);
    let max_part_lines = MAX_REF_LINES.saturating_sub(CHUNK_LINE_HEADROOM);

    let sections = split_at_heading_level(body, "## ");
    let mut units = Vec::new();
    for sec in sections {
        if sec.len() <= max_part_bytes && line_count(&sec) <= max_part_lines {
            units.push(sec);
            continue;
        }
        let sub_sections = split_at_heading_level(&sec, "### ");
        for sub in sub_sections {
            if sub.len() <= max_part_bytes && line_count(&sub) <= max_part_lines {
                units.push(sub);
            } else {
                units.extend(split_at_blank_lines(&sub, max_part_bytes, max_part_lines));
            }
        }
    }

    let mut packed: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_lines = 0usize;
    for unit in units {
        let u_lines = line_count(&unit);
        if !cur.is_empty()
            && (cur.len() + unit.len() > max_part_bytes || cur_lines + u_lines > max_part_lines)
        {
            packed.push(cur);
            cur = String::new();
            cur_lines = 0;
        }
        cur.push_str(&unit);
        cur_lines += u_lines;
    }
    if !cur.is_empty() {
        packed.push(cur);
    }

    if packed.len() <= 1 {
        return vec![(src_name.to_string(), single)];
    }

    let total = packed.len();
    let mut index_lines = vec![
        String::new(),
        "## Split Reference Parts".to_string(),
        String::new(),
        "| Part | File | Sections |".to_string(),
        "|---|---|---|".to_string(),
    ];
    for (idx, part_body) in packed.iter().enumerate() {
        let part_num = idx + 1;
        let file = if part_num == 1 {
            format!("{src_name}.md")
        } else {
            format!("{src_name}-part{part_num}.md")
        };
        let headings = collect_top_headings(part_body, 3);
        let summary = if headings.is_empty() {
            "(continuation)".to_string()
        } else {
            headings.join("; ")
        };
        index_lines.push(format!("| {part_num} of {total} | [`{file}`](./{file}) | {summary} |"));
    }
    index_lines.push(String::new());
    let index_block = index_lines.join("\n");

    let mut files = Vec::with_capacity(total);
    for (idx, part_body) in packed.into_iter().enumerate() {
        let part_body = format!("{}\n", part_body.trim_end_matches(['\r', '\n']));
        let part_num = idx + 1;
        if part_num == 1 {
            let with_index = insert_index_after_h1(&part_body, &index_block);
            files.push((src_name.to_string(), render_reference_md(parent, src_name, &with_index)));
        } else {
            let stem = format!("{src_name}-part{part_num}");
            let with_nav = format!(
                "> **Part {part_num} of {total}** of [`{src_name}.md`](./{src_name}.md).\n\n\
                 {part_body}"
            );
            files.push((stem, render_reference_md(parent, src_name, &with_nav)));
        }
    }
    files
}

fn insert_index_after_h1(body: &str, index_block: &str) -> String {
    let mut fence = FenceState::default();
    let mut lines = body.split_inclusive('\n');
    let prefix_len: usize = lines
        .by_ref()
        .take_while(|line| fence.step(line) || !line.starts_with("## "))
        .map(str::len)
        .sum();
    if prefix_len < body.len() {
        let (head, tail) = body.split_at(prefix_len);
        return format!("{head}{index_block}\n{tail}");
    }
    format!("{index_block}\n{body}")
}

#[derive(Default)]
struct FenceState {
    in_fence: bool,
    fence_char: char,
    fence_len: usize,
}

impl FenceState {
    /// Update CommonMark code-fence state on `line` and return `true` when
    /// `line` is part of a fenced block (opening delimiter, body, or closing
    /// delimiter).
    fn step(&mut self, line: &str) -> bool {
        let trimmed_start = line.trim_start_matches(' ');
        let indent = line.len() - trimmed_start.len();
        let line_no_nl = trimmed_start.trim_end_matches(&['\r', '\n'][..]);
        let ch = line_no_nl.as_bytes().first().copied().map(char::from);
        let ticks = ch.map_or(0, |fc| {
            if indent <= 3 && (fc == '`' || fc == '~') {
                line_no_nl.bytes().take_while(|b| *b == fc as u8).count()
            } else {
                0
            }
        });
        if self.in_fence {
            if ticks >= self.fence_len
                && ch == Some(self.fence_char)
                && line_no_nl[ticks..].trim().is_empty()
            {
                self.in_fence = false;
            }
            true
        } else if ticks >= 3 {
            self.in_fence = true;
            self.fence_char = ch.unwrap_or('`');
            self.fence_len = ticks;
            true
        } else {
            false
        }
    }
}

fn collect_top_headings(body: &str, limit: usize) -> Vec<String> {
    let mut headings = Vec::new();
    let mut fence = FenceState::default();
    for line in body.lines() {
        if fence.step(line) {
            continue;
        }
        if let Some(h) = line
            .strip_prefix("## ")
            .or_else(|| line.strip_prefix("### "))
        {
            let clean = h.trim().replace('|', "/");
            if clean != "Split Reference Parts" {
                headings.push(clean);
                if headings.len() >= limit {
                    break;
                }
            }
        }
    }
    headings
}

fn split_at_heading_level(text: &str, prefix: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut fence = FenceState::default();
    for segment in text.split_inclusive('\n') {
        let fenced = fence.step(segment);
        if !fenced && segment.starts_with(prefix) && !cur.is_empty() {
            out.push(cur);
            cur = String::new();
        }
        cur.push_str(segment);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn split_at_blank_lines(text: &str, max_bytes: usize, max_lines: usize) -> Vec<String> {
    let mut units = Vec::new();
    let mut paragraph = String::new();
    let mut lines = 0;
    let mut fence = FenceState::default();
    for line in text.split_inclusive('\n') {
        let was_fenced = fence.in_fence;
        let fenced = fence.step(line);
        // Preserve each fenced example as a single executable unit. Split an
        // oversized example in its source at a boundary the author controls.
        if !paragraph.is_empty()
            && ((fenced && !was_fenced)
                || (!fenced && (paragraph.len() + line.len() > max_bytes || lines >= max_lines)))
        {
            units.push(std::mem::take(&mut paragraph));
            lines = 0;
        }
        paragraph.push_str(line);
        lines += 1;
        if (fenced && !fence.in_fence) || (!fenced && line.trim().is_empty()) {
            units.push(std::mem::take(&mut paragraph));
            lines = 0;
        }
    }
    if !paragraph.is_empty() {
        units.push(paragraph);
    }
    units
}

/// Errors [`generate_all`] can return, distinguished so a caller can decide
/// what's actionable (a missing source or size violation is a real bug; a
/// missing `roles/` dir means "not a Loom checkout").
#[derive(Debug)]
pub enum GenerateError {
    RolesDirUnreadable(String),
    NoEntryPoints,
    MissingSource {
        name: String,
        path: PathBuf,
    },
    MissingDescription {
        name: String,
    },
    SizeLimitExceeded {
        path: PathBuf,
        bytes: usize,
        max_bytes: usize,
        lines: usize,
        max_lines: usize,
    },
}

impl std::fmt::Display for GenerateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GenerateError::RolesDirUnreadable(e) => {
                write!(f, "could not read the roles directory: {e}")
            }
            GenerateError::NoEntryPoints => {
                write!(f, "source tree contains no invocable agent skills")
            }
            GenerateError::MissingSource { name, path } => {
                write!(f, "source not found for '{name}': {}", path.display())
            }
            GenerateError::MissingDescription { name } => {
                write!(f, "could not derive a description for '{name}'")
            }
            GenerateError::SizeLimitExceeded {
                path,
                bytes,
                max_bytes,
                lines,
                max_lines,
            } => {
                write!(
                    f,
                    "{} exceeds size limit: {bytes}B / {lines}L (max {max_bytes}B / {max_lines}L)",
                    path.display()
                )
            }
        }
    }
}

impl std::error::Error for GenerateError {}

struct LoadedSource {
    name: String,
    raw: String,
    disable_model_invocation: bool,
    fm_description: Option<String>,
    body_start_offset: usize,
}

impl LoadedSource {
    fn body(&self) -> &str {
        &self.raw[self.body_start_offset..]
    }
}

/// Generate every `SKILL.md` and `references/*.md` for the role and command set
/// discovered under `<defaults_dir>`. Pure — reads sources, returns rendered
/// content; callers decide whether to write, diff, or list.
pub fn generate_all(defaults_dir: &Path) -> Result<Vec<GeneratedSkill>, GenerateError> {
    let names = discover_names(defaults_dir)
        .map_err(|e| GenerateError::RolesDirUnreadable(e.to_string()))?;
    let commands_dir = defaults_dir.join(".claude").join("commands").join("loom");
    let roles_dir = defaults_dir.join("roles");
    let out_root = defaults_dir.join(".agents").join("skills");

    let mut sources = BTreeMap::new();
    for name in &names {
        let src_path = commands_dir.join(format!("{name}.md"));
        let raw = fs::read_to_string(&src_path).map_err(|_| GenerateError::MissingSource {
            name: name.clone(),
            path: src_path.clone(),
        })?;
        let parsed = parse_leading_frontmatter(&raw);
        let body_start_offset = raw.len() - parsed.body.len();
        sources.insert(
            name.clone(),
            LoadedSource {
                name: name.clone(),
                disable_model_invocation: parsed.disable_model_invocation,
                fm_description: parsed.description,
                body_start_offset,
                raw,
            },
        );
    }

    let top_level: BTreeSet<String> = sources
        .values()
        .filter(|s| !s.disable_model_invocation)
        .map(|s| s.name.clone())
        .collect();
    // An empty or reference-only payload has no authority to retire skills.
    if top_level.is_empty() {
        return Err(GenerateError::NoEntryPoints);
    }

    // Classify every sub-document (`disable-model-invocation: true`) into
    // prefix-owned (`<parent>-*`) vs. cross-role shared references.
    let mut prefix_owned: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut shared_subdocs: BTreeSet<String> = BTreeSet::new();
    let mut subdoc_primary_owner: BTreeMap<String, String> = BTreeMap::new();

    for src in sources.values().filter(|s| s.disable_model_invocation) {
        if let Some(parent) = find_prefix_owner(&src.name, &top_level) {
            prefix_owned
                .entry(parent.to_string())
                .or_default()
                .insert(src.name.clone());
            subdoc_primary_owner.insert(src.name.clone(), parent.to_string());
        } else {
            shared_subdocs.insert(src.name.clone());
        }
    }

    // For each top-level skill, compute the exact set of sub-documents it
    // bundles in `references/` (prefix-owned + transitive closure of any
    // shared sub-docs referenced by that bundle).
    let shared_links: BTreeMap<_, BTreeSet<_>> = sources
        .iter()
        .map(|(name, src)| {
            let links = links::command_links(src.body())
                .filter(|stem| shared_subdocs.contains(stem))
                .collect();
            (name.as_str(), links)
        })
        .collect();
    let mut skill_refs: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for parent in &top_level {
        let mut bundle = prefix_owned.get(parent).cloned().unwrap_or_default();
        let mut queue: Vec<String> = std::iter::once(parent.clone())
            .chain(bundle.iter().cloned())
            .collect();
        while let Some(cur_name) = queue.pop() {
            if let Some(cur_src) = sources.get(&cur_name) {
                for shared in &shared_subdocs {
                    if !bundle.contains(shared)
                        && (shared_links[cur_name.as_str()].contains(shared)
                            || mentions_doc_path(cur_src.body(), shared))
                    {
                        bundle.insert(shared.clone());
                        subdoc_primary_owner
                            .entry(shared.clone())
                            .or_insert_with(|| parent.clone());
                        queue.push(shared.clone());
                    }
                }
            }
        }
        skill_refs.insert(parent.clone(), bundle);
    }

    let mut targets: BTreeMap<String, TargetKind> = BTreeMap::new();
    for name in &top_level {
        targets.insert(name.clone(), TargetKind::TopLevel(name.clone()));
    }
    for (subdoc, owner) in &subdoc_primary_owner {
        targets.insert(
            subdoc.clone(),
            TargetKind::Reference {
                primary_owner: owner.clone(),
            },
        );
    }

    let mut out = Vec::new();
    let mut sections = links::SectionIndex::default();
    for parent in &top_level {
        let src = &sources[parent];
        let json_path = roles_dir.join(format!("{parent}.json"));
        let json_text = fs::read_to_string(&json_path).ok();
        let raw_description = derive_description_with_parsed(
            src.body(),
            src.fm_description.as_deref(),
            json_text.as_deref(),
        )
        .ok_or_else(|| GenerateError::MissingDescription {
            name: parent.clone(),
        })?;
        let description = rewrite_slash_commands(&raw_description, &top_level);

        let local_refs = &skill_refs[parent];
        let body = rewrite_content_for_skill(
            src.body(),
            OutputLocation::TopLevel { owner: parent },
            &top_level,
            &targets,
            local_refs,
        );
        let content = render_skill_md(parent, &description, &body);
        let out_path = out_root.join(format!("loom-{parent}")).join("SKILL.md");
        let start = out.len();
        out.push(GeneratedSkill {
            name: parent.clone(),
            out_path,
            content,
        });

        sections.add(src.body(), &out[start..]);

        for ref_name in local_refs {
            let start = out.len();
            let ref_src = &sources[ref_name];
            let rewritten_ref_body = rewrite_content_for_skill(
                ref_src.body(),
                OutputLocation::Reference { owner: parent },
                &top_level,
                &targets,
                local_refs,
            );
            for (file_stem, ref_content) in
                chunk_reference_body(parent, ref_name, &rewritten_ref_body)
            {
                let ref_out_path = out_root
                    .join(format!("loom-{parent}"))
                    .join("references")
                    .join(format!("{file_stem}.md"));
                out.push(GeneratedSkill {
                    name: format!("{parent}/references/{file_stem}"),
                    out_path: ref_out_path,
                    content: ref_content,
                });
            }
            sections.add(ref_src.body(), &out[start..]);
        }
    }

    for skill in &mut out {
        skill.content = sections.resolve(skill);
        let (bytes, lines) = if skill.out_path.ends_with("SKILL.md") {
            (MAX_SKILL_BYTES, MAX_SKILL_LINES)
        } else {
            (MAX_REF_BYTES, MAX_REF_LINES)
        };
        validate_size(&skill.out_path, &skill.content, bytes, lines)?;
    }
    Ok(out)
}

fn validate_size(
    path: &Path,
    content: &str,
    max_bytes: usize,
    max_lines: usize,
) -> Result<(), GenerateError> {
    let bytes = content.len();
    let lines = line_count(content);
    if bytes > max_bytes || lines > max_lines {
        return Err(GenerateError::SizeLimitExceeded {
            path: path.to_path_buf(),
            bytes,
            max_bytes,
            lines,
            max_lines,
        });
    }
    Ok(())
}

fn derive_description_with_parsed(
    body: &str,
    fm_description: Option<&str>,
    json_sidecar: Option<&str>,
) -> Option<String> {
    if let Some(json_text) = json_sidecar {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(json_text) {
            if let Some(d) = value.get("description").and_then(|d| d.as_str()) {
                let trimmed = d.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    if let Some(d) = fm_description {
        let trimmed = d.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    first_paragraph_after_h1(body)
}

fn find_prefix_owner<'a>(subdoc: &str, top_level: &'a BTreeSet<String>) -> Option<&'a str> {
    top_level
        .iter()
        .filter(|parent| {
            subdoc
                .strip_prefix(parent.as_str())
                .is_some_and(|rest| rest.starts_with('-'))
        })
        .max_by_key(|parent| parent.len())
        .map(String::as_str)
}

fn mentions_doc_path(body: &str, doc_stem: &str) -> bool {
    let needle = format!("{doc_stem}.md");
    body.contains(&format!(".claude/commands/loom/{needle}"))
        || body.contains(&format!("`{needle}`"))
}

/// Generated output belongs to this defaults tree only along physical paths.
pub(crate) fn output_has_symlink(defaults: &Path, path: &Path) -> bool {
    path.ancestors()
        .take_while(|p| p.starts_with(defaults))
        .any(|p| p.is_symlink())
}

/// Every committed file under `<defaults_dir>/.agents/skills/loom-*/SKILL.md`
/// or `loom-*/references/*.md` with no matching entry in `skills` — a mirror
/// left behind by a retired role doc or retired sub-doc skill (#17202, #17278).
///
/// Only the shapes the generator owns (`loom-*/SKILL.md` and
/// `loom-*/references/*.md`) are audited; consumer skills outside `loom-` or
/// unrelated files are left alone. Sorted for deterministic output.
pub fn find_orphans(
    defaults_dir: &Path,
    skills: &[GeneratedSkill],
) -> std::io::Result<Vec<PathBuf>> {
    let out_root = defaults_dir.join(".agents").join("skills");
    if output_has_symlink(defaults_dir, &out_root) {
        return Ok(Vec::new());
    }
    let entries = match fs::read_dir(&out_root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let expected: BTreeSet<&Path> = skills.iter().map(|s| s.out_path.as_path()).collect();
    let mut orphans = Vec::new();
    for entry in entries {
        let entry = entry?;
        let dir = entry.path();
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let Some(dir_name) = dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !dir_name.starts_with("loom-") {
            continue;
        }
        // The entry's own spelling, never a composed path: on a
        // case-insensitive filesystem `dir.join("SKILL.md")` resolves a
        // `skill.md`, which is not a skill's entry point (#17962).
        for file in fs::read_dir(&dir)? {
            let file = file?;
            let path = file.path();
            if file.file_name() == "SKILL.md"
                && file.file_type()?.is_file()
                && !expected.contains(path.as_path())
            {
                orphans.push(path);
            }
        }
        let refs_dir = dir.join("references");
        if fs::symlink_metadata(&refs_dir).is_ok_and(|m| m.is_dir()) {
            for ref_entry in fs::read_dir(&refs_dir)? {
                let ref_entry = ref_entry?;
                let ref_path = ref_entry.path();
                if ref_entry.file_type()?.is_file()
                    && ref_path.extension().and_then(|e| e.to_str()) == Some("md")
                    && !expected.contains(ref_path.as_path())
                {
                    orphans.push(ref_path);
                }
            }
        }
    }
    orphans.sort();
    Ok(orphans)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    #[test]
    fn description_prefers_json_sidecar() {
        let json = r#"{"name":"Builder","description":"Implements loom:issue work"}"#;
        let source = "# Development Worker\n\nSome other prose.\n";
        assert_eq!(
            derive_description(source, Some(json)).as_deref(),
            Some("Implements loom:issue work")
        );
    }

    #[test]
    fn description_uses_frontmatter_when_json_absent() {
        let source = "---\ndescription: \"Watch fleet health\"\n---\n# Fleet Watch\n\nBody.\n";
        assert_eq!(derive_description(source, None).as_deref(), Some("Watch fleet health"));
    }

    #[test]
    fn description_falls_back_to_first_paragraph() {
        let source = "# Hermit Patterns Reference\n\nThis file contains detailed patterns.\nSecond line of the same paragraph.\n\nA second paragraph that must not be included.\n";
        assert_eq!(
            derive_description(source, None).as_deref(),
            Some("This file contains detailed patterns. Second line of the same paragraph.")
        );
    }

    #[test]
    fn description_falls_back_when_json_has_no_description_field() {
        let json = r#"{"name":"Builder"}"#;
        let source = "# Heading\n\nBody paragraph.\n";
        assert_eq!(derive_description(source, Some(json)).as_deref(), Some("Body paragraph."));
    }

    #[test]
    fn description_none_when_no_body_follows_heading() {
        let source = "# Heading\n";
        assert_eq!(derive_description(source, None), None);
    }

    #[test]
    fn yaml_escape_handles_quotes_and_backslashes() {
        assert_eq!(yaml_escape(r#"a "quoted" \path"#), r#"a \"quoted\" \\path"#);
    }

    #[test]
    fn strip_removes_a_leading_frontmatter_block() {
        let src = "---\ndisable-model-invocation: true\n---\n# Heading\n\nBody.\n";
        assert_eq!(strip_leading_frontmatter(src), "# Heading\n\nBody.\n");
    }

    #[test]
    fn strip_accepts_ellipsis_closer_and_crlf_lines() {
        assert_eq!(strip_leading_frontmatter("---\nx: 1\n...\nrest\n"), "rest\n");
        assert_eq!(strip_leading_frontmatter("---\r\nx: 1\r\n---\r\nrest\r\n"), "rest\r\n");
    }

    #[test]
    fn strip_leaves_sources_without_a_leading_block_alone() {
        for src in [
            "# Heading\n\nBody.\n",
            "Prose before any heading.\n",
            "---\nnot frontmatter\n",
            "",
        ] {
            assert_eq!(strip_leading_frontmatter(src), src);
        }
    }

    #[test]
    fn repository_documents_use_workspace_paths_in_skills_and_references() {
        let tmp = tempfile::tempdir().unwrap();
        let defaults = tmp.path();
        write(&defaults.join("roles/builder.md"), "symlink-placeholder");
        write(&defaults.join("roles/builder.json"), r#"{"description":"Builds"}"#);
        write(
            &defaults.join(".claude/commands/loom/builder.md"),
            "# Builder\n\n[d](../../../.loom/docs/x.md) [p](builder-pr.md)\n",
        );
        write(
            &defaults.join(".claude/commands/loom/builder-pr.md"),
            "---\ndisable-model-invocation: true\n---\n# PR\n\n[d](../../../.loom/docs/x.md) [b](builder.md)\n",
        );
        let skills = generate_all(defaults).unwrap();
        let top = skills.iter().find(|s| s.name == "builder").unwrap();
        assert!(top.content.contains("workspace `.loom/docs/x.md`"));
        let r = skills
            .iter()
            .find(|s| s.name == "builder/references/builder-pr")
            .unwrap();
        assert!(r.content.contains("workspace `.loom/docs/x.md`"));
        assert!(r.content.contains("](../SKILL.md)"));
    }

    #[test]
    fn subdocs_with_disable_model_invocation_go_to_references_not_top_level() {
        let tmp = tempfile::tempdir().unwrap();
        let defaults = tmp.path();
        write(&defaults.join("roles/builder.md"), "symlink-placeholder");
        write(&defaults.join("roles/builder.json"), r#"{"description":"Builds"}"#);
        write(
            &defaults.join(".claude/commands/loom/builder.md"),
            "# Builder\n\nSee [PR guide](builder-pr.md#dco) and [shared](shared-notes.md).\n",
        );
        write(
            &defaults.join(".claude/commands/loom/builder-pr.md"),
            "---\ndisable-model-invocation: true\n---\n# Builder PR\n\nReturn to [builder](builder.md).\n",
        );
        write(
            &defaults.join(".claude/commands/loom/shared-notes.md"),
            "---\ndisable-model-invocation: true\n---\n# Shared Notes\n\nShared body.\n",
        );

        let skills = generate_all(defaults).unwrap();
        // Only builder is a top-level SKILL.md; builder-pr and shared-notes live under references/.
        let top_levels: Vec<&str> = skills
            .iter()
            .filter(|s| s.out_path.ends_with("SKILL.md"))
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(top_levels, vec!["builder"]);

        let builder = skills.iter().find(|s| s.name == "builder").unwrap();
        assert!(builder
            .content
            .contains("](./references/builder-pr.md#dco)"));
        assert!(builder.content.contains("](./references/shared-notes.md)"));

        let pr_ref = skills
            .iter()
            .find(|s| s.name == "builder/references/builder-pr")
            .unwrap();
        assert_eq!(
            pr_ref.out_path,
            defaults.join(".agents/skills/loom-builder/references/builder-pr.md")
        );
        assert!(pr_ref.content.starts_with(MARKER));
        assert!(!pr_ref.content.contains("disable-model-invocation"));
        assert!(pr_ref.content.contains("](../SKILL.md)"));

        assert!(skills
            .iter()
            .any(|s| s.name == "builder/references/shared-notes"));
    }

    #[test]
    fn operator_commands_without_roles_symlink_are_discovered() {
        let tmp = tempfile::tempdir().unwrap();
        let defaults = tmp.path();
        write(&defaults.join("roles/README.md"), "# Roles\n");
        write(
            &defaults.join(".claude/commands/loom/sweep.md"),
            "---\ndescription: \"Run issue lifecycle\"\n---\n# Sweep\n\nRun `/loom:builder` and `.claude/commands/loom/sweep-args.md`.\n",
        );
        write(
            &defaults.join(".claude/commands/loom/sweep-args.md"),
            "---\ndisable-model-invocation: true\n---\n# Sweep Args\n\nBack to `/loom:sweep`.\n",
        );
        write(
            &defaults.join(".claude/commands/loom/builder.md"),
            "# Builder\n\nBuilds things.\n",
        );

        let skills = generate_all(defaults).unwrap();
        let sweep = skills.iter().find(|s| s.name == "sweep").unwrap();
        assert!(sweep
            .content
            .contains("description: \"Run issue lifecycle\""));
        assert!(sweep.content.contains("`/loom-builder`"));
        assert!(sweep.content.contains("`./references/sweep-args.md`"));

        let args = skills
            .iter()
            .find(|s| s.name == "sweep/references/sweep-args")
            .unwrap();
        assert!(args.content.contains("`/loom-sweep`"));
    }

    #[test]
    fn slash_command_rewrite_respects_boundaries() {
        let mut top = BTreeSet::new();
        top.insert("builder".to_string());
        top.insert("sweep".to_string());
        // `loom:building` after a `/` is a label pair, not `/loom:builder`.
        let src = "Run /loom:sweep 42 and /loom:builder, keep loom:issue/loom:building intact.";
        let got = rewrite_slash_commands(src, &top);
        assert_eq!(
            got,
            "Run /loom-sweep 42 and /loom-builder, keep loom:issue/loom:building intact."
        );
    }

    #[test]
    fn rendering_keeps_claude_child_invocations_in_prose_and_shell_fences() {
        let source = r#"Run `/loom:sweep 42`, or launch `claude -p "/loom:sweep 42"`.

```bash
claude --print '/loom:sweep 42'
# Child prompt argument: -p "/loom:sweep 42 --claim-owned 42"
```

```text
/loom:sweep 42
```
"#;
        let rendered = rewrite_content_for_skill(
            source,
            OutputLocation::Reference { owner: "sweep" },
            &BTreeSet::from(["sweep".to_string()]),
            &BTreeMap::new(),
            &BTreeSet::new(),
        );
        assert_eq!(
            rendered,
            source
                .replace("Run `/loom:sweep", "Run `/loom-sweep")
                .replace("\n/loom:sweep 42\n", "\n/loom-sweep 42\n")
        );
    }

    #[test]
    fn render_skill_md_carries_marker_and_frontmatter() {
        let rendered =
            render_skill_md("builder", "Implements issues", "# Development Worker\n\nBody.\n");
        assert!(rendered.starts_with("---\nname: loom-builder\n"));
        assert!(rendered.contains("description: \"Implements issues\"\n"));
        assert!(rendered.contains(MARKER));
        assert!(rendered.contains("# Development Worker\n\nBody.\n"));
        let marker_idx = rendered.find(MARKER).unwrap();
        let second_delim_idx = rendered.match_indices("---\n").nth(1).unwrap().0;
        let between = &rendered[second_delim_idx + 4..marker_idx];
        assert!(between.trim().is_empty());
    }

    #[test]
    fn the_generator_writes_only_what_proves_generated() {
        for (text, site) in [
            (
                render_skill_md("builder", "Implements issues", "# Development Worker\n\nBody.\n"),
                MarkerSite::SkillMd,
            ),
            (
                render_skill_md("sweep", "a `---` mid-line is not a delimiter", "---\n# Body\n"),
                MarkerSite::SkillMd,
            ),
            (render_reference_md("builder", "builder-pr", "# Builder PR\n"), MarkerSite::Page),
        ] {
            assert!(is_generated(&text, site), "{text}");
        }
    }

    #[test]
    fn is_generated_goes_by_position_not_by_substring() {
        let page = |text: &str| is_generated(text, MarkerSite::Page);
        let skill = |text: &str| is_generated(text, MarkerSite::SkillMd);

        // A page: the marker is line 1, under LF or CRLF, with or without a
        // final newline.
        assert!(page(&format!("{MARKER}\nbody\n")));
        assert!(page(&format!("{MARKER}\r\nbody\r\n")));
        assert!(page(MARKER));
        // Quoted in a fence, mid-line, or as an indented or padded line.
        assert!(!page(&format!("# Notes\n\n```\n{MARKER}\n```\n")));
        assert!(!page(&format!("see {MARKER} above\n")));
        assert!(!page(&format!("  {MARKER}\n")));
        assert!(!page(&format!("{MARKER} \n")));
        assert!(!page(""));

        // A SKILL.md: the marker is the first line after the closed frontmatter.
        let generated = format!("---\nname: loom-x\ndescription: \"D\"\n---\n{MARKER}\nbody\n");
        assert!(skill(&generated));
        assert!(skill(&generated.replace('\n', "\r\n")));
        assert!(skill(&format!("---\n---\n{MARKER}\n")));
        assert!(skill(&format!("---\nname: a\n---\n{MARKER}")));
        // The marker inside the frontmatter, or a line after its close.
        assert!(!skill(&format!("---\n{MARKER}\n---\nbody\n")));
        assert!(!skill(&format!("---\nname: a\n---\n\n{MARKER}\n")));
        // An unclosed frontmatter, or none at all: neither is generated.
        assert!(!skill(&format!("---\n{MARKER}\n")));
        assert!(!skill(&format!("{MARKER}\nbody\n")));
        // Quoted in the body.
        assert!(!skill(&format!("---\nname: a\n---\n# T\n\n```\n{MARKER}\n```\n")));
        assert!(!skill(&format!("---\nname: a\n---\nsee {MARKER}\n{MARKER} x\n")));
        assert!(!skill(""));
        // NUL bytes are content: UTF-16LE text holds no marker line.
        let utf16: String = generated.chars().flat_map(|c| [c, '\0']).collect();
        assert!(!skill(&utf16));
        assert!(!page(&format!("{MARKER}\0\n")));

        // Each site is judged by its own line.
        assert!(!page(&generated));
    }

    #[test]
    fn marker_site_is_the_role_under_the_skills_directory() {
        let root = Path::new("/w/.agents/skills");
        let site = |rel: &str| MarkerSite::of(root, &root.join(rel));
        assert_eq!(site("loom-x/SKILL.md"), MarkerSite::SkillMd);
        for rel in [
            "loom-x/references/a.md",
            "loom-x/references/SKILL.md",
            "loom-x/NOTES.md",
            "loom-x/skill.md",
            "SKILL.md",
        ] {
            assert_eq!(site(rel), MarkerSite::Page, "{rel}");
        }
    }

    #[test]
    fn rewrite_points_sibling_skill_links_at_their_generated_path() {
        let names = vec!["reference-notes".to_string(), "driver".to_string()];
        let src = "lives in [`reference-notes.md`](reference-notes.md).\n";
        assert_eq!(
            rewrite_sibling_skill_links(src, &names),
            "lives in [`reference-notes.md`](../loom-reference-notes/SKILL.md).\n"
        );
    }

    #[test]
    fn generate_all_rejects_oversized_top_level_skill() {
        let tmp = tempfile::tempdir().unwrap();
        let defaults = tmp.path();
        write(&defaults.join("roles/huge.md"), "symlink-placeholder");
        let big_body = format!("# Huge\n\nSummary.\n\n{}", "a".repeat(MAX_SKILL_BYTES + 100));
        write(&defaults.join(".claude/commands/loom/huge.md"), &big_body);

        let err = generate_all(defaults).unwrap_err();
        assert!(matches!(err, GenerateError::SizeLimitExceeded { .. }));
    }

    #[test]
    fn oversized_reference_is_chunked_within_limits() {
        let tmp = tempfile::tempdir().unwrap();
        let defaults = tmp.path();
        write(&defaults.join("roles/guide.md"), "symlink-placeholder");
        write(&defaults.join("roles/guide.json"), r#"{"description":"Guide"}"#);
        write(
            &defaults.join(".claude/commands/loom/guide.md"),
            "# Guide\n\nSee [section](guide-docs.md#using-loomguide-1).\n",
        );
        let section_a = format!(
            "## Using /loom:guide\n\n[Second](#using-loomguide-1)\n\n{}\n",
            "word ".repeat(5_000)
        );
        let section_b = format!(
            "## Using /loom:guide\n\n[First](#using-loomguide)\n\n{}\n",
            "word ".repeat(5_000)
        );
        write(
            &defaults.join(".claude/commands/loom/guide-docs.md"),
            &format!("---\ndisable-model-invocation: true\n---\n# Guide Docs\n\n{section_a}\n{section_b}"),
        );

        let skills = generate_all(defaults).unwrap();
        let parts: Vec<&GeneratedSkill> = skills
            .iter()
            .filter(|s| s.name.starts_with("guide/references/guide-docs"))
            .collect();
        assert!(parts.len() >= 2, "expected chunked parts, got {}", parts.len());
        for p in &parts {
            assert!(p.content.len() <= MAX_REF_BYTES);
            assert!(line_count(&p.content) <= MAX_REF_LINES);
        }
        assert!(skills[0]
            .content
            .contains("](./references/guide-docs-part2.md#using-loom-guide)"));
        assert!(parts[0]
            .content
            .contains("](guide-docs-part2.md#using-loom-guide)"));
        assert!(parts[1]
            .content
            .contains("](guide-docs.md#using-loom-guide)"));
        assert!(parts[0].content.contains("## Split Reference Parts"));
        assert!(parts[1].content.contains("Part 2 of"));
    }

    #[test]
    fn generate_all_errors_on_missing_source() {
        let tmp = tempfile::tempdir().unwrap();
        let defaults = tmp.path();
        write(&defaults.join("roles/ghost.md"), "symlink-placeholder");
        let err = generate_all(defaults).unwrap_err();
        assert!(matches!(err, GenerateError::MissingSource { .. }));
    }

    #[test]
    fn generate_all_excludes_readme() {
        let tmp = tempfile::tempdir().unwrap();
        let defaults = tmp.path();
        write(&defaults.join("roles/README.md"), "# index\n");
        assert!(matches!(generate_all(defaults), Err(GenerateError::NoEntryPoints)));
    }

    /// The committed `defaults/.agents/skills/` copies must equal what the
    /// generator renders from the role/command docs, and every file must pass
    /// the size/line caps (#17202, #17278).
    #[test]
    fn committed_agent_skills_match_generator_output() {
        let defaults = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("defaults");
        let skills = generate_all(&defaults).unwrap();
        assert!(!skills.is_empty(), "generator produced no skills from {}", defaults.display());

        let mut problems = Vec::new();
        for skill in &skills {
            match fs::read_to_string(&skill.out_path) {
                Ok(on_disk) if on_disk == skill.content => {}
                Ok(_) => problems.push(format!("STALE:   {}", skill.out_path.display())),
                Err(_) => problems.push(format!("MISSING: {}", skill.out_path.display())),
            }
        }
        for orphan in find_orphans(&defaults, &skills).unwrap() {
            problems.push(format!("ORPHAN:  {}", orphan.display()));
        }
        assert!(
            problems.is_empty(),
            "committed defaults/.agents/skills are out of sync with defaults/.claude/commands/loom:\n{}\n\
             Regenerate with: loom-daemon generate-agent-skills --defaults defaults\n\
             `git rm` any ORPHAN whose role/skill was retired",
            problems.join("\n")
        );
    }

    fn one_generated_skill(defaults: &Path) -> Vec<GeneratedSkill> {
        write(&defaults.join("roles/builder.md"), "symlink-placeholder");
        write(
            &defaults.join(".claude/commands/loom/builder.md"),
            "# Development Worker\n\nYou are a skilled software engineer.\n",
        );
        generate_all(defaults).unwrap()
    }

    #[test]
    fn find_orphans_reports_a_retired_role_and_retired_reference() {
        let tmp = tempfile::tempdir().unwrap();
        let defaults = tmp.path();
        let skills = one_generated_skill(defaults);

        assert!(find_orphans(defaults, &skills).unwrap().is_empty());

        write(&skills[0].out_path, &skills[0].content);
        assert!(find_orphans(defaults, &skills).unwrap().is_empty());

        let gone = defaults.join(".agents/skills/loom-gone/SKILL.md");
        write(&gone, "a mirror whose role doc was retired");
        let gone_ref = defaults.join(".agents/skills/loom-builder/references/old-ref.md");
        write(&gone_ref, "stale reference");
        assert_eq!(find_orphans(defaults, &skills).unwrap(), vec![gone_ref, gone]);
    }

    /// Discovery takes the directory entry's spelling, so a `skill.md` is
    /// never handed on as the `SKILL.md` a case-insensitive filesystem would
    /// resolve it to.
    #[test]
    fn find_orphans_does_not_report_a_lowercase_skill_md() {
        let tmp = tempfile::tempdir().unwrap();
        let lower = tmp.path().join(".agents/skills/loom-gone/skill.md");
        write(&lower, &format!("---\nname: a\n---\n{MARKER}\n"));
        assert!(find_orphans(tmp.path(), &[]).unwrap().is_empty());
    }

    #[test]
    fn find_orphans_ignores_other_shapes_and_sorts_its_output() {
        let tmp = tempfile::tempdir().unwrap();
        let defaults = tmp.path();
        let skills = one_generated_skill(defaults);
        write(&skills[0].out_path, &skills[0].content);
        write(
            &defaults.join(".agents/skills/consumer-skill/SKILL.md"),
            "the repo's own skill, not a Loom mirror",
        );
        write(
            &defaults.join(".agents/skills/loom-hollow/reference.md"),
            "a loom- directory with no SKILL.md",
        );
        assert!(find_orphans(defaults, &skills).unwrap().is_empty());

        let zeta = defaults.join(".agents/skills/loom-zeta/SKILL.md");
        let alpha = defaults.join(".agents/skills/loom-alpha/SKILL.md");
        write(&zeta, "stale");
        write(&alpha, "stale");
        assert_eq!(find_orphans(defaults, &skills).unwrap(), vec![alpha, zeta]);
    }

    #[test]
    fn oversized_indivisible_fence_requires_an_authored_break() {
        let tmp = tempfile::tempdir().unwrap();
        let defaults = tmp.path();
        write(&defaults.join("roles/guide.md"), "symlink-placeholder");
        write(&defaults.join("roles/guide.json"), r#"{"description":"Guide"}"#);
        write(
            &defaults.join(".claude/commands/loom/guide.md"),
            "# Guide\n\nSee [docs](guide-big.md).\n",
        );
        let mut bash_body = String::from("```bash\n");
        for i in 0..80 {
            bash_body
                .push_str(&format!("helper_fn_{i}() {{\n  echo \"{}\"\n}}\n\n", "x".repeat(600)));
        }
        bash_body.push_str("```\n");
        write(
            &defaults.join(".claude/commands/loom/guide-big.md"),
            &format!("---\ndisable-model-invocation: true\n---\n# Guide Big\n\n## Helpers\n\n{bash_body}"),
        );

        let err = generate_all(defaults).unwrap_err();
        assert!(matches!(err, GenerateError::SizeLimitExceeded { .. }));
    }

    #[test]
    fn retired_subdoc_skill_dirs_are_never_top_level_and_flagged_as_orphans() {
        let defaults = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("defaults");
        let skills = generate_all(&defaults).unwrap();
        for retired_dir in RETIRED_SUBDOC_SKILL_DIRS {
            assert!(
                !skills
                    .iter()
                    .any(|s| s.out_path.ends_with(format!("{retired_dir}/SKILL.md"))),
                "{retired_dir} must be packaged under references/, never as a top-level SKILL.md"
            );
        }
    }
}
