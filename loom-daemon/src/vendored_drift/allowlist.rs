//! The allowlist, the findings it produces, and the `check` /
//! `write-allowlist` entry points. The contract is in [`super`].

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{anyhow, bail, Context as _, Result};

use super::{
    compare, is_lower_hex, parse_units, sha256_hex, Delta, DeltaKind, Pin, Stats, UnitKind,
    TOPLEVEL,
};

// ---------------------------------------------------------------------------
// Allowlist
// ---------------------------------------------------------------------------

/// One allowlisted difference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// How the unit differs.
    pub kind: DeltaKind,
    /// Function name, or [`TOPLEVEL`].
    pub name: String,
    /// The vendored text's sha256 this entry was written against.
    pub vendored: Option<String>,
    /// The source text's sha256 this entry was written against.
    pub source: Option<String>,
}

/// The parsed allowlist: the pin it was written against, and its entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Allowlist {
    /// Must equal the vendored header's pin.
    pub pin: Pin,
    /// One entry per differing unit.
    pub entries: Vec<Entry>,
}

impl Allowlist {
    /// Parse an allowlist. Blank lines and `#` lines are ignored; every other
    /// line is `<kind> <name> [vendored=<sha256>] [source=<sha256>]` with
    /// exactly the hashes its kind needs.
    pub fn parse(text: &str) -> Result<Allowlist> {
        let pin = Pin::parse(text).map_err(|e| anyhow!("allowlist pin: {e}"))?;
        let mut entries = Vec::new();
        let mut seen = BTreeMap::new();
        for (idx, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let bad = |what: String| anyhow!("allowlist line {}: {what}", idx + 1);
            let mut fields = line.split_whitespace();
            let kind = fields.next().and_then(DeltaKind::parse).ok_or_else(|| {
                bad("first field is not modified, vendored-only or source-only".into())
            })?;
            let name = fields
                .next()
                .ok_or_else(|| bad("lacks a unit name".into()))?;
            if name != TOPLEVEL && !name.bytes().all(super::is_ident) {
                return Err(bad(format!("`{name}` is not a function name")));
            }
            let mut vendored = None;
            let mut source = None;
            for field in fields {
                let (key, value) = field
                    .split_once('=')
                    .ok_or_else(|| bad(format!("`{field}` is not `key=value`")))?;
                if !is_lower_hex(value, 64) {
                    return Err(bad(format!("`{key}` is not 64 hex digits")));
                }
                match key {
                    "vendored" => vendored = Some(value.to_string()),
                    "source" => source = Some(value.to_string()),
                    _ => return Err(bad(format!("unknown field `{key}`"))),
                }
            }
            let (need_vendored, need_source) = match kind {
                DeltaKind::Modified => (true, true),
                DeltaKind::VendoredOnly => (true, false),
                DeltaKind::SourceOnly => (false, true),
            };
            if need_vendored != vendored.is_some() || need_source != source.is_some() {
                let needs = match kind {
                    DeltaKind::Modified => "both `vendored=` and `source=`",
                    DeltaKind::VendoredOnly => "`vendored=` only",
                    DeltaKind::SourceOnly => "`source=` only",
                };
                return Err(bad(format!("a {} entry carries {needs}", kind.key())));
            }
            if seen.insert(name.to_string(), idx + 1).is_some() {
                return Err(bad(format!("`{name}` is listed twice")));
            }
            entries.push(Entry {
                kind,
                name: name.to_string(),
                vendored,
                source,
            });
        }
        Ok(Allowlist { pin, entries })
    }
}

