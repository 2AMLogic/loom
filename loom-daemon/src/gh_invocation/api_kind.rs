//! Which GitHub API surface a `gh` invocation uses — the `github.api` span
//! attribute (#10282).
//!
//! The classification is per *subcommand*, not per top-level command: `gh
//! release view` with no tag is a REST `GET /releases/latest` while `gh release
//! list` is GraphQL, and `gh search` is REST throughout. Only command shapes
//! whose protocol is known from the `gh` source are labelled `rest`/`graphql`;
//! a shape known to touch both (e.g. `gh release view <tag>`: REST by tag, then
//! a GraphQL draft-release fallback) is `mixed`, and anything unrecognised is
//! `unknown` — never a confident guess.

/// The closed `github.api` vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiKind {
    Rest,
    Graphql,
    /// Known to issue both REST and GraphQL requests.
    Mixed,
    /// Not classified — no claim is made either way.
    Unknown,
}

impl ApiKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ApiKind::Rest => "rest",
            ApiKind::Graphql => "graphql",
            ApiKind::Mixed => "mixed",
            ApiKind::Unknown => "unknown",
        }
    }

    /// Every value, for vocabulary tests and docs.
    pub const ALL: [ApiKind; 4] = [
        ApiKind::Rest,
        ApiKind::Graphql,
        ApiKind::Mixed,
        ApiKind::Unknown,
    ];
}

/// Flags (across the subcommands classified here) whose value is the next
/// argument, so it is not mistaken for a positional.
const VALUE_FLAGS: &[&str] = &[
    "-R",
    "--repo",
    "-q",
    "--jq",
    "-t",
    "--template",
    "--json",
    "-D",
    "--dir",
    "-O",
    "--output",
    "-p",
    "--pattern",
    "-A",
    "--archive",
    "-H",
    "--head",
    "-F",
    "--body-file",
    "--notes-file",
    "--field",
    "--raw-field",
    "--env-file",
    "-B",
    "-S",
    "-L",
    "-b",
];

// (group, verbs, valued shorthands, boolean shorthands). In particular,
// -w takes a workflow name in run list but can introduce a cluster in pr diff.
type Names = &'static [&'static str];
const SHORT_OPTIONS: &[(&str, Names, Names, Names)] = &[
    ("cache", &["delete"], &["-r"], &["-a"]),
    ("gpg-key", &["delete"], &[], &["-y"]),
    ("issue", &["comment"], &[], &["-e", "-w"]),
    ("issue", &["create", "new"], &["-T", "-a", "-l", "-m"], &["-e", "-w"]),
    ("issue", &["develop"], &["-n"], &["-c", "-l"]),
    ("issue", &["edit"], &["-m"], &[]),
    ("issue", &["list", "ls"], &["-a", "-l", "-m", "-s"], &["-w"]),
    ("issue", &["view"], &[], &["-c", "-w"]),
    ("label", &["clone"], &[], &["-f"]),
    ("label", &["create"], &["-c", "-d"], &["-f"]),
    ("label", &["list", "ls"], &[], &["-w"]),
    ("pr", &["checkout", "co"], &[], &["-f"]),
    ("pr", &["checks"], &["-i"], &["-w"]),
    ("pr", &["close"], &["-c"], &["-d"]),
    ("pr", &["comment"], &[], &["-e", "-w"]),
    (
        "pr",
        &["create", "new"],
        &["-T", "-a", "-l", "-m", "-r"],
        &["-d", "-e", "-f", "-w"],
    ),
    ("pr", &["diff"], &["-e"], &["-w"]),
    ("pr", &["edit"], &["-m"], &[]),
    ("pr", &["list", "ls"], &["-a", "-l", "-s"], &["-d", "-w"]),
    ("pr", &["merge"], &[], &["-d", "-m", "-r", "-s"]),
    ("pr", &["revert"], &[], &["-d"]),
    ("pr", &["review"], &[], &["-a", "-c", "-r"]),
    ("pr", &["status"], &[], &["-c"]),
    ("pr", &["view"], &[], &["-c", "-w"]),
    ("project", &["list", "view", "ls"], &[], &["-w"]),
    ("release", &["create", "new"], &["-n"], &["-d"]),
    ("release", &["delete", "delete-asset"], &[], &["-y"]),
    ("release", &["edit"], &["-n"], &[]),
    ("release", &["view"], &[], &["-w"]),
    ("repo", &["archive", "rename", "unarchive"], &[], &["-y"]),
    ("repo", &["create", "new"], &["-d", "-g", "-h", "-l", "-r", "-s"], &["-c"]),
    ("repo", &["list", "ls"], &["-l"], &[]),
    ("repo", &["set-default"], &[], &["-u", "-v"]),
    ("repo", &["view"], &[], &["-w"]),
    ("run", &["list", "ls"], &["-c", "-e", "-s", "-u", "-w"], &["-a"]),
    ("run", &["rerun"], &["-j"], &["-d"]),
    ("run", &["view"], &["-a", "-j"], &["-v", "-w"]),
    ("search", &["code", "commits", "issues", "prs", "repos"], &[], &["-w"]),
    ("secret", &["delete", "list", "ls"], &["-a", "-e", "-o"], &["-u"]),
    ("secret", &["set"], &["-a", "-e", "-f", "-o", "-r", "-v"], &["-u"]),
    ("ssh-key", &["delete"], &[], &["-y"]),
    ("variable", &["set"], &["-e", "-f", "-o", "-r", "-v"], &[]),
    ("workflow", &["list", "ls"], &[], &["-a"]),
    ("workflow", &["run"], &["-f", "-r"], &[]),
    ("workflow", &["view"], &["-r"], &["-w", "-y"]),
];

