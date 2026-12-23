use super::*;

fn argv(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| (*s).to_string()).collect()
}

fn route(args: &[&str]) -> &'static str {
    classify(&argv(args)).route
}

fn method(args: &[&str]) -> Option<&'static str> {
    classify(&argv(args)).method
}

#[test]
fn rest_paths_become_templates_with_the_query_dropped() {
    for (endpoint, want) in [
        (
            "repos/acme/widgets/pulls/42/reviews?per_page=100",
            "/repos/{owner}/{repo}/pulls/{n}/reviews",
        ),
        ("/repos/acme/widgets/issues/7", "/repos/{owner}/{repo}/issues/{n}"),
        (
            "https://api.github.com/repos/acme/widgets/issues",
            "/repos/{owner}/{repo}/issues",
        ),
        (
            "repos/acme/widgets/commits/0123abcd/check-runs?per_page=100",
            "/repos/{owner}/{repo}/commits/{ref}/check-runs",
        ),
        ("repos/{owner}/{repo}/issues", "/repos/{owner}/{repo}/issues"),
        ("repos/:owner/:repo/pulls/3/files", "/repos/{owner}/{repo}/pulls/{n}/files"),
        (
            "repos/acme/widgets/actions/jobs/123456789/logs",
            "/repos/{owner}/{repo}/actions/jobs/{id}/logs",
        ),
        (
            "repos/acme/widgets/issues/42/labels/loom%3Ablocked",
            "/repos/{owner}/{repo}/issues/{n}/labels/{name}",
        ),
        ("rate_limit", "/rate_limit"),
    ] {
        assert_eq!(route(&["api", endpoint]), want, "{endpoint}");
    }
}

#[test]
fn a_greedy_tail_matches_slashes_and_an_exact_template_wins() {
    assert_eq!(
        route(&["api", "repos/acme/widgets/rules/branches/feature/issue-1"]),
        "/repos/{owner}/{repo}/rules/branches/{branch}"
    );
    assert_eq!(
        route(&["api", "repos/acme/widgets/compare/abc...def"]),
        "/repos/{owner}/{repo}/compare/{basehead}"
    );
    assert_eq!(
        route(&["api", "repos/acme/widgets/branches/main/protection"]),
        "/repos/{owner}/{repo}/branches/{branch}/protection"
    );
    assert_eq!(
        route(&[
            "api",
            "repos/acme/widgets/contents/.github/workflows/ci.yml?ref=abc"
        ]),
        "/repos/{owner}/{repo}/contents/{path}"
    );
}

#[test]
fn markers_for_graphql_unknown_other_host_and_no_endpoint() {
    assert_eq!(route(&["api", "graphql", "-f", "query=x"]), ROUTE_GRAPHQL);
    assert_eq!(route(&["api", "/graphql", "-f", "query=x"]), ROUTE_GRAPHQL);
    assert_eq!(route(&["api", "repos/acme/widgets/no-such-thing"]), ROUTE_UNKNOWN);
    // `{n}` is digits only; a non-number does not fit the issue template.
    assert_eq!(route(&["api", "repos/acme/widgets/issues/abc/comments"]), ROUTE_UNKNOWN);
    assert_eq!(route(&["api", "https://ghe.example.com/api/v3/repos/a/b"]), ROUTE_OTHER_HOST);
    assert_eq!(route(&["api", "--include"]), ROUTE_NONE);
}

#[test]
fn flag_values_are_never_read_as_the_endpoint() {
    let args = [
        "api",
        "--include",
        "-H",
        "If-None-Match: \"abc\"",
        "--jq",
        ".[]",
        "repos/acme/widgets/issues/1",
    ];
    assert_eq!(route(&args), "/repos/{owner}/{repo}/issues/{n}");
    assert_eq!(route(&["api", "-Xget", "repos/acme/widgets"]), "/repos/{owner}/{repo}");
}

