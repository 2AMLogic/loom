//! `loom-daemon vendored-drift` — the drift check between a vendored file and
//! its pinned upstream source (issue #16457, a slice of #16454).
//!
//! # The question this answers
//!
//! `defaults/hooks/guard-destructive-generic.sh` is a vendored copy of the
//! Repo Skills guard (`2AMLogic/repo`, `hooks/repo/guard-destructive.sh`). The
//! two copies were edited apart for months and nothing failed: the split was
//! found only when a Builder measured it by hand (#16442, more than 17,000 raw
//! differing lines). This module turns that hand measurement into a CI gate,
//! so drift is seen the commit it starts.
//!
//! # The pin
//!
//! The ownership decision (#16455) is that Repo Skills owns the guard and
//! Loom vendors a pinned copy by tag + full commit SHA + sha256. The vendored
//! file records that pin in its leading comment block as one machine-readable
//! line:
//!
//! ```text
//! # loom-vendor-pin repo=2AMLogic/repo tag=v0.27.3 commit=<40 hex> path=hooks/repo/guard-destructive.sh sha256=<64 hex>
//! ```
//!
//! # What `check` does
//!
//! 1. Reads the pin. No pin, a malformed pin, or a pin outside the leading
//!    comment block is a failure, never a skip.
//! 2. Fetches the source at exactly the pinned commit and refuses it unless
//!    its sha256 is the pinned digest, so a moved tag, a rewritten file or a
//!    tampered transport cannot pass.
//! 3. Splits both files into units with a quote-, comment- and heredoc-aware
//!    scanner: every file-scope shell function (by name), plus one
//!    `<toplevel>` unit for the code outside functions (comment-only and blank
//!    lines dropped). A function the vendored copy lacks is a `source-only`
//!    unit, so an upstream addition is drift too.
//! 4. Compares unit text byte for byte. A unit that differs is allowed only
//!    when the allowlist beside the file names it under the same kind **and**
//!    records the sha256 of each side's current text. The allowlist is
//!    therefore a reviewed snapshot of today's delta: a hand edit to an
//!    allowlisted function, a new local function, a deletion, or a change on
//!    the pinned source's side all fail until the allowlist is regenerated and
//!    reviewed. An entry whose difference has gone is stale and fails as well,
//!    which is what carries the convergence slices (#16466-#16470) to an empty
//!    allowlist.
//!
//! # Why a subcommand rather than more shell
//!
//! `.loom/docs/shell-language-policy.md`: new executable logic is a
//! `loom-daemon` subcommand, not a new `.sh` — the same move
//! [`crate::guard_wiring`] made for #9108.
//!
//! # Exit codes
//!
//! `0` clean; `1` drift beyond the allowlist (or a stale or mis-pinned
//! allowlist); `2` the check could not run — vendored file or allowlist
//! unreadable or unparsable, pin malformed, pinned source unreachable, or
//! sha256 mismatch. A check that cannot run never looks like a pass
//! (ci-principles rule 6).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Result};
use sha2::{Digest, Sha256};

mod allowlist;
mod fetch;
pub use allowlist::{
    check, evaluate, render_allowlist, render_finding, render_summary, write_allowlist, Allowlist,
    Entry, Finding, Outcome, Side, SourceSpec, Target,
};
pub use fetch::fetch_pinned;

/// The vendored file [`Target`] defaults to, relative to the repository root.
pub const DEFAULT_VENDORED_PATH: &str = "defaults/hooks/guard-destructive-generic.sh";
/// The allowlist's file extension: the vendored file's name plus
/// `.allowlist`.
pub const ALLOWLIST_SUFFIX: &str = "allowlist";
/// The marker that opens the pin line in the vendored file's header.
pub const PIN_MARKER: &str = "loom-vendor-pin";
/// Name of the unit holding the code outside every function.
pub const TOPLEVEL: &str = "<toplevel>";

/// Exit code: the vendored copy is within its allowlist.
pub const EXIT_OK: i32 = 0;
/// Exit code: at least one divergence from the pinned source, or a stale or
/// mis-pinned allowlist.
pub const EXIT_DRIFT: i32 = 1;
/// Exit code: the check could not run (fail closed).
pub const EXIT_COULD_NOT_RUN: i32 = 2;