fn porcelain_positionals(args: &[String]) -> Vec<&str> {
    let (pos, flags) = super::route::split_with(args, VALUE_FLAGS, &[]);
    if !flags
        .iter()
        .any(|flag| flag.name.len() == 2 && !VALUE_FLAGS.contains(&flag.name.as_ref()))
    {
        return pos;
    }
    // Options can precede either command word. Confirm a candidate by
    // splitting the whole argv with that command's option arities.
    for &(group, verbs, extra_values, booleans) in SHORT_OPTIONS {
        if !args.iter().any(|arg| arg == group)
            || !args.iter().any(|arg| verbs.contains(&arg.as_str()))
        {
            continue;
        }
        let valued = [VALUE_FLAGS, extra_values].concat();
        let (scoped, options) = super::route::split_with(args, &valued, booleans);
        if matches!(scoped.as_slice(), [g, v, ..] if *g == group && verbs.contains(v))
            && options.iter().all(|flag| {
                flag.name.len() != 2
                    || valued.contains(&flag.name.as_ref())
                    || booleans.contains(&flag.name.as_ref())
            })
        {
            return scoped;
        }
    }
    pos
}

/// Classify a `gh` argument vector (without the `gh` program itself).
#[must_use]
pub fn classify(args: &[String]) -> ApiKind {
    if let Some(request) = super::route::api_invocation(args) {
        return if request.graphql {
            ApiKind::Graphql
        } else if request.endpoint.is_some() {
            ApiKind::Rest
        } else {
            ApiKind::Unknown
        };
    }
    let pos = porcelain_positionals(args);
    let sub = pos.get(1).copied();
    match pos.first().copied() {
        // Actions, settings and search families are REST-only in `gh`.
        Some(
            "run" | "workflow" | "cache" | "secret" | "variable" | "search" | "ssh-key" | "gpg-key",
        ) => ApiKind::Rest,
        // Projects (v2) exist only in GraphQL.
        Some("project") => ApiKind::Graphql,
        // `gh pr diff` fetches the diff over REST after a GraphQL lookup.
        Some("pr") if sub == Some("diff") => ApiKind::Mixed,
        Some("issue" | "pr") if sub.is_some() => ApiKind::Graphql,
        Some("release") => match (sub, pos.get(2)) {
            // `FetchLatestRelease`: REST GET /releases/latest.
            (Some("view" | "download"), None) => ApiKind::Rest,
            // `FetchRelease`: REST by tag, then a GraphQL draft fallback.
            (Some("view" | "download" | "edit" | "delete" | "upload"), Some(_)) => ApiKind::Mixed,
            (Some("list"), _) => ApiKind::Graphql,
            _ => ApiKind::Unknown,
        },
        Some("label") => match sub {
            Some("list") => ApiKind::Graphql,
            Some("create" | "edit" | "delete") => ApiKind::Rest,
            Some("clone") => ApiKind::Mixed,
            _ => ApiKind::Unknown,
        },
        Some("repo") => match sub {
            Some("view" | "list") => ApiKind::Graphql,
            // The remaining real `gh repo` subcommands mix REST and GraphQL;
            // a name `gh` does not have is `unknown`, not a guess.
            Some(
                "archive" | "unarchive" | "clone" | "create" | "delete" | "edit" | "fork"
                | "rename" | "sync" | "set-default" | "autolink" | "deploy-key" | "gitignore"
                | "license",
            ) => ApiKind::Mixed,
            _ => ApiKind::Unknown,
        },
        _ => ApiKind::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(args: &[&str]) -> &'static str {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        classify(&owned).as_str()
    }

    #[test]
    fn api_endpoint_decides_rest_vs_graphql() {
        assert_eq!(kind(&["api", "repos/acme/widgets/issues"]), "rest");
        assert_eq!(kind(&["api", "-X", "POST", "repos/acme/widgets/labels"]), "rest");
        for endpoint in ["graphql", "/graphql", "https://api.github.com/graphql"] {
            assert_eq!(kind(&["api", endpoint, "-f", "query=x"]), "graphql", "{endpoint}");
        }
        // A flag value equal to "graphql" is not the endpoint.
        assert_eq!(kind(&["api", "-H", "graphql", "repos/acme/w"]), "rest");
        assert_eq!(kind(&["api"]), "unknown");
    }

    #[test]
    fn api_options_may_precede_the_command() {
        assert_eq!(kind(&["--method", "GET", "api", "rate_limit"]), "rest");
        assert_eq!(kind(&["--hostname=github.com", "api", "graphql"]), "graphql");
        assert_eq!(kind(&["-H", "api", "api", "-q", "graphql", "/graphql"]), "graphql");
        assert_eq!(kind(&["--jq", "api", "pr", "list"]), "graphql");
        assert_eq!(kind(&["--repo", "api", "pr", "diff"]), "mixed");
        assert_eq!(kind(&["--dir", "api", "release", "download", "v1"]), "mixed");
        assert_eq!(kind(&["--hostname=github.com", "api"]), "unknown");
    }

    #[test]
    fn porcelain_option_values_before_the_command_or_verb_are_not_positionals() {
        for (args, expected) in [
            (&["-H", "main", "pr", "list"][..], "graphql"),
            (&["pr", "-H", "diff", "list"], "graphql"),
            (&["--field", "Status", "project", "item-list"], "graphql"),
            (&["-F", "notes.md", "release", "edit", "v1"], "mixed"),
            (&["release", "edit", "-F", "notes.md"], "unknown"),
            (&["-H", "main", "search", "prs"], "rest"),
            (&["-F", "api", "issue", "comment", "7"], "graphql"),
            (&["pr", "-F", "diff", "create"], "graphql"),
            (&["-f", "flag=yes", "workflow", "run"], "rest"),
            (&["-f", "-R", "workflow", "run"], "rest"),
            (&["--raw-field", "flag=yes", "workflow", "run"], "rest"),
            (&["-f", "values.env", "secret", "set"], "rest"),
            (&["-f", "pr", "variable", "set"], "rest"),
            (&["pr", "-f", "create"], "graphql"),
            (&["-f", "label", "clone", "owner/repo"], "mixed"),
        ] {
            assert_eq!(kind(args), expected, "{args:?}");
        }
    }

    /// Regression (#10344 review): these were labelled `graphql`.
    #[test]
    fn release_view_without_tag_is_rest() {
        assert_eq!(kind(&["release", "view"]), "rest");
        assert_eq!(kind(&["release", "view", "--json", "tagName", "-R", "acme/widgets"]), "rest");
        assert_eq!(
            kind(&[
                "release",
                "view",
                "--json",
                "tagName,assets",
                "-R",
                "a/b",
                "--jq",
                ".x"
            ]),
            "rest"
        );
        assert_eq!(kind(&["release", "download", "-R", "a/b", "-p", "*.tgz"]), "rest");
    }

    /// Regression (#10344 review): `gh search` is REST, never GraphQL.
    #[test]
    fn search_is_rest() {
        for sub in ["issues", "prs", "repos", "code", "commits"] {
            assert_eq!(kind(&["search", sub, "is:open", "--json", "number"]), "rest", "{sub}");
        }
    }

    #[test]
    fn dual_protocol_shapes_are_mixed_not_guessed() {
        assert_eq!(
            kind(&[
                "release",
                "view",
                "v1.2.3",
                "--json",
                "publishedAt",
                "-R",
                "a/b"
            ]),
            "mixed"
        );
        assert_eq!(kind(&["release", "upload", "v1", "x.tgz"]), "mixed");
        assert_eq!(kind(&["pr", "diff", "12"]), "mixed");
        assert_eq!(kind(&["repo", "edit", "--add-topic", "x"]), "mixed");
        assert_eq!(kind(&["label", "clone", "a/b"]), "mixed");
    }

    #[test]
    fn graphql_and_rest_porcelain() {
        assert_eq!(kind(&["pr", "list"]), "graphql");
        assert_eq!(kind(&["issue", "view", "7", "--json", "labels"]), "graphql");
        assert_eq!(kind(&["repo", "view", "--json", "nameWithOwner"]), "graphql");
        assert_eq!(kind(&["release", "list", "-R", "a/b"]), "graphql");
        assert_eq!(kind(&["project", "item-list", "1"]), "graphql");
        assert_eq!(kind(&["label", "list"]), "graphql");
        assert_eq!(kind(&["label", "create", "x"]), "rest");
        assert_eq!(kind(&["run", "list"]), "rest");
        assert_eq!(kind(&["workflow", "run", "ci.yml"]), "rest");
    }

    #[test]
    fn unrecognised_commands_are_unknown() {
        assert_eq!(kind(&[]), "unknown");
        assert_eq!(kind(&["status"]), "unknown");
        assert_eq!(kind(&["auth", "status"]), "unknown");
        assert_eq!(kind(&["release"]), "unknown");
        assert_eq!(kind(&["release", "create", "v1"]), "unknown");
        assert_eq!(kind(&["repo"]), "unknown");
        assert_eq!(kind(&["repo", "no-such-subcommand"]), "unknown");
    }

    /// Review of #15591: an attached short value must not consume the verb or tag.
    #[test]
    fn attached_short_values_keep_the_verb_and_tag() {
        for (args, expected) in [
            (&["-Bnext", "pr", "list"][..], "graphql"),
            (&["-Shelp", "issue", "list"], "graphql"),
            (&["-Shelp", "label", "list"], "graphql"),
            (&["-lSwift", "repo", "list", "2AMLogic"], "graphql"),
            (&["-e*.zip", "pr", "diff", "15591", "--name-only"], "mixed"),
            (&["-wlint", "run", "list"], "rest"),
            (&["-bnext", "repo", "view"], "graphql"),
            (&["-nnext", "release", "edit", "v1"], "mixed"),
            (&["pr", "-Bnext", "list"], "graphql"),
            (&["pr", "-e*.zip", "diff", "15591", "--name-only"], "mixed"),
            (&["issue", "-Shelp", "list"], "graphql"),
            (&["label", "-Shelp", "list"], "graphql"),
            (&["repo", "-lSwift", "list", "2AMLogic"], "graphql"),
            (&["release", "edit", "-nnext", "v1"], "mixed"),
            // Lost tag: with the tag consumed this would be `unknown`.
            (&["release", "edit", "-n", "notes", "v1"], "mixed"),
            (&["release", "edit", "-nnext"], "unknown"),
            // Spaced values and subcommand-specific meanings.
            (&["-n", "view", "release", "edit"], "unknown"),
            (&["release", "-n", "view", "edit", "v1"], "mixed"),
            (&["pr", "-e", "list", "diff"], "mixed"),
            (&["-w", "workflow.yml", "run", "list"], "rest"),
            (&["-a", "run", "list"], "rest"),
            // In a boolean cluster, -R still takes the following word.
            (&["-wR", "owner/repo", "pr", "diff", "7"], "mixed"),
            (&["-aR", "owner/repo", "run", "list"], "rest"),
            (&["release", "view", "-wR", "owner/repo"], "rest"),
            (&["pr", "-B", "next", "diff", "7"], "mixed"),
            (&["pr", "merge", "-m", "7"], "graphql"),
            (&["issue", "list", "-m", "v1"], "graphql"),
        ] {
            assert_eq!(kind(args), expected, "{args:?}");
        }
    }

    #[test]
    fn vocabulary_is_closed() {
        let names: Vec<_> = ApiKind::ALL.iter().map(|k| k.as_str()).collect();
        assert_eq!(names, ["rest", "graphql", "mixed", "unknown"]);
    }
}
