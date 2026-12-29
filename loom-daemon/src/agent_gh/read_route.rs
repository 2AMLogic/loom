//! Which agent `gh` passthroughs go to the forge gateway (2AMLogic/2am#4367 P4).
//!
//! The front already serves some reads from the ETag cache; those run
//! through the facade, whose router offers the gateway first
//! ([`crate::forge_gateway::route_read`]). Every other call is exec'd. This
//! module decides which of those execs is a read it can name the owner of,
//! and so may run under that owner's gateway read profile, or failing that a
//! reader App from the daemon's pool (#12245), instead of the session's
//! credential (the writer).
//!
//! **Unclassified means direct.** A call is a read only when its shape says
//! so: `issue|pr view|list`, `pr checks|diff`, `repo view`,
//! `run|workflow view|list`, `label list`, `search issues|prs` confined to
//! one `--repo` ([`one_repo_search`]), `gh api <path>` with no
//! method, field or input flag and a path that is not `graphql`, and
//! read-only `gh api graphql` queries (#18048: one inline `query=…` field,
//! no `mutation`/`subscription` operation, no `viewer*` identifier or global
//! `search`, no `@file` field expansion, `--input`, or `--hostname`) — and
//! only when every flag is one that shape is known to take. `issue|pr status`,
//! and any call whose `--json`/`--jq`/`--template` names a `viewer*` value,
//! are answered for the caller and stay on it (#9872). Everything
//! else — every mutation, `gh api -X …`, `gh release`, `gh auth` (the git
//! credential helper), any other search, extensions, aliases and anything
//! unknown — keeps the session's credential, as before.
//!
//! **The owner must be certain.** A gateway key answers for one owner's
//! installation, so naming the wrong owner would turn a read into a 404.
//! The owner comes from the last `-R owner/repo` (attached `-Rowner/repo`
//! and gh's `github.com/owner/repo` too), a `gh api repos/<o>/<r>/…` path,
//! a positional `github.com` URL, `GH_REPO`, or the checkout's one `origin`
//! remote ([`super::implicit_repo`]'s rule). Flag values are never read as
//! URLs, and when the sources disagree or cannot be read the call stays
//! direct.

use std::path::PathBuf;

use crate::forge_slug::valid_slug;

/// How the front may run one passthrough: the gateway profile, then a reader
/// App (#12245). A read with a pool but no reader that answers is shed
/// (#12394: the writer is never used for reads); only where no pool exists
/// is it exec'd on the session's credential, booked on the writer as
/// `direct_read` so it is counted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FrontRoute {
    /// The owner's gateway profile, tried first.
    pub gateway: Option<PathBuf>,
    /// A reader App's `GH_CONFIG_DIR` for the repo, tried next.
    pub reader: Option<PathBuf>,
    /// The call was classified as a read.
    pub read: bool,
    /// The read's repo is certain, so a gateway or reader could serve it
    /// (#12394). Such a read no gateway or reader answered is shed — never
    /// exec'd on the session's credential, the writer. Unset where no reader
    /// can be named (no pool on the host, a TTY, another forge, an unknown
    /// repo): those stay on the session's credential and are booked as
    /// `direct_read`.
    pub pooled: bool,
    /// The read's owner, lowercased, when its repo is certain: the shed
    /// message says whether retrying can help (a reader pool none of whose
    /// readers serves the owner never will).
    pub owner: Option<String>,
}

/// The flags one read shape accepts: those taking a value, and the boolean
/// ones. A flag in neither list makes the call unclassified, so an argument
/// is never mistaken for a value (or the reverse) on a shape this does not
/// know.
struct Spec {
    valued: &'static [&'static str],
    bools: &'static [&'static str],
}

/// Accepted by every read shape.
const COMMON_VALUED: &[&str] = &["-R", "--repo", "--json", "-q", "--jq", "-t", "--template"];

/// Fields and filters naming these are answered for the caller (`viewer*`):
/// a gateway, which asks as its own App, would answer for itself (#9872).
const VIEWER: &str = "viewer";

/// `gh api` flags that change the method or send a body.
const API_WRITE_FLAGS: &[&str] = &[
    "-X",
    "--method",
    "-f",
    "--raw-field",
    "-F",
    "--field",
    "--input",
    "--hostname",
];

/// Search qualifiers that widen or move a search's scope beyond `--repo`,
/// or answer it for the caller.
const SEARCH_SCOPE: &[&str] = &["repo:", "org:", "user:", "owner:", "@me"];