/// The allowlist for exactly `deltas`: its header, the pin and one line per
/// delta, in [`compare`]'s order.
#[must_use]
pub fn render_allowlist(pin: &Pin, deltas: &[Delta], vendored_label: &str) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "# Local deltas of {vendored_label} against its pinned source, read by\n\
         # `loom-daemon vendored-drift check` in CI (#16457).\n\
         #\n\
         # An entry below is a REVIEWED difference between the vendored copy and\n\
         # the source. Anything else fails CI, including an edit to a unit listed\n\
         # here: each line pins the sha256 of both sides as reviewed, so a change\n\
         # on either side must come with a regenerated, re-reviewed allowlist.\n\
         # The convergence slices (#16466-#16470) shrink this file to empty.\n\
         #\n\
         # After a deliberate change to the vendored copy, or a pin bump, run\n\
         #\n\
         #   loom-daemon vendored-drift write-allowlist\n\
         #\n\
         # and review the resulting diff line by line. Do not hand-edit entries.\n\
         #\n\
         # Format: <kind> <unit> vendored=<sha256 of the vendored unit> source=<sha256 of the source unit>\n\
         #   modified       unit is in both files and differs   (both hashes)\n\
         #   vendored-only  unit is in the vendored copy only    (vendored)\n\
         #   source-only    unit is in the pinned source only    (source)\n\
         # `<toplevel>` is the code outside every function.\n\
         #\n"
    ));
    out.push_str(&format!("# {}\n", pin.render()));
    if deltas.is_empty() {
        out.push_str("#\n# No deltas: the vendored copy is its pinned source.\n");
        return out;
    }
    for d in deltas {
        let mut line = format!("{} {}", d.kind.key(), d.name);
        if let Some(v) = &d.vendored {
            line.push_str(&format!(" vendored={v}"));
        }
        if let Some(s) = &d.source {
            line.push_str(&format!(" source={s}"));
        }
        out.push_str(&line);
        out.push('\n');
    }
    out
}

// ---------------------------------------------------------------------------
// Findings
// ---------------------------------------------------------------------------

/// Which side of an allowlisted unit changed since it was allowlisted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// The vendored copy.
    Vendored,
    /// The pinned source.
    Source,
}

/// One reason the vendored copy is not within its allowlist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finding {
    /// A differing unit with no allowlist entry.
    Unlisted {
        /// The unlisted difference.
        delta: Delta,
    },
    /// An allowlisted unit whose text changed on one side.
    Changed {
        /// Function name, or [`TOPLEVEL`].
        name: String,
        /// Function or top-level code.
        unit: UnitKind,
        /// Vendored line, when the unit is in the vendored copy.
        line: Option<usize>,
        /// The side that changed.
        side: Side,
        /// The sha256 the allowlist records.
        recorded: String,
        /// The sha256 found now.
        found: String,
    },
    /// A unit whose kind of difference changed (added upstream, deleted
    /// locally, ...).
    KindChanged {
        /// The difference as it is now.
        delta: Delta,
        /// The kind the allowlist records.
        recorded: DeltaKind,
    },
    /// An allowlist entry whose difference no longer exists.
    Stale {
        /// The stale entry.
        entry: Entry,
    },
    /// The allowlist was written against a different pin.
    PinMismatch {
        /// The allowlist's pin.
        allowlist: Pin,
        /// The vendored header's pin.
        header: Pin,
    },
}

impl Finding {
    fn position(&self) -> Option<(&str, UnitKind, Option<usize>)> {
        match self {
            Self::Unlisted { delta } => Some((&delta.name, delta.unit, delta.line)),
            Self::Changed {
                name, unit, line, ..
            } => Some((name, *unit, *line)),
            Self::KindChanged { delta, .. } => Some((&delta.name, delta.unit, delta.line)),
            Self::Stale { .. } | Self::PinMismatch { .. } => None,
        }
    }
}