// ---------------------------------------------------------------------------
// Pin
// ---------------------------------------------------------------------------

/// Where the vendored copy was taken from, as recorded in its header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pin {
    /// `owner/repo` of the owning repository.
    pub repo: String,
    /// Release tag, for humans. The commit is what gets fetched.
    pub tag: String,
    /// Full 40-hex commit SHA.
    pub commit: String,
    /// Repository-relative path of the source file.
    pub path: String,
    /// sha256 of the source file's bytes at that commit.
    pub sha256: String,
}

impl Pin {
    /// Read the pin out of a file's leading comment block: the `#` and blank
    /// lines before the first line of code. A marker anywhere else does not
    /// count, so a quoted or fenced mention in prose cannot pose as the pin.
    pub fn parse(text: &str) -> Result<Pin> {
        let mut pin: Option<Pin> = None;
        for line in text.lines() {
            let trimmed = line.trim_start();
            if trimmed.is_empty() {
                continue;
            }
            let Some(body) = trimmed.strip_prefix('#') else {
                break;
            };
            let Some(fields) = body.trim_start().strip_prefix(PIN_MARKER) else {
                continue;
            };
            if pin.is_some() {
                bail!("more than one `{PIN_MARKER}` line in the header");
            }
            pin = Some(parse_pin_fields(fields)?);
        }
        pin.ok_or_else(|| anyhow!("no `{PIN_MARKER}` line in the leading comment block"))
    }

    /// The marker line as written into the vendored header and the allowlist.
    pub fn render(&self) -> String {
        format!(
            "{PIN_MARKER} repo={} tag={} commit={} path={} sha256={}",
            self.repo, self.tag, self.commit, self.path, self.sha256
        )
    }

    /// The immutable raw URL of the pinned source: content-addressed by the
    /// full commit, so a moved tag cannot change what is fetched.
    pub fn raw_url(&self) -> String {
        format!("https://raw.githubusercontent.com/{}/{}/{}", self.repo, self.commit, self.path)
    }

    /// `owner/repo@commit (tag)`.
    pub fn describe(&self) -> String {
        format!("{}@{} ({})", self.repo, self.commit, self.tag)
    }
}

fn parse_pin_fields(fields: &str) -> Result<Pin> {
    let (mut repo, mut tag, mut commit, mut path, mut sha256) = (None, None, None, None, None);
    for field in fields.split_whitespace() {
        let (key, value) = field
            .split_once('=')
            .ok_or_else(|| anyhow!("`{PIN_MARKER}` field `{field}` is not `key=value`"))?;
        let slot = match key {
            "repo" => &mut repo,
            "tag" => &mut tag,
            "commit" => &mut commit,
            "path" => &mut path,
            "sha256" => &mut sha256,
            other => bail!("`{PIN_MARKER}` has an unknown field `{other}`"),
        };
        if slot.is_some() {
            bail!("`{PIN_MARKER}` repeats the field `{key}`");
        }
        if value.is_empty() {
            bail!("`{PIN_MARKER}` field `{key}` is empty");
        }
        *slot = Some(value.to_string());
    }
    let repo = repo.ok_or_else(|| anyhow!("`{PIN_MARKER}` lacks `repo=`"))?;
    let tag = tag.ok_or_else(|| anyhow!("`{PIN_MARKER}` lacks `tag=`"))?;
    let commit = commit.ok_or_else(|| anyhow!("`{PIN_MARKER}` lacks `commit=`"))?;
    let path = path.ok_or_else(|| anyhow!("`{PIN_MARKER}` lacks `path=`"))?;
    let sha256 = sha256.ok_or_else(|| anyhow!("`{PIN_MARKER}` lacks `sha256=`"))?;

    let segment_ok = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    };
    let mut segments = repo.split('/');
    let owner = segments.next().unwrap_or_default();
    let name = segments.next().unwrap_or_default();
    if segments.next().is_some() || !segment_ok(owner) || !segment_ok(name) {
        bail!("`{PIN_MARKER}` repo `{repo}` is not `owner/repo`");
    }
    if !is_lower_hex(&commit, 40) {
        bail!("`{PIN_MARKER}` commit `{commit}` is not a full 40-hex commit SHA");
    }
    if !is_lower_hex(&sha256, 64) {
        bail!("`{PIN_MARKER}` sha256 `{sha256}` is not 64 hex digits");
    }
    let path_ok = !path.starts_with('/')
        && !path.ends_with('/')
        && path
            .split('/')
            .all(|s| !s.is_empty() && s != ".." && s != ".")
        && !path
            .bytes()
            .any(|b| b.is_ascii_whitespace() || matches!(b, b'?' | b'#'));
    if !path_ok {
        bail!("`{PIN_MARKER}` path `{path}` is not a repository-relative file path");
    }
    Ok(Pin {
        repo,
        tag,
        commit,
        path,
        sha256,
    })
}

fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Lowercase hex sha256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// The allowlist path that pairs with `vendored`: its name plus
/// [`ALLOWLIST_SUFFIX`].
#[must_use]
pub fn allowlist_path_for(vendored: &Path) -> PathBuf {
    let mut path = vendored.to_path_buf();
    let ext = vendored.extension().map_or_else(
        || ALLOWLIST_SUFFIX.to_string(),
        |e| format!("{}.{}", e.to_string_lossy(), ALLOWLIST_SUFFIX),
    );
    path.set_extension(ext);
    path
}

// ---------------------------------------------------------------------------
// Splitting a shell file into units
// ---------------------------------------------------------------------------

/// What a [`Unit`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum UnitKind {
    /// A file-scope shell function, keyed by name.
    Function,
    /// The code outside every function, as one unit named [`TOPLEVEL`].
    TopLevel,
}

impl UnitKind {
    /// How the unit is named in messages.
    pub fn label(self) -> &'static str {
        match self {
            Self::Function => "function",
            Self::TopLevel => "top-level code",
        }
    }
}

/// One comparable piece of a shell file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    /// Function or top-level code.
    pub kind: UnitKind,
    /// Function name, or [`TOPLEVEL`].
    pub name: String,
    /// 1-based line of the unit's first line (0 for empty top-level code).
    pub line: usize,
    /// The unit's text, compared byte for byte.
    pub text: String,
}

