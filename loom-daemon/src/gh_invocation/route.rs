//! The endpoint an `invoke github` span hit, as a template (#11407).
//!
//! `github.operation` names *why* a call was made; `github.route` names
//! *what* it hit, so the `api.rest` and `agent_gh_front` spend can be ranked
//! by endpoint. Three attributes, all read from argv:
//!
//! - `github.route`: for `gh api`, the path matched against [`ROUTE_TABLE`]
//!   (`/repos/{owner}/{repo}/pulls/{n}/reviews`), `/graphql` for GraphQL,
//!   [`ROUTE_UNKNOWN`] for a path the table lacks, [`ROUTE_OTHER_HOST`] for an
//!   absolute URL off `api.github.com` and [`ROUTE_NONE`] for no endpoint. A
//!   porcelain command (`gh pr list`) is [`ROUTE_PORCELAIN`]: it may send
//!   several requests, and `github.command` says which command it was.
//! - `http.request.method`: `gh api`'s method by gh's own rule, from a closed
//!   set; absent for porcelain.
//! - `github.command`: the command group (`pr view`, `api`, …). In the agent
//!   `gh` front it is the agent's own command ([`set_front_command`]), not the
//!   `gh api` the front sent for it.
//!
//! [`write_class`] (#17574) reads the same argv once more, with the site's
//! declared intent, for `github.write_class`: `content_creating` (a comment,
//! an issue, a PR or a review — what GitHub's secondary rate limit counts as
//! content creation), `other_write` (any other write) or `read`.
//!
//! The vocabulary and the matching rules are gh-shim's (2AMLogic/2am
//! `infra/ops/internal/ghquota/args.go`, runbook `github-quota.md`
//! §"Route, resource and target"), so the two sources join on `route`. The
//! content boundary is also gh-shim's: every span attribute is one of this
//! file's constants. Raw endpoints and flag values stay inside the process.

use super::AccessIntent;
use std::borrow::Cow;
use std::sync::OnceLock;

/// GraphQL, by either spelling of the endpoint.
pub const ROUTE_GRAPHQL: &str = "/graphql";
/// A path the table does not hold.
pub const ROUTE_UNKNOWN: &str = "(unknown)";
/// An absolute URL that is not on `api.github.com`.
pub const ROUTE_OTHER_HOST: &str = "(other-host)";
/// `gh api` with no endpoint (gh refuses it; nothing is sent).
pub const ROUTE_NONE: &str = "(none)";
/// A porcelain command, not `gh api`: see `github.command`.
pub const ROUTE_PORCELAIN: &str = "(porcelain)";

/// `github.command` for an argv with no positional, and for one whose first
/// positional is not a gh command.
pub const COMMAND_NONE: &str = "(none)";
pub const COMMAND_OTHER: &str = "other";

#[path = "route_table.rs"]
mod table;
use table::{
    API_BOOL_FLAGS, API_VALUE_FLAGS, GROUPS, LEAVES, METHODS, ROUTE_TABLE, VALUE_FLAGS, VERBS,
};

/// What a span records about the endpoint (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteFacts {
    pub route: &'static str,
    /// `gh api` only.
    pub method: Option<&'static str>,
    pub command: &'static str,
}

impl RouteFacts {
    /// The span attributes these facts set.
    #[must_use]
    pub fn attributes(&self) -> Vec<(&'static str, &'static str)> {
        let mut out = vec![
            ("github.route", self.route),
            ("github.command", self.command),
        ];
        if let Some(method) = self.method {
            out.push(("http.request.method", method));
        }
        out
    }
}

