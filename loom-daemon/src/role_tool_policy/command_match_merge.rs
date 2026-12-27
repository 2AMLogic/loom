//! Where a `gh pr merge` is aimed (#17950).
//!
//! The merge-redirect guard denies every live `gh pr merge` and points at
//! `merge-pr.sh`. That script merges only the repository of the checkout it
//! runs in, and only when this installation manages that repository
//! (`write_scope::is_managed`). From a session that `cd`s into a second,
//! unmanaged repository, or names one with `--repo`, it refuses — so the
//! redirect sends the agent to a tool that always says no. The lexer records
//! each merge's aim so the guard can say that instead:
//!
//! - [`MergeAim::Repo`]: `--repo`/`-R` with a plain literal value, as written.
//! - [`MergeAim::Dir`]: no such flag, and the directory the merge runs in was
//!   followed from the session's `cwd` through literal `cd`s that surely ran
//!   by the time the merge does. The `&&`/`||` chain a `cd` sits in is read
//!   for what it is ([`Walk`]); a `cd` under `if`/`while`/`for`/… or in a
//!   function body may be skipped and ends the walk, and one in a subshell, a
//!   pipeline stage or a backgrounded segment changes nothing outside it.
//! - [`MergeAim::Unknown`]: anything else — a value or path built from a
//!   variable or a substitution, an inline `GH_REPO=` assignment (see
//!   [`super::merge_aims`]), a directory an earlier `pushd`/`popd`/`eval` or
//!   variable command word may have changed, a merge in a `$( )` body, a
//!   heredoc or text assembled at run time (none of those carries a
//!   position), or a command run elsewhere (`env -C`, `find -execdir`, `su`,
//!   `tmux`). The guard keeps its usual denial for these.
//!
//! One merge can be listed twice: a literal `bash -c`/`eval` payload is
//! analyzed through the wrapper's own arguments, which know its directory,
//! and again by the generated-text scan, which knows no position. Both views
//! must agree, which they do exactly when the payload's `cd` is absolute.
//!
//! This chooses a message; it is not a gate. Every merge is denied whatever
//! its aim, so a wrong aim can only pick the wrong message. A followed `cd`
//! is read as having run and succeeded; what is not modelled is a `cd` that
//! fails, or one named through an alias or a function.

use std::path::{Path, PathBuf};

use super::{
    basename, is_assignment, Hit, Link, Word, ANALYSIS_BUDGET_EXHAUSTED, GH_PR_MERGE, KEYWORDS,
};

/// Evidence of a live `gh pr merge` aimed by `--repo`/`-R`: the flag's value,
/// as written, follows.
const AIM_REPO: &str = "gh-pr-merge --repo ";

/// Evidence of a live `gh pr merge` aimed at whatever `gh` resolves from a
/// directory: the directory follows.
const AIM_DIR: &str = "gh-pr-merge cwd ";

/// Reserved words under which a `cd` may be skipped: a `cd` in a command
/// that has one of them anywhere is not followed.
pub(super) const CONTROL_FLOW: [&str; 14] = [
    "if", "then", "elif", "else", "fi", "while", "until", "for", "do", "done", "case", "esac",
    "function", "select",
];

/// The directory a segment runs in, as far as the walk can follow it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Dir {
    Known(PathBuf),
    Unknown,
}

/// Where one `gh pr merge` the command line would execute is aimed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeAim {
    /// `--repo`/`-R`, with a plain literal value as written.
    Repo(String),
    /// No such flag; the directory the merge runs in, followed from the
    /// session's `cwd` through literal `cd`s.
    Dir(PathBuf),
    /// Could not be worked out.
    Unknown,
}

/// The evidence a live `gh pr merge` in `gh <rest…>` records. `substituted`
/// is parallel to `rest`: that word had a `$( )` or backtick in it, so its
/// text is not all `gh` will read.
pub(super) fn aim(rest: &[String], substituted: &[bool], dir: &Dir) -> String {
    match gh_repo_arg(rest, substituted) {
        Some((text, false)) if is_plain(&text) => format!("{AIM_REPO}{text}"),
        // A `--repo` overrides the directory, so an unreadable one is unknown
        // even where the directory is known.
        Some(_) => GH_PR_MERGE.to_string(),
        None => match dir {
            Dir::Known(path) => format!("{AIM_DIR}{}", path.display()),
            Dir::Unknown => GH_PR_MERGE.to_string(),
        },
    }
}

