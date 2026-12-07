//! The facts the guard needs from a command, in one parser-neutral shape.
//! Each backend fills it from its own AST; the runner scores it against the
//! hand-checked probes.

#[derive(Debug, Default, Clone)]
pub struct Extract {
    /// Every simple-command name, including those inside `$( )`, backticks,
    /// process substitution and heredoc bodies fed to a shell.
    pub names: Vec<String>,
    /// Write-redirect targets (`>`, `>>`, `>|`, `&>`, `&>>`, `<>`, `>&FILE`).
    /// `None`: this backend does not expose redirect targets at all.
    pub writes: Option<Vec<String>>,
    /// Heredoc delimiters with "is the delimiter quoted". `None`: not exposed.
    pub heredocs: Option<Vec<(String, bool)>>,
    /// First operand of `cd` / `pushd`, options skipped.
    pub cds: Vec<String>,
}

pub const SHELLS: &[&str] = &["bash", "sh", "zsh", "dash", "source", "."];

/// Quote removal good enough for comparing against the probes: drop a leading
/// `$` of `$'…'`, then every `'` and `"`, then backslashes before a quote.
pub fn norm(raw: &str) -> String {
    let s = raw.replace("$'", "'");
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' => {}
            '\\' if matches!(chars.peek(), Some('\'' | '"')) => {}
            _ => out.push(c),
        }
    }
    out
}

/// `cd -L -P -- dir` → `dir`.
pub fn cd_operand<'a>(args: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let mut after_dashdash = false;
    for a in args {
        let n = norm(a);
        if !after_dashdash && n == "--" {
            after_dashdash = true;
            continue;
        }
        if !after_dashdash && n.starts_with('-') && n.len() > 1 {
            continue;
        }
        return Some(n);
    }
    None
}

pub fn is_write_op(op: &str) -> bool {
    matches!(op, ">" | ">>" | ">|" | "&>" | "&>>" | "<>" | ">&")
}