/// The flags of a classified read shape, or `None` for any other call.
fn spec(cmd: &str, verb: &str) -> Option<Spec> {
    let (valued, bools): (&'static [&'static str], &'static [&'static str]) = match (cmd, verb) {
        ("issue", "list") => (
            &[
                "-L",
                "--limit",
                "-s",
                "--state",
                "-l",
                "--label",
                "-a",
                "--assignee",
                "-A",
                "--author",
                "-S",
                "--search",
                "-m",
                "--milestone",
                "--mention",
                "--app",
            ],
            &[],
        ),
        ("pr", "list") => (
            &[
                "-L",
                "--limit",
                "-s",
                "--state",
                "-l",
                "--label",
                "-a",
                "--assignee",
                "-A",
                "--author",
                "-S",
                "--search",
                "-B",
                "--base",
                "-H",
                "--head",
                "--app",
            ],
            &["-d", "--draft"],
        ),
        ("issue" | "pr", "view") => (&[], &["-c", "--comments"]),
        ("pr", "checks") => (&["-i", "--interval"], &["--required", "--fail-fast"]),
        ("pr", "diff") => (&["--color"], &["--name-only", "--patch"]),
        ("repo", "view") => (&["-b", "--branch"], &[]),
        ("run", "list") => (
            &[
                "-L",
                "--limit",
                "-b",
                "--branch",
                "-u",
                "--user",
                "-e",
                "--event",
                "-s",
                "--status",
                "-c",
                "--commit",
                "--created",
                "-w",
                "--workflow",
            ],
            &["-a", "--all"],
        ),
        // No `--log` / `--log-failed`: a log dump can be large, and the
        // front buffers a gateway attempt, so it stays direct.
        ("run", "view") => (&["-j", "--job", "--attempt"], &["--exit-status", "-v", "--verbose"]),
        ("workflow", "list") => (&["-L", "--limit"], &["-a", "--all"]),
        ("workflow", "view") => (&["-r", "--ref"], &["-y", "--yaml"]),
        ("label", "list") => (&["-L", "--limit", "-S", "--search", "--order", "--sort"], &[]),
        ("search", "issues" | "prs") => (
            &[
                "-L",
                "--limit",
                "--match",
                "--state",
                "--label",
                "--author",
                "--assignee",
                "--created",
                "--updated",
                "--closed",
                "--sort",
                "--order",
            ],
            &[],
        ),
        ("api", _) => (
            &["-H", "--header", "--cache", "-p", "--preview"],
            &[
                "-i",
                "--include",
                "--paginate",
                "--silent",
                "--verbose",
                "--slurp",
            ],
        ),
        _ => return None,
    };
    Some(Spec { valued, bools })
}

/// One argument of a classified shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tok<'a> {
    /// A flag, with its value when it takes one (`--x v`, `--x=v`, `-xv`).
    Flag(&'a str, Option<&'a str>),
    /// A positional argument.
    Arg(&'a str),
}

/// Split `rest` (the argv after the command, and after the verb unless the
/// command is `api`) against `spec`. `Err` on anything it cannot place:
/// an unknown flag, a valued flag with no value, `--`, or bundled short
/// booleans.
fn tokenize<'a>(rest: &'a [String], spec: &Spec) -> Result<Vec<Tok<'a>>, ()> {
    tokenize_with(
        rest,
        |f| COMMON_VALUED.contains(&f) || spec.valued.contains(&f),
        |f| spec.bools.contains(&f),
    )
}

fn tokenize_with<'a>(
    rest: &'a [String],
    valued: impl Fn(&str) -> bool,
    is_bool: impl Fn(&str) -> bool,
) -> Result<Vec<Tok<'a>>, ()> {
    let known = |f: &str| valued(f) || is_bool(f);
    let mut out = Vec::new();
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        let a = a.as_str();
        if a == "--" {
            return Err(());
        }
        if let Some(long) = a.strip_prefix("--") {
            let (name, inline) = match long.split_once('=') {
                Some((n, v)) => (&a[..2 + n.len()], Some(v)),
                None => (a, None),
            };
            if !known(name) {
                return Err(());
            }
            let value = match (valued(name), inline) {
                (true, Some(v)) => Some(v),
                (true, None) => Some(it.next().ok_or(())?.as_str()),
                (false, None) => None,
                (false, Some(_)) => return Err(()),
            };
            out.push(Tok::Flag(name, value));
        } else if a.len() >= 2 && a.starts_with('-') {
            let name = &a[..2];
            if !known(name) {
                return Err(());
            }
            let value = match (valued(name), a.len() > 2) {
                (true, true) => Some(&a[2..]),
                (true, false) => Some(it.next().ok_or(())?.as_str()),
                (false, false) => None,
                // `-ab`: bundled booleans are a shape this does not read.
                (false, true) => return Err(()),
            };
            out.push(Tok::Flag(name, value));
        } else {
            out.push(Tok::Arg(a));
        }
    }
    Ok(out)
}