/// The aim a hit records: `None` for anything but a live merge.
pub(super) fn parse(hit: &Hit) -> Option<MergeAim> {
    if hit.capability != GH_PR_MERGE || hit.evidence == ANALYSIS_BUDGET_EXHAUSTED {
        return None;
    }
    Some(if hit.evidence == GH_PR_MERGE {
        MergeAim::Unknown
    } else if let Some(text) = hit.evidence.strip_prefix(AIM_REPO) {
        MergeAim::Repo(text.to_string())
    } else if let Some(path) = hit.evidence.strip_prefix(AIM_DIR) {
        MergeAim::Dir(PathBuf::from(path))
    } else {
        // An evidence this module does not know: nothing can be said of it.
        MergeAim::Unknown
    })
}

/// The value of `-R`/`--repo` in `gh <rest…>` as written (`-R o/r`,
/// `--repo=o/r`, `-Ro/r`), before or after the subcommand, and whether the
/// shell builds part of it. The last one wins, as in `gh`.
fn gh_repo_arg(words: &[String], substituted: &[bool]) -> Option<(String, bool)> {
    let mut found = None;
    let mut takes_value = false;
    for (k, w) in words.iter().enumerate() {
        let built = substituted.get(k) == Some(&true);
        if takes_value {
            found = Some((w.clone(), built));
            takes_value = false;
        } else if w == "-R" || w == "--repo" {
            takes_value = true;
        } else if let Some(v) = w.strip_prefix("--repo=") {
            found = Some((v.to_string(), built));
        } else if let Some(v) = w.strip_prefix("-R").filter(|v| !v.is_empty()) {
            found = Some((v.strip_prefix('=').unwrap_or(v).to_string(), built));
        }
    }
    // A dangling `-R` names nothing `gh` could use.
    found.or_else(|| takes_value.then(|| (String::new(), false)))
}

/// A word with nothing the shell would expand: no variable, glob, brace or
/// tilde — so what `gh` reads is exactly what is written. A substitution is
/// not in the text to see; [`gh_repo_arg`] rules it out separately.
fn is_plain(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-/".contains(c))
}

/// The directory after a segment with these plain words has run in `dir`.
/// Only the shell itself can change it: `cd` does, the directory stack and
/// text run in place leave it unknown, and any other command runs in a child
/// and leaves it alone.
pub(super) fn after(words: &[&Word], dir: &Dir, home: Option<&str>) -> Dir {
    let mut i = 0;
    while words
        .get(i)
        .is_some_and(|w| is_assignment(&w.text) || KEYWORDS.contains(&w.text.as_str()))
    {
        i += 1;
    }
    if words
        .get(i)
        .is_some_and(|w| matches!(basename(&w.text), "command" | "builtin"))
    {
        i += 1;
        while words
            .get(i)
            .is_some_and(|w| w.text.starts_with('-') && w.text != "--")
        {
            i += 1;
        }
        if words.get(i).is_some_and(|w| w.text == "--") {
            i += 1;
        }
    }
    let Some(word) = words.get(i) else {
        return dir.clone();
    };
    let name = basename(&word.text);
    if name == "cd" {
        // `-` is OLDPWD and `-L`/`-P`/… are options; `--` ends them.
        let mut j = i + 1;
        while let Some(a) = words.get(j) {
            if a.text == "--" {
                j += 1;
                break;
            }
            if a.text == "-" {
                return Dir::Unknown;
            }
            if a.text.starts_with('-') {
                j += 1;
                continue;
            }
            break;
        }
        return match words.get(j) {
            // `cd` alone goes home; `cd ''` is an error and changes nothing.
            None => home.map_or(Dir::Unknown, |h| Dir::Known(PathBuf::from(h))),
            Some(a) => cd_target(a, dir, home),
        };
    }
    match name {
        "pushd" | "popd" | "eval" | "source" | "." => Dir::Unknown,
        _ if word.text.starts_with('$') => Dir::Unknown,
        _ => dir.clone(),
    }
}