/// Split `text` (a bash file, LF line endings) into its units, in file order:
/// every function defined at file scope — directly, inside a brace group, or
/// inside a compound command such as a top-level `if` — plus one
/// `<toplevel>` unit holding the remaining code with comment-only and blank
/// lines dropped. A function defined inside another function is part of that
/// function's text, not a unit.
///
/// Fails on anything the scanner cannot close (an unterminated function,
/// quote or heredoc, unbalanced braces) and on a duplicate function name:
/// the comparison must never run on a file the scanner misread.
pub fn parse_units(text: &str) -> Result<Vec<Unit>> {
    let mut lexer = Lexer::new(text);
    lexer.run()?;
    lexer.finish()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Ctx {
    /// Shell code. `paren` is the depth of `(`/`)` groups opened in this
    /// context; `cases` holds the `paren` depth at which each enclosing `case`
    /// began, so a pattern's `)` is not taken for a group's close; `subshell`
    /// is set for a `$( … )` body, whose closing `)` pops the context.
    Shell {
        paren: u32,
        cases: Vec<u32>,
        subshell: bool,
    },
    DoubleQuote,
    SingleQuote,
    /// `$'…'`.
    AnsiC,
    Backtick,
    /// `$(( … ))` or a `(( … ))` command; the value is the outstanding depth.
    Arith(u32),
    /// A heredoc body: delimiter, and whether `<<-` strips leading tabs.
    Heredoc {
        delim: Vec<u8>,
        dash: bool,
    },
}

impl Ctx {
    fn name(&self) -> &'static str {
        match self {
            Self::Shell { .. } => "subshell",
            Self::DoubleQuote => "double quote",
            Self::SingleQuote => "single quote",
            Self::AnsiC => "$' quote",
            Self::Backtick => "backtick",
            Self::Arith(_) => "arithmetic expansion",
            Self::Heredoc { .. } => "heredoc",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layer {
    Heredoc,
    Shell,
    DoubleQuote,
    SingleQuote,
    AnsiC,
    Backtick,
    Arith,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FnBody {
    Brace,
    Paren,
}

struct ActiveFn {
    name: String,
    start: usize,
    body: FnBody,
    base_brace: i64,
}

struct Lexer<'a> {
    text: &'a str,
    b: &'a [u8],
    stack: Vec<Ctx>,
    pending_heredocs: VecDeque<(Vec<u8>, bool)>,
    brace: i64,
    active: Option<ActiveFn>,
    functions: Vec<Unit>,
    top_ranges: Vec<(usize, usize)>,
    top_start: usize,
    comments: Vec<(usize, usize)>,
}

fn is_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

impl<'a> Lexer<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            b: text.as_bytes(),
            stack: vec![Ctx::Shell {
                paren: 0,
                cases: Vec::new(),
                subshell: false,
            }],
            pending_heredocs: VecDeque::new(),
            brace: 0,
            active: None,
            functions: Vec::new(),
            top_ranges: Vec::new(),
            top_start: 0,
            comments: Vec::new(),
        }
    }

    fn line_of(&self, pos: usize) -> usize {
        self.text[..pos].matches('\n').count() + 1
    }

    fn line_end(&self, pos: usize) -> usize {
        self.text[pos..]
            .find('\n')
            .map_or(self.b.len(), |offset| pos + offset)
    }

    fn run(&mut self) -> Result<()> {
        let n = self.b.len();
        let mut i = 0;
        while i < n {
            let layer = match self.stack.last() {
                Some(Ctx::Heredoc { .. }) => Layer::Heredoc,
                Some(Ctx::Shell { .. }) => Layer::Shell,
                Some(Ctx::DoubleQuote) => Layer::DoubleQuote,
                Some(Ctx::SingleQuote) => Layer::SingleQuote,
                Some(Ctx::AnsiC) => Layer::AnsiC,
                Some(Ctx::Backtick) => Layer::Backtick,
                Some(Ctx::Arith(_)) => Layer::Arith,
                None => bail!("scanner context stack underflow"),
            };
            i = match layer {
                Layer::Heredoc => self.heredoc_line(i),
                Layer::Shell => self.shell(i),
                Layer::DoubleQuote => self.double_quote(i),
                Layer::SingleQuote => self.single_quote(i),
                Layer::AnsiC => self.escaped_quote(i, b'\''),
                Layer::Backtick => self.escaped_quote(i, b'`'),
                Layer::Arith => self.arith(i),
            };
        }
        if let Some(f) = &self.active {
            let body = if f.body == FnBody::Brace {
                "brace"
            } else {
                "paren"
            };
            bail!(
                "unterminated function `{}` at line {}: its {body} body never closes",
                f.name,
                self.line_of(f.start)
            );
        }
        if self.brace != 0 {
            bail!("unbalanced braces: depth {} at end of file", self.brace);
        }
        if let Some(open) = self.stack.get(1..).and_then(<[Ctx]>::last) {
            bail!("unterminated {} at end of file", open.name());
        }
        if let Some((delim, _)) = self.pending_heredocs.front() {
            bail!(
                "heredoc `{}` declared on the last line with no body after it",
                String::from_utf8_lossy(delim)
            );
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<Unit>> {
        let n = self.b.len();
        self.top_ranges.push((self.top_start, n));
        let mut units = std::mem::take(&mut self.functions);
        let mut seen = BTreeSet::new();
        for u in &units {
            if !seen.insert(u.name.as_str()) {
                bail!("function `{}` is defined twice at file scope (line {})", u.name, u.line);
            }
        }

        let mut lines: Vec<String> = Vec::new();
        let mut first_line = 0;
        for &(start, end) in &self.top_ranges {
            let base = self.line_of(start);
            let mut offset = 0;
            for (idx, line) in self.text[start..end].split('\n').enumerate() {
                let line_start = start + offset;
                offset += line.len() + 1;
                let mut kept = line.as_bytes().to_vec();
                for &(cs, ce) in &self.comments {
                    let a = cs.max(line_start);
                    let z = ce.min(line_start + line.len());
                    if a < z {
                        kept[a - line_start..z - line_start].fill(b' ');
                    }
                }
                let kept = String::from_utf8_lossy(&kept);
                let kept = kept.trim_end();
                if kept.is_empty() {
                    continue;
                }
                if first_line == 0 {
                    first_line = base + idx;
                }
                lines.push(kept.to_string());
            }
        }
        units.push(Unit {
            kind: UnitKind::TopLevel,
            name: TOPLEVEL.to_string(),
            line: first_line,
            text: lines.join("\n"),
        });
        units.sort_by_key(|u| u.line);
        Ok(units)
    }

    fn heredoc_line(&mut self, i: usize) -> usize {
        let eol = self.line_end(i);
        let ended = match self.stack.last() {
            Some(Ctx::Heredoc { delim, dash }) => {
                let mut line = &self.b[i..eol];
                if *dash {
                    while let Some((&first, rest)) = line.split_first() {
                        if first == b'\t' {
                            line = rest;
                        } else {
                            break;
                        }
                    }
                }
                line == delim.as_slice()
            }
            _ => false,
        };
        if ended {
            self.stack.pop();
            return eol;
        }
        if eol < self.b.len() {
            eol + 1
        } else {
            eol
        }
    }

    fn shell(&mut self, i: usize) -> usize {
        let n = self.b.len();
        let c = self.b[i];
        match c {
            b'\'' => {
                self.stack.push(Ctx::SingleQuote);
                i + 1
            }
            b'"' => {
                self.stack.push(Ctx::DoubleQuote);
                i + 1
            }
            b'`' => {
                self.stack.push(Ctx::Backtick);
                i + 1
            }
            b'\\' if i + 1 < n => i + 2,
            b'$' if self.b[i..].starts_with(b"$((") => {
                self.stack.push(Ctx::Arith(1));
                i + 3
            }
            b'$' if self.b[i..].starts_with(b"$(") => {
                self.stack.push(Ctx::Shell {
                    paren: 1,
                    cases: Vec::new(),
                    subshell: true,
                });
                i + 2
            }
            b'$' if self.b[i..].starts_with(b"$'") => {
                self.stack.push(Ctx::AnsiC);
                i + 2
            }
            b'#' if self.comment_starts(i) => {
                let eol = self.line_end(i);
                self.comments.push((i, eol));
                eol
            }
            b'<' => self.heredoc_or_plain(i),
            b'\n' => {
                if let Some((delim, dash)) = self.pending_heredocs.pop_front() {
                    self.stack.push(Ctx::Heredoc { delim, dash });
                }
                i + 1
            }
            b'{' => {
                self.brace += 1;
                i + 1
            }
            b'}' => self.close_brace(i),
            b'(' if self.b[i..].starts_with(b"((") && self.at_command_start(i) => {
                self.stack.push(Ctx::Arith(1));
                i + 2
            }
            b'(' => {
                self.bump_paren(1);
                i + 1
            }
            b')' => self.close_paren(i),
            c if is_ident(c) && (i == 0 || !is_ident(self.b[i - 1])) => self.word(i),
            _ => i + 1,
        }
    }

    fn double_quote(&mut self, i: usize) -> usize {
        let n = self.b.len();
        let c = self.b[i];
        match c {
            b'\\' if i + 1 < n => i + 2,
            b'"' => {
                self.stack.pop();
                i + 1
            }
            b'`' => {
                self.stack.push(Ctx::Backtick);
                i + 1
            }
            b'$' if self.b[i..].starts_with(b"$((") => {
                self.stack.push(Ctx::Arith(1));
                i + 3
            }
            b'$' if self.b[i..].starts_with(b"$(") => {
                self.stack.push(Ctx::Shell {
                    paren: 1,
                    cases: Vec::new(),
                    subshell: true,
                });
                i + 2
            }
            _ => i + 1,
        }
    }

    fn single_quote(&mut self, i: usize) -> usize {
        if self.b[i] == b'\'' {
            self.stack.pop();
        }
        i + 1
    }

    /// `$'…'` and `` `…` ``: a backslash escapes the next byte.
    fn escaped_quote(&mut self, i: usize, close: u8) -> usize {
        let n = self.b.len();
        if self.b[i] == b'\\' && i + 1 < n {
            return i + 2;
        }
        if self.b[i] == close {
            self.stack.pop();
        }
        i + 1
    }

    fn arith(&mut self, i: usize) -> usize {
        let depth = match self.stack.last() {
            Some(Ctx::Arith(d)) => Some(*d),
            _ => None,
        };
        if let Some(d) = depth {
            let last = self.stack.len() - 1;
            match self.b[i] {
                b'(' => self.stack[last] = Ctx::Arith(d + 1),
                b')' if d == 0 => {
                    self.stack.pop();
                }
                b')' => self.stack[last] = Ctx::Arith(d - 1),
                _ => {}
            }
        }
        i + 1
    }

    fn bump_paren(&mut self, delta: i64) {
        if let Some(Ctx::Shell { paren, .. }) = self.stack.last_mut() {
            let next = i64::from(*paren) + delta;
            *paren = if next < 0 {
                0
            } else {
                u32::try_from(next).unwrap_or(u32::MAX)
            };
        }
    }

    /// `}` closes the active brace-bodied function when the brace depth is
    /// back to what it was at the `name() {`.
    fn close_brace(&mut self, i: usize) -> usize {
        self.brace -= 1;
        let ends = match &self.active {
            Some(f) if f.body == FnBody::Brace => self.brace <= f.base_brace,
            _ => false,
        };
        if !ends {
            return i + 1;
        }
        let f = self.active.take().expect("checked `ends` above");
        let end = self.line_end(i);
        self.finish_function(f, end);
        end
    }

    /// `)` ends a `case` pattern, closes a `$( … )`, or closes the active
    /// paren-bodied function — in that order.
    fn close_paren(&mut self, i: usize) -> usize {
        let (pattern_end, paren, subshell) = match self.stack.last() {
            Some(Ctx::Shell {
                paren,
                cases,
                subshell,
            }) => (cases.last() == Some(paren), *paren, *subshell),
            _ => (false, 0, false),
        };
        if pattern_end {
            return i + 1;
        }
        self.bump_paren(-1);
        let after = paren.saturating_sub(1);
        let closes_subshell = after == 0 && subshell;
        let ends_fn =
            !subshell && after == 0 && matches!(&self.active, Some(f) if f.body == FnBody::Paren);
        if closes_subshell {
            self.stack.pop();
            return i + 1;
        }
        if ends_fn {
            let f = self.active.take().expect("checked `ends_fn` above");
            let end = self.line_end(i);
            self.finish_function(f, end);
            return end;
        }
        i + 1
    }

    fn finish_function(&mut self, f: ActiveFn, end: usize) {
        self.functions.push(Unit {
            kind: UnitKind::Function,
            name: f.name,
            line: self.line_of(f.start),
            text: self.text[f.start..end].to_string(),
        });
        self.top_start = end;
    }

    /// Whether `#` at `i` opens a comment: it must start a word. `${#x}` is
    /// the one `{`-preceded `#` that is not a comment.
    fn comment_starts(&self, i: usize) -> bool {
        if i == 0 {
            return true;
        }
        let prev = self.b[i - 1];
        if matches!(prev, b' ' | b'\t' | b'\r' | b'\n' | b';' | b'|' | b'&' | b'(' | b'}') {
            return true;
        }
        prev == b'{' && (i < 2 || self.b[i - 2] != b'$')
    }

    /// Whether the word at `pos` starts a command: it follows a newline, a
    /// list separator, a group opener or a clause keyword.
    fn at_command_start(&self, pos: usize) -> bool {
        let b = self.b;
        let mut p = pos;
        while p > 0 && matches!(b[p - 1], b' ' | b'\t' | b'\r') {
            p -= 1;
        }
        if p == 0 {
            return true;
        }
        let prev = b[p - 1];
        if matches!(prev, b'\n' | b';' | b'&' | b'|' | b'(' | b')' | b'{' | b'!') {
            return true;
        }
        if is_ident(prev) {
            let mut q = p;
            while q > 0 && is_ident(b[q - 1]) {
                q -= 1;
            }
            return matches!(
                &self.text[q..p],
                "then" | "do" | "else" | "elif" | "while" | "until" | "if" | "time"
            );
        }
        false
    }

    /// A `<<` opener queues its heredoc; the body starts after the current
    /// line. `<<<` and a `<<` that is not followed by a delimiter are plain.
    fn heredoc_or_plain(&mut self, i: usize) -> usize {
        let b = self.b;
        let n = b.len();
        if !b[i..].starts_with(b"<<") || b[i..].starts_with(b"<<<") || (i > 0 && b[i - 1] == b'<') {
            return i + 1;
        }
        let mut j = i + 2;
        let mut dash = false;
        if j < n && b[j] == b'-' {
            dash = true;
            j += 1;
        }
        while j < n && matches!(b[j], b' ' | b'\t') {
            j += 1;
        }
        if j >= n || !(is_ident(b[j]) || matches!(b[j], b'\'' | b'"' | b'\\')) {
            return i + 1;
        }
        let mut close = 0;
        match b[j] {
            q @ (b'\'' | b'"') => {
                close = q;
                j += 1;
            }
            b'\\' => j += 1,
            _ => {}
        }
        let start = j;
        while j < n && is_ident(b[j]) {
            j += 1;
        }
        let delim = b[start..j].to_vec();
        if delim.is_empty() {
            return i + 1;
        }
        if close != 0 {
            if j < n && b[j] == close {
                j += 1;
            } else {
                return i + 1;
            }
        }
        self.pending_heredocs.push_back((delim, dash));
        j
    }

    fn word(&mut self, s: usize) -> usize {
        let n = self.b.len();
        let mut e = s;
        while e < n && is_ident(self.b[e]) {
            e += 1;
        }
        if !self.at_command_start(s) {
            return e;
        }
        let word = &self.text[s..e];
        match word {
            "case" => {
                let paren = match self.stack.last() {
                    Some(Ctx::Shell { paren, .. }) => Some(*paren),
                    _ => None,
                };
                if let Some(p) = paren {
                    if let Some(Ctx::Shell { cases, .. }) = self.stack.last_mut() {
                        cases.push(p);
                    }
                }
            }
            "esac" => {
                if let Some(Ctx::Shell { cases, .. }) = self.stack.last_mut() {
                    cases.pop();
                }
            }
            _ => return self.maybe_function(s, e, word == "function"),
        }
        e
    }

    /// `name() {`, `name() (` or `function name {` at file scope starts a
    /// unit. Returns the index after the body opener, or `e` when the word is
    /// not a function definition.
    fn maybe_function(&mut self, s: usize, e: usize, keyword: bool) -> usize {
        let n = self.b.len();
        let at_file_scope = self.active.is_none()
            && matches!(
                self.stack.last(),
                Some(Ctx::Shell {
                    paren: 0,
                    subshell: false,
                    ..
                })
            );
        if !at_file_scope {
            return e;
        }
        let skip_space = |mut j: usize| {
            while j < n && is_space(self.b[j]) {
                j += 1;
            }
            j
        };
        let (name, after_name) = if keyword {
            let ns = skip_space(e);
            if ns >= n || !is_ident(self.b[ns]) {
                return e;
            }
            let mut j = ns;
            while j < n && is_ident(self.b[j]) {
                j += 1;
            }
            (&self.text[ns..j], j)
        } else {
            (&self.text[s..e], e)
        };
        let mut j = skip_space(after_name);
        if self.b.get(j) == Some(&b'(') {
            j = skip_space(j + 1);
            if self.b.get(j) != Some(&b')') {
                return e;
            }
            j = skip_space(j + 1);
        } else if !keyword {
            return e;
        }
        let Some(&opener) = self.b.get(j) else {
            return e;
        };
        if !matches!(opener, b'{' | b'(') {
            return e;
        }
        let body = if opener == b'{' {
            FnBody::Brace
        } else {
            FnBody::Paren
        };
        self.top_ranges.push((self.top_start, s));
        self.active = Some(ActiveFn {
            name: name.to_string(),
            start: s,
            body,
            base_brace: self.brace,
        });
        match body {
            FnBody::Brace => self.brace += 1,
            FnBody::Paren => self.bump_paren(1),
        }
        j + 1
    }
}

// ---------------------------------------------------------------------------
// Comparing two files
// ---------------------------------------------------------------------------

/// How one unit differs between the vendored copy and the pinned source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DeltaKind {
    /// Present in both, text differs.
    Modified,
    /// Present only in the vendored copy.
    VendoredOnly,
    /// Present only in the pinned source.
    SourceOnly,
}

impl DeltaKind {
    /// The allowlist's spelling of this kind.
    pub fn key(self) -> &'static str {
        match self {
            Self::Modified => "modified",
            Self::VendoredOnly => "vendored-only",
            Self::SourceOnly => "source-only",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "modified" => Some(Self::Modified),
            "vendored-only" => Some(Self::VendoredOnly),
            "source-only" => Some(Self::SourceOnly),
            _ => None,
        }
    }

    /// How the difference is described in messages.
    pub fn describe(self) -> &'static str {
        match self {
            Self::Modified => "is modified",
            Self::VendoredOnly => "exists only in the vendored copy",
            Self::SourceOnly => "exists only in the pinned source",
        }
    }
}