/// The tokens after the command (and verb), for a classified shape.
fn parse(args: &[String]) -> Option<(&str, Vec<Tok<'_>>)> {
    let cmd = args.first()?.as_str();
    let verb = args.get(1).map_or("", String::as_str);
    let spec = spec(cmd, verb)?;
    let rest = if cmd == "api" { &args[1..] } else { &args[2..] };
    Some((cmd, tokenize(rest, &spec).ok()?))
}

/// Whether `args` (argv without the program) is a read this front may send
/// to the gateway: a classified shape, every flag understood, no `--web` /
/// `--help` / `--watch`, no field or filter that names a `viewer*` value,
/// and for `gh api` either one non-`graphql` path with no method/field/input
/// flag or a validated read-only `gh api graphql` query (#18048).
#[must_use]
pub fn is_read(args: &[String]) -> bool {
    if args
        .iter()
        .any(|a| ["-h", "--help", "--web", "--watch"].contains(&a.as_str()))
    {
        return false;
    }
    if args.first().is_some_and(|c| c == "api") {
        if parse_graphql_read(&args[1..]).is_some() {
            return true;
        }
        if args[1..].iter().any(|a| {
            API_WRITE_FLAGS.iter().any(|f| {
                a == f
                    || a.starts_with(&format!("{f}="))
                    || (f.len() == 2 && a.len() > 2 && a.starts_with(f))
            })
        }) {
            return false;
        }
    }
    let Some((cmd, toks)) = parse(args) else {
        return false;
    };
    let viewer = toks.iter().any(|t| match t {
        Tok::Flag("--json" | "-q" | "--jq" | "-t" | "--template", Some(v)) => {
            v.to_ascii_lowercase().contains(VIEWER)
        }
        Tok::Flag(_, Some(v)) if matches!(cmd, "issue" | "pr" | "search") => {
            *v == "@me" || v.contains(":@me")
        }
        _ => false,
    });
    if viewer {
        return false;
    }
    if cmd == "search" {
        return one_repo_search(&toks);
    }
    if cmd == "api" {
        let paths: Vec<&str> = toks
            .iter()
            .filter_map(|t| if let Tok::Arg(a) = t { Some(*a) } else { None })
            .collect();
        return matches!(paths.as_slice(), [p] if p.trim_start_matches('/') != "graphql");
    }
    true
}

/// Valued flags accepted on a read-only `gh api graphql` invocation (#18048).
/// Deliberately omits `--input` and `--hostname`.
const GRAPHQL_VALUED: &[&str] = &[
    "-R",
    "--repo",
    "-q",
    "--jq",
    "-t",
    "--template",
    "-H",
    "--header",
    "--cache",
    "-p",
    "--preview",
    "-f",
    "--raw-field",
    "-F",
    "--field",
    "-X",
    "--method",
];

const GRAPHQL_BOOLS: &[&str] = &[
    "-i",
    "--include",
    "--paginate",
    "--silent",
    "--verbose",
    "--slurp",
];

struct GraphqlField<'a> {
    typed: bool,
    key: &'a str,
    val: &'a str,
}

struct GraphqlRead<'a> {
    toks: Vec<Tok<'a>>,
    fields: Vec<GraphqlField<'a>>,
    query: QueryFacts<'a>,
}