/// What the call `args` (a `gh` argv without the program) does to GitHub's
/// content (#17574), read from what is actually sent — never from the agent
/// `gh` front's command, which a front's own `gh api` read only serves.
///
/// - [`WriteClass::ContentCreating`] when the argv creates content
///   ([`creates_content`]), whatever was declared — it is what GitHub sees;
///   or when a declared write to `/graphql` is booked under an inventoried
///   creation (`forge_op`, [`CONTENT_FORGE_OPS`]): a mutation's route does
///   not say what it creates, its site's inventory row does.
/// - [`WriteClass::Read`] when the argv is a read shape the front already
///   recognizes ([`crate::agent_gh::read_route::is_read`]), even under a
///   blanket declared write (`loom-daemon forge pr view`).
/// - Otherwise the declaration: [`WriteClass::OtherWrite`] on a write,
///   [`WriteClass::Read`] on a read.
///
/// Telemetry only: nothing routes on this.
#[must_use]
pub fn write_class(args: &[String], intent: AccessIntent, forge_op: Option<&str>) -> WriteClass {
    if creates_content(args) {
        return WriteClass::ContentCreating;
    }
    match intent {
        AccessIntent::Write
            if forge_op.is_some_and(|op| CONTENT_FORGE_OPS.contains(&op))
                && classify(args).route == ROUTE_GRAPHQL =>
        {
            WriteClass::ContentCreating
        }
        AccessIntent::Write if crate::agent_gh::read_route::is_read(args) => WriteClass::Read,
        AccessIntent::Write => WriteClass::OtherWrite,
        AccessIntent::Read => WriteClass::Read,
    }
}

/// What a call does to GitHub's content: the closed `github.write_class`
/// vocabulary (#17574).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteClass {
    /// Creates content GitHub's secondary rate limit counts against a
    /// writer: a comment, an issue, a PR or a review.
    ContentCreating,
    /// Any other write: a label change, an edit, a close, a merge.
    OtherWrite,
    /// A read.
    Read,
}

impl WriteClass {
    /// The `github.write_class` attribute value.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ContentCreating => "content_creating",
            Self::OtherWrite => "other_write",
            Self::Read => "read",
        }
    }

    /// Every value, for vocabulary tests and docs.
    pub const ALL: [Self; 3] = [Self::ContentCreating, Self::OtherWrite, Self::Read];
}

/// The porcelain commands that create content, under every name gh accepts
/// (gh 2.108's only aliases here are `issue new` and `pr new`). `pr revert`
/// opens a revert PR. A verb is counted whole: `issue comment --edit-last`
/// is a comment command.
const CONTENT_COMMANDS: &[&str] = &[
    "issue comment",
    "issue create",
    "issue new",
    "pr comment",
    "pr create",
    "pr new",
    "pr revert",
    "pr review",
];

/// The commands that create content only when they leave a comment: gh's
/// closing and reopening comment (`-c` / `--comment`). Without one they are
/// a state change.
const COMMENT_OPTION_COMMANDS: &[&str] = &["issue close", "issue reopen", "pr close", "pr reopen"];

/// The comment option of [`COMMENT_OPTION_COMMANDS`]. Its presence is read,
/// never its value.
const COMMENT_OPTION_FLAGS: &[&str] = &["-c", "--comment"];

/// The `gh api` endpoints whose `POST` creates the same content: an issue, a
/// PR, an issue or PR comment, a review, an inline review comment, or a reply
/// to one. (`/pulls/{n}/reviews/{id}/comments` only lists a review's
/// comments: GitHub has no `POST` there.)
const CONTENT_ROUTES: &[&str] = &[
    "/repos/{owner}/{repo}/issues",
    "/repos/{owner}/{repo}/pulls",
    "/repos/{owner}/{repo}/issues/{n}/comments",
    "/repos/{owner}/{repo}/pulls/{n}/reviews",
    "/repos/{owner}/{repo}/pulls/{n}/comments",
    "/repos/{owner}/{repo}/pulls/{n}/comments/{id}/replies",
];

/// The inventoried forge operations (`defaults/forge/operations/*.toml`) that
/// create content: a `/graphql` write booked under one is counted as one.
const CONTENT_FORGE_OPS: &[&str] = &["comment.create", "issue.create", "pr.create"];

/// Whether the argv creates content: a porcelain command that does, a close
/// or reopen that leaves a comment, or — for `gh api` alone, by gh's own
/// method rule — a `POST` to an endpoint that does. A GraphQL mutation does
/// not qualify on its argv: `/graphql` does not say what it creates.
pub(crate) fn creates_content(args: &[String]) -> bool {
    let (pos, flags) = split(args);
    let command = command_of(&pos);
    if CONTENT_COMMANDS.contains(&command) {
        return true;
    }
    if COMMENT_OPTION_COMMANDS.contains(&command) {
        return flags
            .iter()
            .any(|f| COMMENT_OPTION_FLAGS.contains(&f.name.as_ref()));
    }
    let facts = classify(args);
    facts.command == "api" && facts.method == Some("POST") && CONTENT_ROUTES.contains(&facts.route)
}