#[test]
fn api_options_on_either_side_of_the_command_keep_their_order() {
    assert!(api_invocation(&["--", "api", "user"]).is_none());
    let request = api_invocation(&["-XPOST", "--include", "api", "-XGET", "user"])
        .expect("api command after options");
    assert_eq!(request.method, "GET");
    assert!(request.include);

    for args in [
        &["-q", "--include", "api", "user"][..],
        &["-i", "api", "user", "--include=false"],
        &["--silent", "api", "user", "--", "--include"],
    ] {
        let request = api_invocation(args).expect("api command after options");
        assert_eq!(request.endpoint, Some("user"));
        assert!(!request.include, "{args:?}");
    }
}

#[test]
fn the_method_follows_ghs_rule() {
    assert_eq!(method(&["api", "repos/a/b/issues"]), Some("GET"));
    assert_eq!(method(&["api", "-X", "patch", "repos/a/b/issues/1"]), Some("PATCH"));
    assert_eq!(method(&["api", "-XDELETE", "repos/a/b/issues/1/labels/x"]), Some("DELETE"));
    assert_eq!(method(&["api", "--method=put", "repos/a/b/issues/1/lock"]), Some("PUT"));
    assert_eq!(method(&["api", "repos/a/b/issues", "-f", "title=t"]), Some("POST"));
    assert_eq!(method(&["api", "graphql", "-fquery=x"]), Some("POST"));
    assert_eq!(method(&["api", "-X", "GET", "search/issues", "-f", "q=x"]), Some("GET"));
    assert_eq!(method(&["api", "-X", "BREW", "repos/a/b"]), Some("_OTHER"));
    assert_eq!(method(&["api", "repos/a/b", "-X"]), Some("_OTHER"));
}

#[test]
fn a_flag_bundled_behind_the_boolean_include_counts_as_itself() {
    // `gh api`'s `-i` takes no value, so `-iXPOST` is `-i -X POST` (#16076).
    for (args, want) in [
        (&["api", "-iXPOST", "repos/a/b/issues/1/comments"][..], Some("POST")),
        (&["api", "-iX", "POST", "repos/a/b/issues/1/comments"][..], Some("POST")),
        (&["api", "-iiXDELETE", "repos/a/b/issues/1/labels/x"][..], Some("DELETE")),
        (&["api", "-ifbody=x", "repos/a/b/issues/1/comments"][..], Some("POST")),
        (&["api", "-iFbody=@-", "repos/a/b/issues/1/comments"][..], Some("POST")),
        (&["api", "-if=body=x", "repos/a/b/issues/1/comments"][..], Some("POST")),
        (&["api", "-iX=PUT", "repos/a/b"][..], Some("PUT")),
        (&["api", "-iXGET", "repos/a/b"][..], Some("GET")),
        (&["api", "-iX", "GET", "repos/a/b"][..], Some("GET")),
        (&["api", "-i", "repos/a/b"][..], Some("GET")),
        (&["api", "-ii", "repos/a/b"][..], Some("GET")),
        (&["api", "-i=true", "repos/a/b"][..], Some("GET")),
        (&["api", "-i=false", "repos/a/b"][..], Some("GET")),
        // `-H` takes a value: `iXPOST` is the header, not `-i -X POST`.
        (&["api", "-HiXPOST", "repos/a/b"][..], Some("GET")),
    ] {
        assert_eq!(method(args), want, "{args:?}");
    }
    // The bundled document is the document, either way.
    assert_eq!(api_request(&["graphql", "-ifquery=mutation{x}"]).query, Some("mutation{x}"));
    assert_eq!(api_request(&["graphql", "-ifquery=query{x}"]).query, Some("query{x}"));
}

#[test]
fn a_bundled_flags_spaced_value_is_never_read_as_the_endpoint() {
    for args in [
        &["api", "-iX", "POST", "repos/a/b/issues/1"][..],
        &[
            "api",
            "-iH",
            "Accept: application/vnd.github.raw",
            "repos/a/b/issues/1",
        ][..],
        &["api", "-iHIf-None-Match: \"abc\"", "repos/a/b/issues/1"][..],
        &["api", "-iiq", ".state", "repos/a/b/issues/1"][..],
    ] {
        assert_eq!(route(args), "/repos/{owner}/{repo}/issues/{n}", "{args:?}");
    }
}

