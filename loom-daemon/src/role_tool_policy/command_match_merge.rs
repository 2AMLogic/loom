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
//! - [`MergeAim::Repo`]: `--repo`/`-R` with a plain literal value, as written,
//!   and the directory the merge runs in when that was followed too.
//! - [`MergeAim::Dir`]: no such flag, and the directory the merge runs in was
//!   followed from the session's `cwd` through literal `cd`s that surely ran
//!   by the time the merge does. The `&&`/`||` chain a `cd` sits in is read
//!   for what it is ([`Walk`]); a `cd` under `if`/`while`/`for`/… or in a
//!   function body may be skipped and ends the walk, and one in a subshell, a
//!   pipeline stage or a backgrounded list changes nothing outside it.
//! - [`MergeAim::Unknown`]: anything else — a value or path built from a
//!   variable or a substitution, a PR URL, an inline `GH_REPO=` assignment (see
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
//! An analysis that ran out of budget adds merge aims of unknown
//! value: what it did not read may hold a merge aimed anywhere.
//!
//! This chooses a message; it is not a gate. Every merge is denied whatever
//! its aim, so a wrong aim can only pick the wrong message. A followed `cd`
//! is read as having run and succeeded; what is not modelled is a `cd` that
//! fails, or one named through an alias or a function.

use std::path::{Component, Path, PathBuf};

use super::{
    basename, is_assignment, Hit, Link, Word, ANALYSIS_BUDGET_EXHAUSTED, GH_PR_MERGE, KEYWORDS,
};

/// Evidence of a live `gh pr merge` aimed by `--repo`/`-R`: the flag's value,
/// as written, follows, then a space and the directory when it is known (the
/// value is [`is_plain`], so it holds no space).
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
    /// `--repo`/`-R`, with a plain literal value as written, and the directory
    /// the merge runs in (`None` when it could not be followed).
    Repo(String, Option<PathBuf>),
    /// No such flag; the directory the merge runs in, followed from the
    /// session's `cwd` through literal `cd`s.
    Dir(PathBuf),
    /// Could not be worked out.
    Unknown,
}

/// The evidence a live `gh pr merge` in `gh <rest…>` records. `subcommands`
/// gives the detected positions of `pr` and `merge`. `substituted`
/// is parallel to `rest`: that word had a `$( )` or backtick in it, so its
/// text is not all `gh` will read.
pub(super) fn aim(
    rest: &[String],
    substituted: &[bool],
    subcommands: [usize; 2],
    dir: &Dir,
) -> String {
    match gh_repo_arg(rest, substituted, subcommands) {
        Ok(Some(text)) => match dir {
            Dir::Known(path) => format!("{AIM_REPO}{text} {}", path.display()),
            Dir::Unknown => format!("{AIM_REPO}{text}"),
        },
        Ok(None) => match dir {
            Dir::Known(path) => format!("{AIM_DIR}{}", path.display()),
            Dir::Unknown => GH_PR_MERGE.to_string(),
        },
        Err(()) => GH_PR_MERGE.to_string(),
    }
}

/// `hit` with its aim forgotten: the merge takes operands that are not in the
/// command line.
pub(super) fn unaimed(mut hit: Hit) -> Hit {
    if hit.capability == GH_PR_MERGE && hit.evidence != ANALYSIS_BUDGET_EXHAUSTED {
        hit.evidence = GH_PR_MERGE.to_string();
    }
    hit
}

/// The aim a hit records: `None` for anything but a merge hit.
pub(super) fn parse(hit: &Hit) -> Option<MergeAim> {
    if hit.capability != GH_PR_MERGE {
        return None;
    }
    Some(if [GH_PR_MERGE, ANALYSIS_BUDGET_EXHAUSTED].contains(&hit.evidence.as_str()) {
        MergeAim::Unknown
    } else if let Some(text) = hit.evidence.strip_prefix(AIM_REPO) {
        match text.split_once(' ') {
            Some((repo, path)) => MergeAim::Repo(repo.to_string(), Some(PathBuf::from(path))),
            None => MergeAim::Repo(text.to_string(), None),
        }
    } else if let Some(path) = hit.evidence.strip_prefix(AIM_DIR) {
        MergeAim::Dir(PathBuf::from(path))
    } else {
        // An evidence this module does not know: nothing can be said of it.
        MergeAim::Unknown
    })
}