/// The content a write's permit is asked for (#17578), as the budget's wire
/// token (`write_budget::Class::as_str`): the class of a content-creating
/// argv ([`write_class`]) — `proposal` for an issue creation, `verdict` for
/// everything else — and of a PR merge, which GitHub does not count as
/// content creation but which Loom charges like one (#17602 keeps it so):
/// the merge is a write by the same blocked identity, so it must pass the
/// hold and answer its grant, and charging it the verdict's permit keeps one
/// bucket and one ask on every path (the sanctioned orchestrator asks the
/// same class before its first forge write, `merge_pr/merge_exec.rs`). A
/// comment the merge flow leaves asks for its own permit, like any other.
/// `None` for a read, a label or body edit, a close, and a GraphQL mutation
/// no inventoried creation names.
#[must_use]
pub fn permit_class(
    args: &[String],
    intent: AccessIntent,
    forge_op: Option<&str>,
) -> Option<&'static str> {
    match write_class(args, intent, forge_op) {
        WriteClass::ContentCreating
            if writes_an_issue(args) || forge_op == Some("issue.create") =>
        {
            Some("proposal")
        }
        WriteClass::ContentCreating => Some("verdict"),
        WriteClass::OtherWrite if merges_a_pr(args) => Some("verdict"),
        WriteClass::OtherWrite | WriteClass::Read => None,
    }
}

/// The porcelain commands that create an issue.
const ISSUE_COMMANDS: &[&str] = &["issue create", "issue new"];

/// The one `gh api` route whose `POST` creates an issue.
const ISSUE_ROUTE: &str = "/repos/{owner}/{repo}/issues";

/// The `gh api` route that merges a PR (`PUT`).
const MERGE_ROUTE: &str = "/repos/{owner}/{repo}/pulls/{n}/merge";

/// Whether `args` creates an issue: the Architect, Hermit and Guide
/// proposals, filed as issues (the budget's `proposal` class).
#[must_use]
pub fn writes_an_issue(args: &[String]) -> bool {
    let (pos, _) = split(args);
    if ISSUE_COMMANDS.contains(&command_of(&pos)) {
        return true;
    }
    let facts = classify(args);
    facts.command == "api" && facts.method == Some("POST") && facts.route == ISSUE_ROUTE
}

/// Whether `args` merges a pull request: `gh pr merge`, or its `PUT`.
#[must_use]
pub fn merges_a_pr(args: &[String]) -> bool {
    let (pos, _) = split(args);
    if command_of(&pos) == "pr merge" {
        return true;
    }
    let facts = classify(args);
    facts.command == "api" && facts.method == Some("PUT") && facts.route == MERGE_ROUTE
}

pub(super) struct Flag<'a> {
    pub(super) name: Cow<'a, str>,
    pub(super) value: Option<&'a str>,
}

const API_FIELD_FLAGS: &[&str] = &["-f", "--raw-field", "-F", "--field"];

/// gh's argv as positionals and named flags (gh-shim's `splitArgs`). A
/// short-flag token is one flag, a flag with its value glued on (`-XPOST`,
/// `-X=POST`), or a cluster of boolean shorthands ending in either (`-iiXPOST`
/// is `-i -X POST`, pflag's rule); a cluster is walked so a flag bundled
/// behind the valueless `-i` is never lost (#16076).
fn split(args: &[impl AsRef<str>]) -> (Vec<&str>, Vec<Flag<'_>>) {
    // Boolean shorthands outside the shim's cross-command VALUE_FLAGS table.
    split_with(args, VALUE_FLAGS, &["-h", "-i", "-v", "-y"])
}