#[derive(Default)]
struct QueryFacts<'a> {
    literal_owners: Vec<String>,
    owner_vars: Vec<&'a str>,
    literal_repos: Vec<String>,
    repo_vars: Vec<&'a str>,
    ambiguous_owner: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum GqlTok<'a> {
    Ident(&'a str),
    Punct(&'a str),
    Str(String),
    Number,
}

fn lex_graphql(src: &str) -> Result<Vec<GqlTok<'_>>, ()> {
    let bytes = src.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < bytes.len() {
        if src[i..].starts_with('\u{feff}') {
            i += '\u{feff}'.len_utf8();
            continue;
        }
        let b = bytes[i];
        if matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b',') {
            i += 1;
            continue;
        }
        if b == b'#' {
            while i < bytes.len() && !matches!(bytes[i], b'\n' | b'\r') {
                i += 1;
            }
            continue;
        }
        if src[i..].starts_with("\"\"\"") {
            i += 3;
            let mut decoded = String::new();
            let mut closed = false;
            while i < bytes.len() {
                if src[i..].starts_with("\\\"\"\"") {
                    decoded.push_str("\"\"\"");
                    i += 4;
                    continue;
                }
                if src[i..].starts_with("\"\"\"") {
                    i += 3;
                    closed = true;
                    break;
                }
                let ch = src[i..].chars().next().ok_or(())?;
                decoded.push(ch);
                i += ch.len_utf8();
            }
            if !closed {
                return Err(());
            }
            out.push(GqlTok::Str(decoded));
            continue;
        }
        if b == b'"' {
            i += 1;
            let mut decoded = String::new();
            let mut closed = false;
            while i < bytes.len() {
                let ch = src[i..].chars().next().ok_or(())?;
                if matches!(ch, '\n' | '\r') {
                    return Err(());
                }
                if ch == '\\' {
                    i += 1;
                    let esc = src.get(i..).and_then(|s| s.chars().next()).ok_or(())?;
                    i += esc.len_utf8();
                    match esc {
                        '"' | '\\' | '/' => decoded.push(esc),
                        'b' => decoded.push('\u{0008}'),
                        'f' => decoded.push('\u{000c}'),
                        'n' => decoded.push('\n'),
                        'r' => decoded.push('\r'),
                        't' => decoded.push('\t'),
                        'u' => {
                            if src.get(i..).is_some_and(|s| s.starts_with('{')) {
                                let end = src[i + 1..].find('}').ok_or(())?;
                                let hex = &src[i + 1..i + 1 + end];
                                let cp = u32::from_str_radix(hex, 16).map_err(|_| ())?;
                                decoded.push(char::from_u32(cp).ok_or(())?);
                                i += end + 2;
                            } else {
                                let hex = src.get(i..i + 4).ok_or(())?;
                                let cp = u32::from_str_radix(hex, 16).map_err(|_| ())?;
                                decoded.push(char::from_u32(cp).ok_or(())?);
                                i += 4;
                            }
                        }
                        _ => return Err(()),
                    }
                    continue;
                }
                if ch == '"' {
                    i += 1;
                    closed = true;
                    break;
                }
                decoded.push(ch);
                i += ch.len_utf8();
            }
            if !closed {
                return Err(());
            }
            out.push(GqlTok::Str(decoded));
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            out.push(GqlTok::Ident(&src[start..i]));
            continue;
        }
        if b == b'-' || b.is_ascii_digit() {
            let start = i;
            if b == b'-' {
                i += 1;
            }
            let digits_start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i == digits_start {
                return Err(());
            }
            if i < bytes.len() && bytes[i] == b'.' {
                i += 1;
                let frac = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if i == frac {
                    return Err(());
                }
            }
            if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
                i += 1;
                if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
                    i += 1;
                }
                let exp = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if i == exp {
                    return Err(());
                }
            }
            if i < bytes.len() && (bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
                return Err(());
            }
            let _ = &src[start..i];
            out.push(GqlTok::Number);
            continue;
        }
        if src[i..].starts_with("...") {
            out.push(GqlTok::Punct("..."));
            i += 3;
            continue;
        }
        if matches!(
            b,
            b'!' | b'$'
                | b'&'
                | b'('
                | b')'
                | b':'
                | b'='
                | b'@'
                | b'['
                | b']'
                | b'{'
                | b'|'
                | b'}'
        ) {
            out.push(GqlTok::Punct(&src[i..i + 1]));
            i += 1;
            continue;
        }
        return Err(());
    }
    Ok(out)
}