/// Judge `deltas` against `allowlist`: empty means the vendored copy is
/// within its allowlist against the header's `pin`. Findings come in vendored
/// file order first, then stale entries, then a pin mismatch.
#[must_use]
pub fn evaluate(deltas: &[Delta], allowlist: &Allowlist, pin: &Pin) -> Vec<Finding> {
    let entries: BTreeMap<&str, &Entry> = allowlist
        .entries
        .iter()
        .map(|e| (e.name.as_str(), e))
        .collect();
    let current: BTreeMap<&str, &Delta> = deltas.iter().map(|d| (d.name.as_str(), d)).collect();
    let mut findings = Vec::new();
    for d in deltas {
        match entries.get(d.name.as_str()) {
            None => findings.push(Finding::Unlisted { delta: d.clone() }),
            Some(e) if e.kind != d.kind => findings.push(Finding::KindChanged {
                delta: d.clone(),
                recorded: e.kind,
            }),
            Some(e) => {
                for (side, recorded, found) in [
                    (Side::Vendored, &e.vendored, &d.vendored),
                    (Side::Source, &e.source, &d.source),
                ] {
                    if let (Some(recorded), Some(found)) = (recorded, found) {
                        if recorded != found {
                            findings.push(Finding::Changed {
                                name: d.name.clone(),
                                unit: d.unit,
                                line: d.line,
                                side,
                                recorded: recorded.clone(),
                                found: found.clone(),
                            });
                        }
                    }
                }
            }
        }
    }
    for e in &allowlist.entries {
        if !current.contains_key(e.name.as_str()) {
            findings.push(Finding::Stale { entry: e.clone() });
        }
    }
    if allowlist.pin != *pin {
        findings.push(Finding::PinMismatch {
            allowlist: allowlist.pin.clone(),
            header: pin.clone(),
        });
    }
    findings
}

fn short(hash: &str) -> &str {
    &hash[..hash.len().min(12)]
}

fn describe_position(name: &str, unit: UnitKind, line: Option<usize>, label: &str) -> String {
    let what = match unit {
        UnitKind::Function => format!("function \"{name}\""),
        UnitKind::TopLevel => "the top-level code".to_string(),
    };
    match line {
        Some(l) if l > 0 => format!("{what} ({label}:{l})"),
        _ => format!("{what} (not in {label})"),
    }
}

/// One finding as a `DRIFT:` line.
#[must_use]
pub fn render_finding(f: &Finding, label: &str) -> String {
    match f {
        Finding::Unlisted { delta } => format!(
            "DRIFT: {} {} and is not in the allowlist",
            describe_position(&delta.name, delta.unit, delta.line, label),
            delta.kind.describe()
        ),
        Finding::Changed {
            name,
            unit,
            line,
            side,
            recorded,
            found,
        } => {
            let (where_, hash) = match side {
                Side::Vendored => ("changed since it was allowlisted", "vendored"),
                Side::Source => (
                    "changed in the pinned source since it was allowlisted",
                    "source",
                ),
            };
            format!(
                "DRIFT: {} {where_}: {hash} sha256 {} recorded, {} found",
                describe_position(name, *unit, *line, label),
                short(recorded),
                short(found)
            )
        }
        Finding::KindChanged { delta, recorded } => format!(
            "DRIFT: {} now {}, but is allowlisted as {}",
            describe_position(&delta.name, delta.unit, delta.line, label),
            delta.kind.describe(),
            recorded.key()
        ),
        Finding::Stale { entry } => format!(
            "DRIFT: stale allowlist entry `{} {}`: the vendored copy and the pinned source no longer differ that way",
            entry.kind.key(),
            entry.name
        ),
        Finding::PinMismatch { allowlist, header } => format!(
            "DRIFT: the allowlist was written against {}, but the vendored header pins {}",
            allowlist.describe(),
            header.describe()
        ),
    }
}