/// Only known boolean shorthands can introduce another flag in a cluster.
/// An unrecognized shorthand may have a value glued to it.
pub(super) fn split_with<'a>(
    args: &'a [impl AsRef<str>],
    value_flags: &[&str],
    bool_flags: &[&str],
) -> (Vec<&'a str>, Vec<Flag<'a>>) {
    let mut pos = Vec::new();
    let mut flags = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let tok = args[i].as_ref();
        i += 1;
        if tok == "--" {
            pos.extend(args[i..].iter().map(AsRef::as_ref));
            break;
        }
        if tok.len() < 2 || !tok.starts_with('-') {
            pos.push(tok);
            continue;
        }
        if tok.starts_with("--") {
            let (name, mut value) = tok
                .split_once('=')
                .map_or((tok, None), |(n, v)| (n, Some(v)));
            if value.is_none() && value_flags.contains(&name) && i < args.len() {
                value = Some(args[i].as_ref());
                i += 1;
            }
            flags.push(Flag {
                name: Cow::Borrowed(name),
                value,
            });
            continue;
        }
        let mut at = 1;
        while at < tok.len() {
            let c = tok.as_bytes()[at];
            if !c.is_ascii() {
                // Not a shorthand letter: the rest is no flag this table knows.
                flags.push(Flag {
                    name: Cow::Owned(format!("-{}", &tok[at..])),
                    value: None,
                });
                break;
            }
            let name: Cow<'_, str> = if at == 1 {
                Cow::Borrowed(&tok[..2])
            } else {
                Cow::Owned(format!("-{}", c as char))
            };
            let tail = &tok[at + 1..];
            let mut value = None;
            if value_flags.contains(&name.as_ref()) {
                if !tail.is_empty() {
                    value = Some(tail.strip_prefix('=').unwrap_or(tail));
                } else if i < args.len() {
                    value = Some(args[i].as_ref());
                    i += 1;
                }
                flags.push(Flag { name, value });
                break;
            }
            // A boolean shorthand may carry `=value` (`-i=false`): that ends
            // the token, so the value is never read as further shorthands.
            if let Some(v) = tail.strip_prefix('=') {
                flags.push(Flag {
                    name,
                    value: Some(v),
                });
                break;
            }
            let continues_cluster = bool_flags.contains(&name.as_ref());
            flags.push(Flag { name, value: None });
            if !continues_cluster {
                break;
            }
            at += 1;
        }
    }
    (pos, flags)
}

fn is_command_word(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=32).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// The command group of `pos`, as one of this file's constants.
fn command_of(pos: &[&str]) -> &'static str {
    let Some(first) = pos.first() else {
        return COMMAND_NONE;
    };
    if !is_command_word(first) {
        return COMMAND_OTHER;
    }
    if let Some(group) = GROUPS.iter().find(|g| **g == *first) {
        if let Some(verb) = pos.get(1) {
            let full = format!("{group} {verb}");
            if let Some(known) = VERBS.iter().find(|v| **v == full) {
                return known;
            }
        }
        return group;
    }
    LEAVES
        .iter()
        .find(|l| **l == *first)
        .copied()
        .unwrap_or(COMMAND_OTHER)
}

/// `gh api`'s method: `-X`/`--method` if given, else `POST` when any field
/// or `--input` is given, else `GET`. Anything outside the set is `_OTHER` (OTel semconv).
fn api_method(flags: &[Flag<'_>]) -> &'static str {
    let explicit = flags
        .iter()
        .rfind(|f| f.name == "-X" || f.name == "--method");
    if let Some(flag) = explicit {
        let Some(value) = flag.value else {
            return "_OTHER";
        };
        let upper = value.to_ascii_uppercase();
        return METHODS
            .iter()
            .find(|m| **m == upper)
            .copied()
            .unwrap_or("_OTHER");
    }
    if flags
        .iter()
        .any(|f| API_FIELD_FLAGS.contains(&f.name.as_ref()) || f.name == "--input")
    {
        "POST"
    } else {
        "GET"
    }
}

/// Request details for routing, call accounting and checking declared access intent.
pub(crate) struct ApiRequest<'a> {
    pub(super) endpoint: Option<&'a str>,
    pub(super) hostname: Option<&'a str>,
    pub(super) include: bool,
    /// Reader credentials are for github.com. A missing host is ambiguous too.
    pub(super) has_foreign_hostname: bool,
    pub(crate) method: &'static str,
    pub(crate) graphql: bool,
    pub(crate) query: Option<&'a str>,
}

/// Parse the same option forms as the facade's route and method telemetry.
pub(crate) fn api_request(args: &[impl AsRef<str>]) -> ApiRequest<'_> {
    let (pos, flags) = split_with(args, API_VALUE_FLAGS, API_BOOL_FLAGS);
    request_from_parts(pos.first().copied(), &flags)
}

