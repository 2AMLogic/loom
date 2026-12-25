//! The disk-wide `find` question (#17847): would this command line walk the
//! whole disk or the whole home directory with nothing to bound it?
//!
//! It rides the parent module's lexer and wrapper handling, so `sudo find /`,
//! `bash -c 'find ~'` and `$(find "$HOME")` are seen, while the same words in
//! a quoted argument are not. It is a nuisance rule, not a safety floor, so
//! anything it cannot resolve is **allowed**: a start path built from a
//! variable or substitution, a script file, a `cd /` before `find .`.

use super::{
    analyze_str, command_word_index, reset_generated_text_budget, Lexed, Word, WordKind, SHELLS,
};

/// Marker `capability` for a disk-wide `find`; not a role capability, so
/// [`super::command_hits`] never returns it.
pub(super) const DISK_WIDE_FIND: &str = "disk-wide-find";

/// The deepest `-maxdepth` that counts as bounding a walk from `/` or home.
pub const MAX_BOUNDED_DEPTH: u32 = 6;

/// The first disk-wide start path of an unbounded `find` the command line
/// would run, as written. `home` is the home directory of the user the command
/// runs as.
#[must_use]
pub fn disk_wide_find(command: &str, home: Option<&str>) -> Option<String> {
    reset_generated_text_budget();
    let mut hits = Vec::new();
    analyze_str(command, home, 0, &mut hits);
    hits.into_iter()
        .find(|h| h.capability == DISK_WIDE_FIND)
        .map(|h| h.evidence)
}

/// Judge the arguments of one `find` invocation (everything after `find`).
pub(super) fn unbounded_start<'a>(args: &'a [String], home: Option<&str>) -> Option<&'a str> {
    // Global options come before the start paths.
    let mut i = 0;
    while let Some(arg) = args.get(i).map(String::as_str) {
        match arg {
            "-H" | "-L" | "-P" => i += 1,
            "-D" => i += 2,
            "--" => {
                i += 1;
                break;
            }
            a if a.starts_with("-O") => i += 1,
            _ => break,
        }
    }
    let rest = args.get(i..).unwrap_or_default();
    // The expression begins at the first option, `(`, `!` or `,`.
    let expr_at = rest
        .iter()
        .position(|a| a.starts_with('-') || matches!(a.as_str(), "(" | "!" | ","))
        .unwrap_or(rest.len());
    let (starts, expr) = rest.split_at(expr_at);
    let start = starts.iter().find(|p| is_whole_tree(p, home))?;
    let bounded = expr.iter().enumerate().any(|(k, a)| match a.as_str() {
        "-prune" => true,
        // A depth that is not a number cannot be judged, so it is allowed.
        "-maxdepth" => expr
            .get(k + 1)
            .is_none_or(|n| n.parse::<u32>().map_or(true, |n| n <= MAX_BOUNDED_DEPTH)),
        _ => false,
    });
    (!bounded).then_some(start.as_str())
}

/// Whether `word` names `/` or the home directory itself (not a path below).
pub(super) fn is_whole_tree(word: &str, home: Option<&str>) -> bool {
    for prefix in ["~", "$HOME", "${HOME}"] {
        if let Some(rest) = word.strip_prefix(prefix) {
            return (rest.is_empty() || rest.starts_with('/'))
                && rest.split('/').all(|c| matches!(c, "" | "."));
        }
    }
    if !word.starts_with('/') {
        return false;
    }
    let path = components(word);
    path.is_empty() || home.is_some_and(|h| h.starts_with('/') && components(h) == path)
}