fn analyze_graphql_query(src: &str) -> Option<QueryFacts<'_>> {
    let toks = lex_graphql(src).ok()?;
    match toks.first()? {
        GqlTok::Ident("query" | "fragment") | GqlTok::Punct("{") => {}
        _ => return None,
    }
    let mut brace_depth: i32 = 0;
    let mut paren_depth: i32 = 0;
    let mut saw_brace = false;
    for (idx, tok) in toks.iter().enumerate() {
        match tok {
            GqlTok::Punct("{") => {
                brace_depth += 1;
                saw_brace = true;
            }
            GqlTok::Punct("}") => {
                brace_depth -= 1;
                if brace_depth < 0 {
                    return None;
                }
            }
            GqlTok::Punct("(") => {
                paren_depth += 1;
            }
            GqlTok::Punct(")") => {
                paren_depth -= 1;
                if paren_depth < 0 {
                    return None;
                }
            }
            GqlTok::Ident(id) => {
                if brace_depth == 0
                    && paren_depth == 0
                    && (id.eq_ignore_ascii_case("mutation")
                        || id.eq_ignore_ascii_case("subscription"))
                {
                    return None;
                }
                // #9872: `viewer` and `viewer*` fields answer for the calling
                // credential, so a gateway/reader App would answer for itself.
                if id.to_ascii_lowercase().starts_with(VIEWER) {
                    return None;
                }
                // A GraphQL `rateLimit` or `search(...)` selection answers for
                // the calling credential or across orgs; keep it on the session.
                let prev = idx.checked_sub(1).and_then(|p| toks.get(p));
                let next = toks.get(idx + 1);
                if brace_depth >= 1
                    && paren_depth == 0
                    && !matches!(prev, Some(GqlTok::Punct("$" | "@")))
                {
                    if *id == "rateLimit" && !matches!(next, Some(GqlTok::Punct(":"))) {
                        return None;
                    }
                    if *id == "search" && matches!(next, Some(GqlTok::Punct("("))) {
                        return None;
                    }
                }
            }
            _ => {}
        }
    }
    if !saw_brace || brace_depth != 0 || paren_depth != 0 {
        return None;
    }

    let mut facts = QueryFacts::default();
    let mut idx = 0;
    while idx < toks.len() {
        if let (Some(GqlTok::Ident(call)), Some(GqlTok::Punct("("))) =
            (toks.get(idx), toks.get(idx + 1))
        {
            let prev = idx.checked_sub(1).and_then(|p| toks.get(p));
            let is_field_call = !matches!(prev, Some(GqlTok::Punct("$" | "@")));
            if is_field_call
                && matches!(*call, "repository" | "organization" | "repositoryOwner" | "user")
            {
                let mut depth = 1_i32;
                let mut k = idx + 2;
                while k < toks.len() && depth > 0 {
                    match &toks[k] {
                        GqlTok::Punct("(") => depth += 1,
                        GqlTok::Punct(")") => depth -= 1,
                        GqlTok::Ident(arg)
                            if depth == 1 && toks.get(k + 1) == Some(&GqlTok::Punct(":")) =>
                        {
                            let wants_owner = (*call == "repository" && *arg == "owner")
                                || (matches!(*call, "organization" | "repositoryOwner" | "user")
                                    && *arg == "login");
                            let wants_repo = *call == "repository" && *arg == "name";
                            if wants_owner {
                                match (toks.get(k + 2), toks.get(k + 3)) {
                                    (Some(GqlTok::Str(lit)), _) => {
                                        facts.literal_owners.push(lit.clone());
                                    }
                                    (Some(GqlTok::Punct("$")), Some(GqlTok::Ident(var))) => {
                                        if !facts.owner_vars.contains(var) {
                                            facts.owner_vars.push(var);
                                        }
                                    }
                                    _ => facts.ambiguous_owner = true,
                                }
                            } else if wants_repo {
                                match (toks.get(k + 2), toks.get(k + 3)) {
                                    (Some(GqlTok::Str(lit)), _) => {
                                        facts.literal_repos.push(lit.clone());
                                    }
                                    (Some(GqlTok::Punct("$")), Some(GqlTok::Ident(var)))
                                        if !facts.repo_vars.contains(var) =>
                                    {
                                        facts.repo_vars.push(var);
                                    }
                                    _ => {}
                                }
                            }
                        }
                        _ => {}
                    }
                    k += 1;
                }
            }
        }
        idx += 1;
    }
    Some(facts)
}

fn parse_graphql_read(rest: &[String]) -> Option<GraphqlRead<'_>> {
    let toks = tokenize_with(rest, |f| GRAPHQL_VALUED.contains(&f), |f| GRAPHQL_BOOLS.contains(&f))
        .ok()?;
    let paths: Vec<&str> = toks
        .iter()
        .filter_map(|t| if let Tok::Arg(a) = t { Some(*a) } else { None })
        .collect();
    if !matches!(paths.as_slice(), [p] if p.trim_start_matches('/') == "graphql") {
        return None;
    }
    let mut fields = Vec::new();
    let mut queries = Vec::new();
    for tok in &toks {
        match *tok {
            Tok::Flag("-q" | "--jq" | "-t" | "--template", Some(v))
                if v.to_ascii_lowercase().contains(VIEWER) =>
            {
                return None;
            }
            Tok::Flag("-X" | "--method", Some(m)) if !m.eq_ignore_ascii_case("POST") => {
                return None;
            }
            Tok::Flag(f @ ("-f" | "--raw-field" | "-F" | "--field"), Some(raw)) => {
                let typed = matches!(f, "-F" | "--field");
                let (key, val) = raw.split_once('=')?;
                // `-F key=@path` / `-F key=@-` reads disk or consumes stdin.
                if typed && val.starts_with('@') {
                    return None;
                }
                if key == "query" {
                    queries.push(val);
                } else {
                    fields.push(GraphqlField { typed, key, val });
                }
            }
            _ => {}
        }
    }
    let &[query_doc] = queries.as_slice() else {
        return None;
    };
    let query = analyze_graphql_query(query_doc)?;
    Some(GraphqlRead {
        toks,
        fields,
        query,
    })
}

fn valid_owner_part(s: &str) -> bool {
    !s.is_empty() && !s.contains('/') && valid_slug(&format!("{s}/repo"))
}

fn valid_repo_part(s: &str) -> bool {
    !s.is_empty() && !s.contains('/') && valid_slug(&format!("owner/{s}"))
}