/// Recognize `api` in a full gh argv. If options precede the command, they
/// must belong to `gh api`: in `--repo api pr diff`, `api` is a flag value.
pub(super) fn api_invocation(args: &[impl AsRef<str>]) -> Option<ApiRequest<'_>> {
    let (first, rest) = args.split_first()?;
    match first.as_ref() {
        "api" => Some(api_request(rest)),
        opt if opt != "--" && opt.starts_with('-') => {
            let (pos, flags) = split_with(args, API_VALUE_FLAGS, API_BOOL_FLAGS);
            let ["api", rest @ ..] = pos.as_slice() else {
                return None;
            };
            if flags.iter().any(|f| {
                !API_VALUE_FLAGS.contains(&f.name.as_ref())
                    && !API_BOOL_FLAGS.contains(&f.name.as_ref())
            }) {
                return None;
            }
            Some(request_from_parts(rest.first().copied(), &flags))
        }
        _ => None,
    }
}

fn request_from_parts<'a>(endpoint: Option<&'a str>, flags: &[Flag<'a>]) -> ApiRequest<'a> {
    let mut hosts = flags.iter().filter(|f| f.name == "--hostname");
    let hostname = hosts.clone().next_back().and_then(|f| f.value);
    let has_foreign_hostname = hosts.any(|f| {
        f.value
            .is_none_or(|h| !h.eq_ignore_ascii_case("github.com"))
    });
    let graphql = endpoint
        .and_then(endpoint_segments)
        .is_some_and(|segments| segments == ["graphql"]);
    let query = flags
        .iter()
        .filter(|flag| API_FIELD_FLAGS.contains(&flag.name.as_ref()))
        .filter_map(|flag| flag.value?.strip_prefix("query="))
        .next_back();
    ApiRequest {
        endpoint,
        hostname,
        include: flags
            .iter()
            .rfind(|f| matches!(f.name.as_ref(), "-i" | "--include"))
            .is_some_and(|f| {
                matches!(f.value, None | Some("1" | "t" | "T" | "TRUE" | "true" | "True"))
            }),
        has_foreign_hostname,
        method: api_method(flags),
        graphql,
        query,
    }
}

/// A `gh api` endpoint as path segments: `None` for an absolute URL off
/// `api.github.com`; the query and fragment dropped; an empty or malformed
/// path is no segments.
fn endpoint_segments(endpoint: &str) -> Option<Vec<&str>> {
    if endpoint == "graphql" {
        return Some(vec!["graphql"]);
    }
    let mut path = endpoint;
    if let Some((scheme, rest)) = endpoint.split_once("://") {
        let (host, rest_path) = rest.split_once('/').unwrap_or((rest, ""));
        let web = scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http");
        if !web || !host.eq_ignore_ascii_case("api.github.com") {
            return None;
        }
        path = rest_path;
    }
    let path = path.split(['?', '#']).next().unwrap_or("");
    let path = path.strip_prefix('/').unwrap_or(path);
    let path = path.trim_end_matches('/');
    if path.is_empty() {
        return Some(Vec::new());
    }
    let segs: Vec<&str> = path.split('/').collect();
    if segs.len() > 32 || segs.iter().any(|s| s.is_empty()) {
        return Some(Vec::new());
    }
    Some(segs)
}

struct Template {
    segs: Vec<&'static str>,
    greedy: bool,
    text: &'static str,
    literals: usize,
}

fn templates() -> &'static [Template] {
    static TEMPLATES: OnceLock<Vec<Template>> = OnceLock::new();
    TEMPLATES.get_or_init(|| {
        ROUTE_TABLE
            .iter()
            .map(|t| {
                let greedy = t.ends_with("+}");
                let trimmed: &'static str = if greedy {
                    Box::leak(format!("{}}}", &t[..t.len() - 2]).into_boxed_str())
                } else {
                    t
                };
                let segs: Vec<&'static str> = trimmed.split('/').collect();
                let literals = segs.iter().filter(|s| !s.starts_with('{')).count();
                Template {
                    text: Box::leak(format!("/{trimmed}").into_boxed_str()),
                    segs,
                    greedy,
                    literals,
                }
            })
            .collect()
    })
}