#[test]
fn a_non_ascii_shorthand_never_panics_the_split() {
    for tok in ["-ië", "-ë", "-i\u{1f600}XPOST", "-i\u{00e9}"] {
        let facts = classify(&argv(&["api", tok, "repos/a/b"]));
        assert_eq!(facts.method, Some("GET"), "{tok:?}");
        assert_eq!(facts.route, "/repos/{owner}/{repo}", "{tok:?}");
    }
}

#[test]
fn porcelain_records_its_command_and_no_method() {
    for (args, command) in [
        (&["pr", "view", "42", "--json", "statusCheckRollup"][..], "pr view"),
        (&["pr", "checks", "42"][..], "pr checks"),
        (&["issue", "view", "7", "-R", "acme/widgets"][..], "issue view"),
        (&["-R", "acme/widgets", "issue", "list", "--label", "x"][..], "issue list"),
        (&["pr", "frobnicate"][..], "pr"),
        (&["my-extension", "go"][..], "other"),
        (&["Weird"][..], "other"),
        (&[][..], "(none)"),
    ] {
        let facts = classify(&argv(args));
        assert_eq!(facts.command, command, "{args:?}");
        assert_eq!(facts.route, ROUTE_PORCELAIN, "{args:?}");
        assert_eq!(facts.method, None, "{args:?}");
    }
    assert_eq!(classify(&argv(&["api", "repos/a/b"])).command, "api");
}

/// #17574: every name in the content-creating tables is one the classifier
/// above can produce — a verb gh-shim names, a template `match_route` can
/// return — so a table edit that drifts from either fails here, not in the
/// content-creation budget's count.
#[test]
fn the_content_creating_tables_name_commands_and_routes_the_classifier_returns() {
    for command in CONTENT_COMMANDS.iter().chain(COMMENT_OPTION_COMMANDS) {
        assert!(VERBS.contains(command), "{command} is not a command gh-shim names");
        let words: Vec<String> = command.split(' ').map(str::to_string).collect();
        assert_eq!(classify(&words).command, *command);
    }
    for command in CONTENT_COMMANDS {
        let words: Vec<String> = command.split(' ').map(str::to_string).collect();
        assert_eq!(
            write_class(&words, AccessIntent::Read, None),
            WriteClass::ContentCreating,
            "{command}"
        );
    }
    for template in CONTENT_ROUTES {
        let path = template
            .replace("{owner}", "acme")
            .replace("{repo}", "widgets")
            .replace("{n}", "7")
            .replace("{id}", "99");
        let post = argv(&["api", "-X", "POST", path.as_str()]);
        assert_eq!(
            classify(&post).route,
            *template,
            "{template} is not a template match_route returns"
        );
        assert_eq!(
            write_class(&post, AccessIntent::Read, None),
            WriteClass::ContentCreating,
            "{template}"
        );
        // The same endpoint with another method creates nothing.
        let get = argv(&["api", path.as_str()]);
        assert_eq!(classify(&get).route, *template);
        assert_eq!(
            write_class(&argv(&["api", "-X", "PATCH", path.as_str()]), AccessIntent::Write, None),
            WriteClass::OtherWrite,
            "{template}"
        );
    }
}