/// One unit that differs, with the sha256 of each side's current text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delta {
    /// How it differs.
    pub kind: DeltaKind,
    /// Function name, or [`TOPLEVEL`].
    pub name: String,
    /// Function or top-level code.
    pub unit: UnitKind,
    /// 1-based line in the vendored copy, when the unit is there.
    pub line: Option<usize>,
    /// sha256 of the vendored text, when the unit is there.
    pub vendored: Option<String>,
    /// sha256 of the source text, when the unit is there.
    pub source: Option<String>,
}

fn index_units(units: &[Unit]) -> BTreeMap<&str, &Unit> {
    units.iter().map(|u| (u.name.as_str(), u)).collect()
}

fn function_names(units: &[Unit]) -> BTreeSet<&str> {
    units
        .iter()
        .filter(|u| u.kind == UnitKind::Function)
        .map(|u| u.name.as_str())
        .collect()
}

/// The units of two files that differ, ordered by vendored line (a
/// `source-only` unit has none and sorts last), then by name.
#[must_use]
pub fn compare(vendored: &[Unit], source: &[Unit]) -> Vec<Delta> {
    let v = index_units(vendored);
    let s = index_units(source);
    let names: BTreeSet<&str> = v.keys().copied().chain(s.keys().copied()).collect();
    let mut deltas = Vec::new();
    for name in names {
        match (v.get(name), s.get(name)) {
            (Some(vu), Some(su)) if vu.text == su.text => {}
            (Some(vu), Some(su)) => deltas.push(Delta {
                kind: DeltaKind::Modified,
                name: name.to_string(),
                unit: vu.kind,
                line: Some(vu.line),
                vendored: Some(sha256_hex(vu.text.as_bytes())),
                source: Some(sha256_hex(su.text.as_bytes())),
            }),
            (Some(vu), None) => deltas.push(Delta {
                kind: DeltaKind::VendoredOnly,
                name: name.to_string(),
                unit: vu.kind,
                line: Some(vu.line),
                vendored: Some(sha256_hex(vu.text.as_bytes())),
                source: None,
            }),
            (None, Some(su)) => deltas.push(Delta {
                kind: DeltaKind::SourceOnly,
                name: name.to_string(),
                unit: su.kind,
                line: None,
                vendored: None,
                source: Some(sha256_hex(su.text.as_bytes())),
            }),
            (None, None) => {}
        }
    }
    deltas.sort_by(|a, b| {
        a.line
            .unwrap_or(usize::MAX)
            .cmp(&b.line.unwrap_or(usize::MAX))
            .then_with(|| a.name.cmp(&b.name))
    });
    deltas
}