/// The directory walk of one command line (#17950): where each segment runs,
/// as far as a literal `cd` that surely runs can say. A `&&`/`||` chain is
/// read for what it is: `a && cd X && gh` runs `gh` only after the `cd`, so
/// in `X`; `cd X || gh` runs it only when the `cd` failed, so where it was
/// before; and a chain that may have stopped at a `cd` leaves the directory
/// unknown to whatever follows it.
#[derive(Debug, Clone)]
pub(super) struct Walk {
    /// The directory after the last segment, as far as it is known.
    dir: Dir,
    /// Nothing more is followed in this command: it has control flow or a
    /// function definition, and a `cd` was met.
    lost: bool,
    control_flow: bool,
    /// The `cd`s followed in the current chain.
    changes: u8,
    /// The last segment was one, and `before_last` the directory before it.
    last_changed: bool,
    before_last: Dir,
    /// One of them was joined by `&&` or `||`, so it may have been skipped.
    conditional: bool,
    /// One of them was joined by `||`: whether it ran depends on which
    /// segment of the chain failed.
    or: bool,
}

impl Walk {
    pub(super) fn new(dir: Dir, control_flow: bool) -> Self {
        Self {
            dir,
            lost: false,
            control_flow,
            changes: 0,
            last_changed: false,
            before_last: Dir::Unknown,
            conditional: false,
            or: false,
        }
    }

    /// The directory the segment joined to the one before it by `link` runs
    /// in.
    pub(super) fn before(&mut self, link: Link) -> Dir {
        if self.lost {
            return Dir::Unknown;
        }
        match link {
            // The chain so far succeeded: its `cd`s ran, unless one ran only
            // because an earlier segment failed.
            Link::And => {
                if self.or {
                    self.dir = Dir::Unknown;
                }
            }
            // The chain so far failed. A lone `cd` at its end is what failed,
            // so this segment runs where that one started; the chain may
            // still have ended well, so the walk itself stays on the `cd`.
            Link::Or if self.changes == 0 => {}
            Link::Or if self.changes == 1 && self.last_changed => {
                return self.before_last.clone();
            }
            // Anything else may or may not have run.
            Link::Or => self.dir = Dir::Unknown,
            // Reached whatever happened in the chain before.
            Link::Seq => {
                if self.conditional {
                    self.dir = Dir::Unknown;
                }
                self.changes = 0;
                self.last_changed = false;
                self.conditional = false;
                self.or = false;
            }
        }
        self.dir.clone()
    }

    /// The segment joined by `link` ran in `before` and leaves `next`.
    pub(super) fn changed_to(&mut self, link: Link, before: &Dir, next: Dir) {
        if next == *before {
            self.last_changed = false;
            return;
        }
        self.before_last = before.clone();
        self.changes = self.changes.saturating_add(1);
        self.last_changed = true;
        self.conditional |= link != Link::Seq;
        self.or |= link == Link::Or;
        self.dir = next;
        if self.control_flow {
            // It may have been skipped: nothing after can say which.
            self.lost = true;
            self.dir = Dir::Unknown;
        }
    }
}

/// The directory `cd <word>` goes to, from `dir`.
fn cd_target(word: &Word, dir: &Dir, home: Option<&str>) -> Dir {
    if !word.subs.is_empty() {
        return Dir::Unknown;
    }
    let text = word.text.as_str();
    if text.is_empty() {
        return dir.clone();
    }
    // `~`, `~/…`, `$HOME/…` and `${HOME}/…` name the home directory.
    let path = if let Some(rest) = ["~", "$HOME", "${HOME}"].into_iter().find_map(|p| {
        text.strip_prefix(p)
            .filter(|r| r.is_empty() || r.starts_with('/'))
    }) {
        let Some(h) = home else {
            return Dir::Unknown;
        };
        [h.trim_end_matches('/'), rest].concat()
    } else {
        text.to_string()
    };
    // Anything the shell would still expand or match is not a directory yet.
    if path.is_empty() || path.chars().any(|c| "$`{}*?[]\\~".contains(c)) {
        return Dir::Unknown;
    }
    let path = Path::new(&path);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match dir {
            Dir::Known(d) => d.join(path),
            Dir::Unknown => return Dir::Unknown,
        }
    };
    Dir::Known(lexical(&joined))
}

/// `.` and `..` resolved without touching the file system, the way `cd -L`
/// (the default) builds the logical path.
fn lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::RootDir => out.push("/"),
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(n) => out.push(n),
        }
    }
    out
}

#[cfg(test)]
#[path = "command_match_merge_tests.rs"]
mod tests;