/// #17574: every command shape that creates content on GitHub, under each
/// name gh accepts, is `content_creating`; the same commands without their
/// content — a close or reopen with no comment — and the other writes stay
/// `other_write`. A comment option is read by presence: its value never
/// matters and never leaves the classifier.
#[test]
fn every_content_creating_command_shape_and_alias_is_recognized() {
    use WriteClass::{ContentCreating, OtherWrite};
    for (args, want) in [
        (&["issue", "comment", "7", "--body", "x"][..], ContentCreating),
        (&["issue", "create", "--title", "t", "--body", "b"], ContentCreating),
        (&["issue", "new", "--title", "t"], ContentCreating),
        (&["pr", "comment", "7", "-b", "x"], ContentCreating),
        (&["pr", "create", "--title", "t"], ContentCreating),
        (&["pr", "new", "--title", "t"], ContentCreating),
        (&["pr", "revert", "7"], ContentCreating),
        (&["pr", "review", "7", "--approve"], ContentCreating),
        (&["pr", "review", "7", "--comment", "-b", "x"], ContentCreating),
        // A closing or reopening comment, every spelling of the option.
        (&["issue", "close", "7", "--comment", "done"], ContentCreating),
        (&["issue", "close", "7", "--comment=done"], ContentCreating),
        (&["issue", "close", "7", "-c", "done"], ContentCreating),
        (&["issue", "close", "7", "-cdone"], ContentCreating),
        (&["issue", "close", "7", "--reason", "completed", "-c", "x"], ContentCreating),
        (&["pr", "close", "7", "--comment", "superseded"], ContentCreating),
        (&["pr", "close", "7", "-c", "x", "--delete-branch"], ContentCreating),
        (&["issue", "reopen", "7", "-c", "x"], ContentCreating),
        (&["pr", "reopen", "7", "--comment", "x"], ContentCreating),
        (&["-R", "acme/widgets", "issue", "close", "7", "-c", "x"], ContentCreating),
        // The same commands with no comment: a state change.
        (&["issue", "close", "7"], OtherWrite),
        (&["issue", "close", "7", "--reason", "not planned"], OtherWrite),
        (&["pr", "close", "7", "--delete-branch"], OtherWrite),
        (&["issue", "reopen", "7"], OtherWrite),
        (&["pr", "reopen", "7"], OtherWrite),
        // Other writes: an edit, a label, a merge (its `--body` is the merge
        // commit's, not GitHub content).
        (&["issue", "edit", "7", "--add-label", "a"], OtherWrite),
        (&["pr", "edit", "7", "--body", "b"], OtherWrite),
        (&["pr", "merge", "7", "--squash", "--body", "b"], OtherWrite),
        (&["pr", "ready", "7"], OtherWrite),
        (&["issue", "lock", "7"], OtherWrite),
    ] {
        assert_eq!(write_class(&argv(args), AccessIntent::Write, None), want, "{args:?}");
    }
    // `-c` belongs to these commands only: elsewhere it is no comment.
    assert_eq!(
        write_class(&argv(&["issue", "edit", "7", "-c", "x"]), AccessIntent::Write, None),
        OtherWrite
    );
}

/// #17574: GitHub's inline review-comment create is `POST
/// /pulls/{n}/comments`; `/pulls/{n}/reviews/{id}/comments` only lists a
/// review's comments.
#[test]
fn the_review_comment_create_and_list_routes_are_classified_apart() {
    let create = argv(&["api", "-X", "POST", "repos/acme/widgets/pulls/7/comments"]);
    assert_eq!(classify(&create).route, "/repos/{owner}/{repo}/pulls/{n}/comments");
    assert_eq!(write_class(&create, AccessIntent::Write, None), WriteClass::ContentCreating);
    // Fields alone make it a `POST`, by gh's own rule.
    let fields = argv(&["api", "repos/acme/widgets/pulls/7/comments", "-f", "body=x"]);
    assert_eq!(write_class(&fields, AccessIntent::Write, None), WriteClass::ContentCreating);
    let list = argv(&["api", "repos/acme/widgets/pulls/7/reviews/99/comments"]);
    assert_eq!(classify(&list).route, "/repos/{owner}/{repo}/pulls/{n}/reviews/{id}/comments");
    assert_eq!(write_class(&list, AccessIntent::Read, None), WriteClass::Read);
    assert_eq!(
        write_class(
            &argv(&[
                "api",
                "-X",
                "POST",
                "repos/acme/widgets/pulls/7/reviews/99/comments"
            ]),
            AccessIntent::Write,
            None
        ),
        WriteClass::OtherWrite
    );
}