/// The one-line verdict. With findings it is the FAIL form and names the
/// first divergence in vendored file order.
#[must_use]
pub fn render_summary(findings: &[Finding], pin: &Pin, stats: &Stats, label: &str) -> String {
    if findings.is_empty() {
        return format!(
            "vendored-drift: OK — {label} is within its allowlist against {}: {} of {} shared functions identical; allowlisted {} modified, {} vendored-only, {} source-only.",
            pin.describe(),
            stats.identical,
            stats.shared,
            stats.modified,
            stats.vendored_only,
            stats.source_only
        );
    }
    let first = findings
        .iter()
        .find_map(|f| {
            f.position()
                .map(|(name, unit, line)| describe_position(name, unit, line, label))
        })
        .unwrap_or_else(|| {
            render_finding(&findings[0], label)
                .trim_start_matches("DRIFT: ")
                .to_string()
        });
    format!(
        "vendored-drift: FAIL — {} divergence(s) from {} in {label}; first: {first}.\n  If these differences are intended, run `loom-daemon vendored-drift write-allowlist` and review its diff line by line; never hand-edit the allowlist.",
        findings.len(),
        pin.describe()
    )
}

// ---------------------------------------------------------------------------
// Entry points
// ---------------------------------------------------------------------------

const PREFIX: &str = "vendored-drift";

/// What to check.
pub struct Target<'a> {
    /// The vendored file.
    pub vendored_path: &'a Path,
    /// How the vendored file is named in messages (a repository-relative path).
    pub vendored_label: &'a str,
    /// The allowlist paired with the vendored file.
    pub allowlist_path: &'a Path,
}

/// Where the pinned source comes from.
pub enum SourceSpec<'a> {
    /// Fetch [`Pin::raw_url`].
    Fetch,
    /// Read this file instead of fetching; its sha256 must still be the pin's.
    File(&'a Path),
}

/// What `check` and `write_allowlist` concluded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Within the allowlist (or, for `write_allowlist`, written).
    Pass {
        /// The one-line verdict.
        summary: String,
    },
    /// At least one finding.
    Drift {
        /// One `DRIFT:` line per finding.
        lines: Vec<String>,
        /// The verdict.
        summary: String,
    },
    /// The check did not run to a verdict.
    CouldNotRun {
        /// Why.
        reason: String,
    },
}

impl Outcome {
    /// [`super::EXIT_OK`], [`super::EXIT_DRIFT`] or [`super::EXIT_COULD_NOT_RUN`].
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Pass { .. } => super::EXIT_OK,
            Self::Drift { .. } => super::EXIT_DRIFT,
            Self::CouldNotRun { .. } => super::EXIT_COULD_NOT_RUN,
        }
    }

    /// What to print on stdout: the verdict when the copy is within its
    /// allowlist, nothing otherwise.
    #[must_use]
    pub fn stdout(&self) -> String {
        match self {
            Self::Pass { summary } => format!("{summary}\n"),
            Self::Drift { .. } | Self::CouldNotRun { .. } => String::new(),
        }
    }

    /// What to print on stderr: every `DRIFT:` line and the verdict, or the
    /// reason the check could not run.
    #[must_use]
    pub fn stderr(&self) -> String {
        match self {
            Self::Pass { .. } => String::new(),
            Self::Drift { lines, summary } => {
                let mut out = String::new();
                for line in lines {
                    out.push_str(line);
                    out.push('\n');
                }
                out.push_str(summary);
                out.push('\n');
                out
            }
            Self::CouldNotRun { reason } => format!("{reason}\n"),
        }
    }
}

struct Loaded {
    pin: Pin,
    deltas: Vec<Delta>,
    stats: Stats,
}

fn normalize(text: String) -> String {
    if text.contains("\r\n") {
        text.replace("\r\n", "\n")
    } else {
        text
    }
}

fn read_text(path: &Path) -> Result<String> {
    let raw =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(normalize(raw))
}

fn could_not_run(reason: anyhow::Error) -> Outcome {
    Outcome::CouldNotRun {
        reason: format!("{PREFIX}: could not run: {reason:#}"),
    }
}