fn normalize_var_key(key: &str) -> &str {
    key.strip_prefix("variables[")
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(key)
}

/// Resolve `(lowercased_owner, optional_owner_repo)` for a read-only
/// `gh api graphql` call (#18048). Returns `None` whenever no owner can be
/// established or any two sources (`-f/-F` variables, inline query literals,
/// `-R`/`--repo`, `GH_REPO`, or the checkout's `origin`) disagree.
fn graphql_target(
    gql: &GraphqlRead<'_>,
    gh_repo: Option<&str>,
    remote: impl FnOnce() -> Option<String>,
) -> Option<(String, Option<String>)> {
    if gql.query.ambiguous_owner {
        return None;
    }

    let mut explicit_owners: Vec<String> = Vec::new();
    let mut explicit_slugs: Vec<String> = Vec::new();
    let mut repo_names: Vec<String> = Vec::new();
    let mut needs_context = false;

    let mut has_repo_flag = false;
    for tok in &gql.toks {
        if let Tok::Flag("-R" | "--repo", Some(v)) = *tok {
            has_repo_flag = true;
            let slug = github_slug(v)?;
            let owner = crate::credential_preflight::owner_of_nwo(slug);
            explicit_owners.push(owner.to_string());
            explicit_slugs.push(slug.to_string());
        }
    }

    for &var in &gql.query.owner_vars {
        if !gql.fields.iter().any(|f| normalize_var_key(f.key) == var) {
            return None;
        }
    }

    for field in &gql.fields {
        let key = normalize_var_key(field.key);
        let is_owner = matches!(key, "owner" | "org") || gql.query.owner_vars.contains(&key);
        let is_repo = matches!(key, "repo" | "name") || gql.query.repo_vars.contains(&key);
        if is_owner {
            if field.typed && field.val == "{owner}" {
                needs_context = true;
            } else if valid_owner_part(field.val) {
                explicit_owners.push(field.val.to_string());
            } else {
                return None;
            }
        } else if is_repo {
            if field.typed && field.val == "{repo}" {
                needs_context = true;
            } else if field.val.contains('/') {
                let slug = github_slug(field.val)?;
                let owner = crate::credential_preflight::owner_of_nwo(slug);
                explicit_owners.push(owner.to_string());
                explicit_slugs.push(slug.to_string());
            } else if valid_repo_part(field.val) {
                repo_names.push(field.val.to_string());
            } else {
                return None;
            }
        }
    }

    for lit in &gql.query.literal_owners {
        if !valid_owner_part(lit) {
            return None;
        }
        explicit_owners.push(lit.clone());
    }
    for lit in &gql.query.literal_repos {
        if !valid_repo_part(lit) {
            return None;
        }
        repo_names.push(lit.clone());
    }

    if let Some(first) = explicit_owners.first() {
        if explicit_owners
            .iter()
            .any(|o| !o.eq_ignore_ascii_case(first))
        {
            return None;
        }
    }

    // Without at least one owner anchor on the command itself (`-R`, `-f/-F`
    // owner/repo, `{owner}`/`{repo}` placeholder, or inline `repository` /
    // `organization` / `repositoryOwner` / `user`), `/graphql` sends no
    // implicit repository context to GitHub, so never invent an owner from
    // `cwd` alone (e.g. `{ node(id: "...") { id } }`).
    if explicit_owners.is_empty() && !needs_context {
        return None;
    }

    // Consult ambient repo context (`GH_REPO`, else `cwd` `origin`) when `-R`
    // was not given, and require unanimity between explicit fields/literals
    // and ambient context so a cross-org query never 404s on this checkout's
    // gateway profile.
    let mut context_slug: Option<String> = None;
    if !has_repo_flag {
        if let Some(r) = gh_repo.filter(|r| !r.is_empty()) {
            let slug = github_slug(r)?;
            let owner = crate::credential_preflight::owner_of_nwo(slug);
            explicit_owners.push(owner.to_string());
            context_slug = Some(slug.to_string());
        } else if let Some(slug) = remote() {
            let owner = crate::credential_preflight::owner_of_nwo(&slug);
            explicit_owners.push(owner.to_string());
            context_slug = Some(slug);
        }
    }

    if needs_context && !has_repo_flag && context_slug.is_none() {
        return None;
    }

    let first_owner = explicit_owners.first()?;
    if explicit_owners
        .iter()
        .any(|o| !o.eq_ignore_ascii_case(first_owner))
    {
        return None;
    }
    let lower_owner = first_owner.to_ascii_lowercase();
    if lower_owner.is_empty() {
        return None;
    }

    // Determine the single target `owner/repo` when unambiguous (so a reader
    // App can also serve it behind the owner-scoped gateway).
    let mut candidate_repos: Vec<String> = explicit_slugs;
    for r in &repo_names {
        candidate_repos.push(format!("{first_owner}/{r}"));
    }
    let full_repo = if let Some(first_repo) = candidate_repos.first() {
        candidate_repos
            .iter()
            .all(|r| r.eq_ignore_ascii_case(first_repo))
            .then(|| first_repo.clone())
    } else {
        context_slug
    };

    Some((lower_owner, full_repo))
}