/// Lexically normalized components of an absolute path.
fn components(path: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for c in path.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

/// The text `analyze_str` hands on for one word. The lexer drops `$( )` and
/// backtick bodies from a word, so `"$(pwd)/"` reads as `/`; such a word is
/// marked so it is not taken for the root or home directory.
pub(super) fn argv_text(w: &Word, home: Option<&str>) -> String {
    if !w.subs.is_empty() && is_whole_tree(&w.text, home) {
        format!("$(){}", w.text)
    } else {
        w.text.clone()
    }
}

/// Whether `body` is a heredoc that no shell on its line reads. The lexer
/// keeps such a body live for `gh`, `python3` and the like (fail closed for
/// the role rules), but to this rule it is prose.
pub(super) fn is_prose_heredoc(lexed: &Lexed, body: &str) -> bool {
    lexed.heredocs.iter().any(|(at, b)| {
        b == body
            && !lexed.segments.get(*at).is_some_and(|seg| {
                let words: Vec<&Word> = seg.iter().filter(|w| w.kind == WordKind::Plain).collect();
                command_word_index(&words).is_some_and(|c| {
                    let name = words[c].text.rsplit('/').next().unwrap_or_default();
                    SHELLS.contains(&name)
                })
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = "/home/u";

    fn hit(command: &str) -> Option<String> {
        disk_wide_find(command, Some(HOME))
    }

    #[test]
    fn denies_unbounded_walks_of_root_or_home() {
        for command in [
            "find / -name x",
            "find // -name x",
            "find /. -name x",
            "find /",
            "find ~ -name x",
            "find ~/ -type f",
            "find $HOME -name x",
            "find \"$HOME\" -name x",
            "find \"$HOME/\" -name x",
            "find ${HOME} -name x",
            "find /home/u -name x",
            "find /home/u/ -name x",
            "find -H / -name x",
            "find -L -P ~ -name x",
            "find -O3 -D stat / -name x",
            "find -- / -name x",
            "find . / -name x",
            "find /tmp/a $HOME -name x",
            "find / -name x 2>/dev/null",
            "find / -name x | head -1",
            "find / -maxdepth 99 -name x",
            "find / -xdev -name x",
            "/usr/bin/find / -name x",
            "sudo find / -name x",
            "timeout 100 find / -name x",
            "nice -n 10 find ~ -name x",
            "LC_ALL=C find / -name x",
            "cd /tmp && find / -name x",
            "x=$(find / -name x)",
            "echo \"$(find ~ -name x)\"",
            "bash -c 'find / -name x'",
            "eval 'find / -name x'",
            "if find / -name x; then echo y; fi",
            "for f in $(find / -name x); do echo \"$f\"; done",
            "bash <<'EOF'\nfind / -name x\nEOF",
            "cat <<'EOF' | sh\nfind / -name x\nEOF",
            "find / -name x -exec ls {} \\;",
        ] {
            assert!(hit(command).is_some(), "should deny: {command}");
        }
    }

    #[test]
    fn allows_bounded_narrow_or_merely_mentioned() {
        for command in [
            "find . -name x",
            "find -name x",
            "find /home/u/GitHub/repo -name x",
            "find /home/u/GitHub/repo/.loom/worktrees/issue-1 -name x",
            "find ~/GitHub -name x",
            "find $HOME/GitHub -name x",
            "find /tmp -name x",
            "find /usr/lib -name x",
            "find / -maxdepth 1",
            "find / -maxdepth 6 -name x",
            "find ~ -maxdepth 3 -name x",
            "find / -maxdepth \"$DEPTH\" -name x",
            "find / -path /proc -prune -o -name x -print",
            "find \"$(git rev-parse --show-toplevel)\" -name x",
            "find \"$(pwd)/\" -name x",
            "find `pwd`/ -name x",
            "find \"$REPO/\" -name x",
            "find ${HOME:-/x}/a -name x",
            "find . -newer / -name x",
            "find . -path /home/u",
            "echo \"find / -name x\"",
            "echo find / -name x",
            "git commit -m \"stop running find / -name x\"",
            "gh issue comment 1 --body 'find ~ walks everything'",
            "gh issue comment 1 -F - <<'EOF'\nfind / -name x was slow\nEOF",
            "cat > notes.md <<'EOF'\nfind / -name x\nEOF",
            "git commit -F - <<'EOF'\nfind / -name x\nEOF",
            "grep -rn 'find /' docs",
            "ssh host 'find / -name x'",
            "ls / # find / -name x",
        ] {
            assert_eq!(hit(command), None, "should allow: {command}");
        }
    }

    #[test]
    fn reports_the_offending_start_path() {
        assert_eq!(hit("find . \"$HOME\" -name x").as_deref(), Some("$HOME"));
    }

    #[test]
    fn marker_is_not_a_role_capability() {
        assert!(super::super::command_hits("find / -name x", Some(HOME)).is_empty());
    }
}