/// #17574: a read shape the front already recognizes is `read` whatever its
/// site declared — `loom-daemon forge` passes every porcelain command
/// through under one blanket declared write. Anything else follows the
/// declaration.
#[test]
fn a_read_shape_under_a_blanket_declared_write_is_a_read() {
    for args in [
        &["pr", "view", "7", "--json", "headRefOid"][..],
        &["issue", "list"],
        &["issue", "view", "7"],
        &["pr", "list", "--state", "open"],
        &["api", "repos/acme/widgets/issues/7/comments"],
    ] {
        assert_eq!(
            write_class(&argv(args), AccessIntent::Write, None),
            WriteClass::Read,
            "{args:?}"
        );
    }
    // Not a recognized read shape: the declaration stands.
    for args in [
        &["issue", "status"][..],
        &["api", "-X", "GET", "repos/acme/widgets"],
    ] {
        assert_eq!(
            write_class(&argv(args), AccessIntent::Write, None),
            WriteClass::OtherWrite,
            "{args:?}"
        );
    }
}

/// #17574: a `/graphql` write is counted by the inventoried operation its
/// site books it under (the #10025 `addComment` fallback books
/// `comment.create`); any other GraphQL write is `other_write`, and the
/// operation never makes a REST write or a read into a creation.
#[test]
fn a_graphql_write_booked_as_a_creation_is_content_creating() {
    let mutation = argv(&["api", "graphql", "--input", "/tmp/body.json"]);
    for op in CONTENT_FORGE_OPS {
        assert_eq!(
            write_class(&mutation, AccessIntent::Write, Some(op)),
            WriteClass::ContentCreating,
            "{op}"
        );
    }
    assert_eq!(
        write_class(&mutation, AccessIntent::Write, Some("issue.edit-labels")),
        WriteClass::OtherWrite
    );
    assert_eq!(write_class(&mutation, AccessIntent::Write, None), WriteClass::OtherWrite);
    assert_eq!(
        write_class(&mutation, AccessIntent::Read, Some("comment.create")),
        WriteClass::Read
    );
    assert_eq!(
        write_class(
            &argv(&["api", "-X", "PATCH", "repos/acme/widgets/issues/comments/9"]),
            AccessIntent::Write,
            Some("comment.create")
        ),
        WriteClass::OtherWrite
    );
}

#[test]
fn no_argument_value_ever_leaves_the_classifier() {
    let secret = "s3cr3t-owner";
    let cases: Vec<Vec<String>> = vec![
        argv(&[
            "api",
            &format!("repos/{secret}/{secret}/issues/99?q={secret}"),
        ]),
        argv(&["api", &format!("{secret}/{secret}")]),
        argv(&["api", &format!("https://{secret}.example/x")]),
        argv(&["api", "-X", secret, "repos/a/b"]),
        argv(&["pr", secret]),
        argv(&[secret]),
    ];
    for case in cases {
        let facts = classify(&case);
        assert!(is_known_route(facts.route), "{case:?} -> {}", facts.route);
        for (key, value) in facts.attributes() {
            assert!(!value.contains(secret), "{key}={value} leaked from {case:?}");
            assert!(!value.contains("99"), "{key}={value} leaked a number from {case:?}");
        }
    }
}

#[test]
fn the_front_command_is_the_agents_not_the_facades() {
    clear_test_front_command();
    assert_eq!(front_command(), None);
    set_front_command(&argv(&["pr", "view", "9", "--json", "statusCheckRollup"]));
    assert_eq!(front_command(), Some("pr view"));
    clear_test_front_command();
}

#[test]
fn every_template_is_well_formed() {
    for t in templates() {
        assert!(t.text.starts_with('/') && !t.text.contains('+'), "{}", t.text);
        assert!(is_known_route(t.text));
    }
}