fn digits(s: &str, max_len: usize) -> bool {
    (1..=max_len).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

fn issue_number(s: &str) -> bool {
    digits(s, 10)
        && s.parse::<u64>()
            .is_ok_and(|n| (1..=i32::MAX as u64).contains(&n))
}

fn login(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=39).contains(&b.len())
        && b[0].is_ascii_alphanumeric()
        && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'-')
}

fn repo_name(s: &str) -> bool {
    (1..=100).contains(&s.len())
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
}

fn seg_match(tmpl: &str, seg: &str) -> bool {
    if !tmpl.starts_with('{') {
        return tmpl == seg;
    }
    match tmpl {
        "{n}" => issue_number(seg),
        "{id}" => digits(seg, 20),
        "{owner}" | "{org}" | "{username}" => login(seg) || seg == "{owner}" || seg == ":owner",
        "{repo}" => repo_name(seg) || seg == "{repo}" || seg == ":repo",
        _ => !seg.is_empty(),
    }
}

/// The most specific template the path fits (most literal segments, an exact
/// length over a greedy tail), or [`ROUTE_UNKNOWN`].
fn match_route(segs: &[&str]) -> &'static str {
    if segs == ["graphql"] {
        return ROUTE_GRAPHQL;
    }
    if segs.is_empty() {
        return ROUTE_UNKNOWN;
    }
    let mut best = ROUTE_UNKNOWN;
    let mut best_score: Option<usize> = None;
    for t in templates() {
        let fits_len = if t.greedy {
            segs.len() >= t.segs.len()
        } else {
            segs.len() == t.segs.len()
        };
        if !fits_len || !t.segs.iter().zip(segs).all(|(t, s)| seg_match(t, s)) {
            continue;
        }
        let score = t.literals * 2 + usize::from(!t.greedy);
        if best_score.is_none_or(|b| score > b) {
            best = t.text;
            best_score = Some(score);
        }
    }
    best
}

/// The endpoint facts of a `gh` argv (without the program).
#[must_use]
pub fn classify(args: &[String]) -> RouteFacts {
    let (pos, flags) = split(args);
    let command = command_of(&pos);
    if command != "api" {
        return RouteFacts {
            route: ROUTE_PORCELAIN,
            method: None,
            command,
        };
    }
    let method = Some(api_method(&flags));
    let route = match pos.get(1) {
        None => ROUTE_NONE,
        Some(endpoint) => endpoint_segments(endpoint).map_or(ROUTE_OTHER_HOST, |s| match_route(&s)),
    };
    RouteFacts {
        route,
        method,
        command,
    }
}

/// Every value [`classify`] can return as a route, for vocabulary checks.
#[must_use]
pub fn is_known_route(route: &str) -> bool {
    [
        ROUTE_GRAPHQL,
        ROUTE_UNKNOWN,
        ROUTE_OTHER_HOST,
        ROUTE_NONE,
        ROUTE_PORCELAIN,
    ]
    .contains(&route)
        || templates().iter().any(|t| t.text == route)
}

/// Record the command the agent `gh` front is serving, so the front's own
/// `gh api` reads are attributed to it (`pr view`, not `api`). Called once,
/// before the front sends anything.
pub fn set_front_command(args: &[String]) {
    let (pos, _) = split(args);
    let command = command_of(&pos);
    #[cfg(not(test))]
    {
        let _ = FRONT_COMMAND.set(command);
    }
    #[cfg(test)]
    TEST_FRONT_COMMAND.with(|c| c.set(Some(command)));
}

/// The agent's command when this process is the `gh` front.
#[must_use]
pub fn front_command() -> Option<&'static str> {
    #[cfg(not(test))]
    {
        FRONT_COMMAND.get().copied()
    }
    #[cfg(test)]
    {
        TEST_FRONT_COMMAND.with(std::cell::Cell::get)
    }
}

#[cfg(not(test))]
static FRONT_COMMAND: OnceLock<&'static str> = OnceLock::new();

#[cfg(test)]
thread_local! {
    static TEST_FRONT_COMMAND: std::cell::Cell<Option<&'static str>> =
        const { std::cell::Cell::new(None) };
}

/// Clear THIS test thread's front command.
#[cfg(test)]
pub(crate) fn clear_test_front_command() {
    TEST_FRONT_COMMAND.with(|c| c.set(None));
}

#[cfg(test)]
#[path = "route_tests.rs"]
mod tests;