/// The last literal repository flag, if there is one. A URL can select a
/// different repo even with a repository flag present, so keep the ordinary
/// redirect for URLs and for argument lists we cannot interpret.
fn gh_repo_arg<'a>(
    words: &'a [String],
    substituted: &[bool],
    subcommands: [usize; 2],
) -> Result<Option<&'a str>, ()> {
    if subcommands.iter().any(|&i| substituted[i]) {
        return Err(());
    }
    let mut words = words
        .iter()
        .zip(substituted)
        .enumerate()
        .filter_map(|(i, (word, &built))| {
            (!subcommands.contains(&i)).then_some((word.as_str(), built))
        });
    let mut repo = None;
    let mut options = true;
    while let Some((word, built)) = words.next() {
        if built || may_expand(word) {
            return Err(());
        }
        if options && word == "--" {
            options = false;
        } else if options && word.starts_with('-') && word != "-" {
            let flag = merge_flag(word).ok_or(())?;
            let attached = match flag {
                MergeFlag::Switch => continue,
                MergeFlag::Value(value) | MergeFlag::Repo(value) => value,
            };
            let (value, built) = match attached {
                Some(value) => (value, false),
                None => words.next().ok_or(())?,
            };
            if built || may_expand(value) {
                return Err(());
            }
            if matches!(flag, MergeFlag::Repo(_)) {
                if !is_plain(value) {
                    return Err(());
                }
                repo = Some(value);
            }
        } else {
            let url = word.split_once(':').is_some_and(|(scheme, _)| {
                scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
            });
            if url {
                return Err(());
            }
        }
    }
    Ok(repo)
}

enum MergeFlag<'a> {
    Switch,
    Value(Option<&'a str>),
    Repo(Option<&'a str>),
}

/// Value-taking flags consume the rest of a short cluster or the next
/// argument. In either form, the value is never a second flag.
fn merge_flag(word: &str) -> Option<MergeFlag<'_>> {
    if let Some(long) = word.strip_prefix("--") {
        let (name, value) = long
            .split_once('=')
            .map_or((long, None), |(n, v)| (n, Some(v)));
        return match name {
            "repo" => Some(MergeFlag::Repo(value)),
            "body" | "body-file" | "subject" | "match-head-commit" | "author-email" => {
                Some(MergeFlag::Value(value))
            }
            "admin" | "delete-branch" | "merge" | "rebase" | "squash" | "auto" | "disable-auto" => {
                Some(MergeFlag::Switch)
            }
            _ => None,
        };
    }
    let mut short = word[1..].chars();
    while let Some(flag) = short.next() {
        let tail = short.as_str();
        let value = (!tail.is_empty()).then(|| tail.strip_prefix('=').unwrap_or(tail));
        match flag {
            'R' => return Some(MergeFlag::Repo(value)),
            'b' | 'F' | 't' | 'A' => return Some(MergeFlag::Value(value)),
            'd' | 'm' | 'r' | 's' if tail.starts_with('=') => break,
            'd' | 'm' | 'r' | 's' => {}
            _ => return None,
        }
    }
    Some(MergeFlag::Switch)
}

fn may_expand(word: &str) -> bool {
    word.contains(['$', '`', '{', '}', '*', '?', '[', ']', '~'])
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
    /// The parent directory before the current AND/OR list started.
    list_start: Dir,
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
            list_start: dir.clone(),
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
    pub(super) fn before(&mut self, link: Link, piped: bool) -> Dir {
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
                if !piped {
                    self.list_start = self.dir.clone();
                }
            }
        }
        self.dir.clone()
    }

    /// A trailing `&` runs the entire AND/OR list in a subshell. Changes
    /// remain visible to commands in the list, then disappear together.
    pub(super) fn end_background_list(&mut self, uncertain: bool) {
        let parent = if uncertain || self.lost {
            Dir::Unknown
        } else {
            self.list_start.clone()
        };
        *self = Self::new(parent, self.control_flow);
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
    } else if !matches!(path.components().next(), Some(Component::CurDir | Component::ParentDir)) {
        // `CDPATH` may send a bare relative name anywhere.
        return Dir::Unknown;
    } else {
        match dir {
            Dir::Known(d) => d.join(path),
            Dir::Unknown => return Dir::Unknown,
        }
    };
    let logical = lexical(&joined);
    // Through a symlink, `..` differs between `cd -L` and `cd -P`/`set -P`.
    if joined.components().any(|c| c == Component::ParentDir)
        && joined.canonicalize().ok() != logical.canonicalize().ok()
    {
        return Dir::Unknown;
    }
    Dir::Known(logical)
}

/// `.` and `..` resolved without touching the file system, the way `cd -L`
/// (the default) builds the logical path.
fn lexical(path: &Path) -> PathBuf {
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