/// How much of the vendored copy is the pinned source, function by function.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stats {
    /// Functions present in both files.
    pub shared: usize,
    /// Shared functions whose text is identical.
    pub identical: usize,
    /// Units [`DeltaKind::Modified`].
    pub modified: usize,
    /// Units [`DeltaKind::VendoredOnly`].
    pub vendored_only: usize,
    /// Units [`DeltaKind::SourceOnly`].
    pub source_only: usize,
}

impl Stats {
    pub(crate) fn of(vendored: &[Unit], source: &[Unit], deltas: &[Delta]) -> Self {
        let v = function_names(vendored);
        let s = function_names(source);
        let shared = v.intersection(&s).count();
        Self {
            shared,
            identical: shared
                - deltas
                    .iter()
                    .filter(|d| d.kind == DeltaKind::Modified && d.unit == UnitKind::Function)
                    .count(),
            modified: deltas
                .iter()
                .filter(|d| d.kind == DeltaKind::Modified)
                .count(),
            vendored_only: deltas
                .iter()
                .filter(|d| d.kind == DeltaKind::VendoredOnly)
                .count(),
            source_only: deltas
                .iter()
                .filter(|d| d.kind == DeltaKind::SourceOnly)
                .count(),
        }
    }
}

#[cfg(test)]
mod tests;