/// Whether a search is confined to one repo it names itself. `gh search`
/// never falls back to the checkout, and it answers with whatever the
/// credential can see: a wider search on a gateway or a reader could come
/// back short with no error, so only this one leaves the session. The value
/// goes into the query as it is, so it has to be a plain slug.
fn one_repo_search(toks: &[Tok<'_>]) -> bool {
    let repos = toks.iter().filter_map(|t| match t {
        Tok::Flag("-R" | "--repo", v) => *v,
        _ => None,
    });
    let scoped = toks.iter().any(|t| {
        matches!(t, Tok::Arg(a) if {
            let a = a.to_ascii_lowercase();
            SEARCH_SCOPE.iter().any(|q| a.contains(q))
        })
    });
    !scoped && matches!(repos.collect::<Vec<_>>().as_slice(), [r] if valid_slug(r))
}

/// The `owner/repo` of a `-R`/`--repo`/`GH_REPO` value in gh's
/// `[HOST/]OWNER/REPO` form, when the host is github.com. `None` for
/// another host, a URL or anything that is not a slug.
#[must_use]
pub fn github_slug(value: &str) -> Option<&str> {
    let slug = value.strip_prefix("github.com/").unwrap_or(value);
    valid_slug(slug).then_some(slug)
}

/// `https://github.com/<o>/<r>/…` → `o/r`; any other URL is `Err`.
fn url_repo(url: &str) -> Result<String, ()> {
    let rest = url.strip_prefix("https://github.com/").ok_or(())?;
    let mut parts = rest.split(['/', '?', '#']);
    let slug = format!("{}/{}", parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    if valid_slug(&slug) {
        Ok(slug)
    } else {
        Err(())
    }
}

/// The `owner/repo` a read names on its own argv, `Ok(None)` when it names
/// none (gh then uses `GH_REPO` or the checkout). Only `-R`/`--repo` values
/// (the last one wins, as in gh), positional URLs, a `repo view` slug and a
/// `repos/<o>/<r>` API path count; a value of another flag (`--search`,
/// `--jq`, …) is never read as a URL. `Err` for anything ambiguous: a
/// non-slug `-R`, a URL on another host, or two sources that disagree.
fn argv_repo(args: &[String]) -> Result<Option<String>, ()> {
    let (cmd, toks) = parse(args).ok_or(())?;
    let mut named: Vec<String> = Vec::new();
    if let Some(v) = toks.iter().rev().find_map(|t| match t {
        Tok::Flag("-R" | "--repo", v) => *v,
        _ => None,
    }) {
        named.push(github_slug(v).ok_or(())?.to_string());
    }
    let positionals = toks.iter().filter_map(|t| match t {
        // A search's words are query text, not a target.
        Tok::Arg(a) if cmd != "search" => Some(*a),
        _ => None,
    });
    for p in positionals {
        if p.contains("://") {
            named.push(url_repo(p)?);
        } else if cmd == "repo" {
            named.push(if valid_slug(p) {
                p.to_string()
            } else {
                return Err(());
            });
        } else if cmd == "api" {
            let path = p.trim_start_matches('/');
            let Some(rest) = path.strip_prefix("repos/") else {
                // `/user`, `orgs/…`, `rate_limit`: no repo, so no owner.
                return Err(());
            };
            let mut parts = rest.split(['/', '?']);
            let (o, r) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
            if o != "{owner}" {
                let slug = format!("{o}/{r}");
                named.push(if valid_slug(&slug) {
                    slug
                } else {
                    return Err(());
                });
            }
        }
    }
    let first = named.first().cloned();
    if named
        .iter()
        .any(|n| !n.eq_ignore_ascii_case(first.as_deref().unwrap_or("")))
    {
        return Err(());
    }
    Ok(first)
}

/// The `owner/repo` a read targets, if certain. `gh_repo` is `GH_REPO`;
/// `remote` is the checkout's implicit repo (asked last).
#[must_use]
pub fn target_repo(
    args: &[String],
    gh_repo: Option<&str>,
    remote: impl FnOnce() -> Option<String>,
) -> Option<String> {
    if args.first().is_some_and(|c| c == "api") {
        if let Some(gql) = parse_graphql_read(&args[1..]) {
            return graphql_target(&gql, gh_repo, remote).and_then(|(_, repo)| repo);
        }
    }
    match argv_repo(args) {
        Err(()) => None,
        Ok(Some(r)) => Some(r),
        Ok(None) => match gh_repo.filter(|r| !r.is_empty()) {
            Some(r) => github_slug(r).map(str::to_string),
            None => remote(),
        },
    }
}

/// The owner of the repo a read targets, if certain ([`target_repo`]).
#[must_use]
pub fn target_owner(
    args: &[String],
    gh_repo: Option<&str>,
    remote: impl FnOnce() -> Option<String>,
) -> Option<String> {
    if args.first().is_some_and(|c| c == "api") {
        if let Some(gql) = parse_graphql_read(&args[1..]) {
            return graphql_target(&gql, gh_repo, remote).map(|(owner, _)| owner);
        }
    }
    let repo = target_repo(args, gh_repo, remote)?;
    let owner = crate::credential_preflight::owner_of_nwo(&repo);
    (!owner.is_empty()).then(|| owner.to_ascii_lowercase())
}

/// How to run `args`, with the lookups injected: `gateway` maps an owner to
/// its live gateway profile, `reader` maps an `owner/repo` to a reader App's
/// directory. A read whose owner is not certain gets neither.
#[must_use]
pub fn plan(
    args: &[String],
    gh_repo: Option<&str>,
    remote: impl FnOnce() -> Option<String>,
    gateway: &dyn Fn(&str) -> Option<PathBuf>,
    reader: &dyn Fn(&str) -> Option<PathBuf>,
) -> FrontRoute {
    if !is_read(args) {
        return FrontRoute::default();
    }
    let read_only = FrontRoute {
        read: true,
        ..FrontRoute::default()
    };
    if args.first().is_some_and(|c| c == "api") {
        if let Some(gql) = parse_graphql_read(&args[1..]) {
            let Some((owner, repo)) = graphql_target(&gql, gh_repo, remote) else {
                return read_only;
            };
            return FrontRoute {
                gateway: gateway(&owner),
                reader: repo.as_deref().and_then(reader),
                read: true,
                pooled: true,
                owner: Some(owner),
            };
        }
    }
    let Some(repo) = target_repo(args, gh_repo, remote) else {
        return read_only;
    };
    let owner = crate::credential_preflight::owner_of_nwo(&repo).to_ascii_lowercase();
    if owner.is_empty() {
        return read_only;
    }
    FrontRoute {
        gateway: gateway(&owner),
        reader: reader(&repo),
        read: true,
        // The repo is certain, so a reader could have served it.
        pooled: true,
        owner: Some(owner),
    }
}

/// The rate-limit bucket a passthrough read spends, from the argv
/// classifier the ledger uses: graphql for `issue|pr|repo`, search, else
/// core.
#[must_use]
pub fn resource_of(raw: &[std::ffi::OsString]) -> crate::forge_bucket_book::Resource {
    use crate::forge_bucket_book::Resource;
    match crate::gh_invocation::accounting::static_pool(raw) {
        crate::forge_call_stats::Pool::Graphql => Resource::Graphql,
        crate::forge_call_stats::Pool::Search => Resource::Search,
        _ => Resource::Core,
    }
}

/// A reader App's `GH_CONFIG_DIR` for a classified read of `repo` (#12245):
/// the reader pool's answer for a gate read, the same router (and the same
/// trust check on a directory the front found in its environment) the
/// served reads use. `None` sends the read to the writer. Only [`plan`]'s
/// caller asks, and only for a read whose repo is certain.
#[must_use]
pub fn pool_reader(repo: &str, resource: crate::forge_bucket_book::Resource) -> Option<PathBuf> {
    let req = crate::forge_identity::RouteRequest::gate(repo, None, resource);
    match crate::forge_identity::route_read(&req, std::time::SystemTime::now()) {
        crate::forge_identity::RouteDecision::Reader { dir, .. } => Some(dir),
        _ => None,
    }
}

/// Whether a reader's failed answer is the reader's own refusal — coverage
/// (403/404, not accessible by integration), a refused token (401) or a
/// rate limit — so it is not taken as the answer: the read goes on to the
/// next in line and is finally shed, never run on the writer (#12394).
/// `http_status` is the response's status when `gh` printed headers; the
/// stderr's `HTTP <nnn>` otherwise.
#[must_use]
pub fn reader_refused(
    stderr: &str,
    http_status: Option<u16>,
    resource: crate::forge_bucket_book::Resource,
) -> bool {
    let status = http_status.or_else(|| crate::forge_gateway::outage::http_status_in(stderr));
    crate::forge_identity::classify_failure(stderr, status, None, resource).is_some()
}

#[cfg(test)]
#[path = "read_route_tests.rs"]
mod tests;