/// Steps 1-3 of the contract: read the vendored file and its pin, obtain the
/// pinned source, verify its sha256, split both files and compare them.
fn load(
    target: &Target<'_>,
    source: SourceSpec<'_>,
    fetch: &mut dyn FnMut(&Pin) -> Result<Vec<u8>>,
) -> Result<Loaded> {
    let vendored = read_text(target.vendored_path)?;
    let pin =
        Pin::parse(&vendored).map_err(|e| anyhow!("{}: {e}", target.vendored_path.display()))?;
    let (bytes, origin) = match source {
        SourceSpec::File(path) => (
            std::fs::read(path)
                .with_context(|| format!("reading the pinned source {}", path.display()))?,
            format!("{} (given as the pinned source)", path.display()),
        ),
        SourceSpec::Fetch => (fetch(&pin)?, pin.raw_url()),
    };
    let found = sha256_hex(&bytes);
    if found != pin.sha256 {
        bail!(
            "PIN-SHA256-MISMATCH: {origin} has sha256 {found}; the pin records {}",
            pin.sha256
        );
    }
    let source_text =
        String::from_utf8(bytes).map_err(|_| anyhow!("the pinned source {origin} is not UTF-8"))?;
    let vendored_units =
        parse_units(&vendored).map_err(|e| anyhow!("{}: {e}", target.vendored_label))?;
    let source_units = parse_units(&normalize(source_text))
        .map_err(|e| anyhow!("the pinned source {origin}: {e}"))?;
    let deltas = compare(&vendored_units, &source_units);
    let stats = Stats::of(&vendored_units, &source_units, &deltas);
    Ok(Loaded { pin, deltas, stats })
}

/// Run the drift check. Every way of not getting a verdict — unreadable
/// files, a malformed pin or allowlist, an unreachable pin, a sha256 mismatch,
/// a file the scanner cannot close — is [`Outcome::CouldNotRun`], never a pass.
pub fn check(
    target: &Target<'_>,
    source: SourceSpec<'_>,
    fetch: &mut dyn FnMut(&Pin) -> Result<Vec<u8>>,
) -> Outcome {
    let loaded = match load(target, source, fetch) {
        Ok(loaded) => loaded,
        Err(reason) => return could_not_run(reason),
    };
    let allowlist = match read_text(target.allowlist_path).and_then(|text| Allowlist::parse(&text))
    {
        Ok(allowlist) => allowlist,
        Err(reason) => {
            return could_not_run(
                reason.context(format!("allowlist {}", target.allowlist_path.display())),
            )
        }
    };
    let findings = evaluate(&loaded.deltas, &allowlist, &loaded.pin);
    let summary = render_summary(&findings, &loaded.pin, &loaded.stats, target.vendored_label);
    if findings.is_empty() {
        return Outcome::Pass { summary };
    }
    Outcome::Drift {
        lines: findings
            .iter()
            .map(|f| render_finding(f, target.vendored_label))
            .collect(),
        summary,
    }
}

/// Rewrite the allowlist from the deltas as they are now. Needs the pinned
/// source exactly as `check` does, and writes nothing when it cannot be had.
pub fn write_allowlist(
    target: &Target<'_>,
    source: SourceSpec<'_>,
    fetch: &mut dyn FnMut(&Pin) -> Result<Vec<u8>>,
) -> Outcome {
    let loaded = match load(target, source, fetch) {
        Ok(loaded) => loaded,
        Err(reason) => return could_not_run(reason),
    };
    let text = render_allowlist(&loaded.pin, &loaded.deltas, target.vendored_label);
    if let Err(reason) = std::fs::write(target.allowlist_path, &text) {
        return could_not_run(
            anyhow::Error::new(reason)
                .context(format!("writing allowlist {}", target.allowlist_path.display())),
        );
    }
    let count = if loaded.deltas.is_empty() {
        "no entries (the vendored copy is its pinned source)".to_string()
    } else {
        format!(
            "{} entries: {} modified, {} vendored-only, {} source-only",
            loaded.deltas.len(),
            loaded.stats.modified,
            loaded.stats.vendored_only,
            loaded.stats.source_only
        )
    };
    Outcome::Pass {
        summary: format!(
            "{PREFIX}: wrote {} — {count} against {}.",
            target.allowlist_path.display(),
            loaded.pin.describe()
        ),
    }
}
