//! Producer-edge redaction for `session.output` (#9764) — **redaction v3**.
//!
//! # Why the producer, when `ci.job.log` redacts at the gateway
//!
//! `ci.job.log` (#8825) is scrubbed by the collector because its source is a
//! GitHub Actions log the daemon fetches wholesale: there is no earlier point
//! where the text is in Loom's hands. `session.output` is the opposite shape.
//! Its text is selected line by line out of a live transcript by code in this
//! process, so the earliest point is *here* — and an operator who exports
//! straight to their own OTLP endpoint without Loom's collector in front of it
//! would otherwise have no redaction at all.
//!
//! The collector's `transform/session_output_redaction` stage applies the same
//! classes again at the gateway. That is deliberate defence in depth, not
//! redundancy: neither layer is permitted to be the only one.
//!
//! # What this is not
//!
//! This is a **secret scrubber over already-selected content**, not a content
//! filter. It is not what keeps prompts, thinking blocks, tool arguments and
//! raw tool results out of the feed — those never reach this function, because
//! the adapter never turns them into text (see
//! `observability::session_output::claude`). Relying on a regex to exclude a
//! whole content category would be the wrong boundary and is not how this
//! works.

use std::sync::OnceLock;

use regex::Regex;

/// The policy name stamped on every record
/// ([`SessionOutputRecord::redaction`](super::SessionOutputRecord::redaction)).
/// Bump this whenever a class is added or changed, so a consumer can tell
/// which rows were produced under which policy.
pub const POLICY: &str = "producer/v3";

/// One redaction class and its replacement, which may preserve captured text.
/// Reapplying the classes to their output must leave it unchanged.
struct Class {
    pattern: Regex,
    marker: &'static str,
}

/// Every secret class the gateway's `transform/session_output_redaction`
/// stage must scrub out of a `session.output` body
/// (`defaults/observability/collector/config.yaml`), in the order the
/// collector applies them. Mirrors `classes()` above, with consecutive
/// repeats (the two `github-token` patterns) collapsed — same convention as
/// `CI_LOG_SCRUB_CLASSES` (`telemetry::ci`).
///
/// **This list is the reviewable source of truth.** A new class is added
/// here, to `classes()` above, and to the collector config in the same PR —
/// the contract test
/// (`collector_fanout::gateway_scrubs_exactly_the_declared_session_output_classes`)
/// fails if the gateway and this list ever disagree, in either direction.
pub const SESSION_OUTPUT_SCRUB_CLASSES: &[&str] = &[
    "authorization",
    "url-userinfo",
    "bearer-token",
    "github-token",
    "anthropic-key",
    "api-key",
    "aws-access-key-id",
    "aws-secret-access-key",
    "jwt",
    "azure-sas",
    "signed-url",
    "ssm-path",
    "credential",
    "email",
    "private-key",
];

fn classes() -> &'static [Class] {
    static CLASSES: OnceLock<Vec<Class>> = OnceLock::new();
    CLASSES.get_or_init(|| {
        // Specific token shapes precede the generic credential class so the
        // exported marker identifies the kind of secret where possible.
        let specs: &[(&str, &str)] = &[
            (r#"(?i)authorization["' ]*[:=][^\n]*"#, "[REDACTED:authorization]"),
            // Match only the authority. A v1 producer may have replaced a
            // token within the username with a marker that contains a colon.
            // Preserve it as part of the username. Replacing an already
            // masked password writes the same marker on a second pass.
            // The password may hold a literal `@` (#17544). Its class admits
            // `@` and is greedy, so the match runs to the *last* `@` of the
            // authority — where a URL parser ends the userinfo — and the host
            // after it is left alone. Stopping at the first `@` exported `KE`
            // of `u:FA@KE@localhost`, or let `email` take `KE@db.example.com`
            // for an address, host included.
            // "Last" is bounded by the URL. A pathless URL has no `/` to end
            // its authority, so in `'redis://u:pw@host:6379','@tag'` a plain
            // greedy class ran through the closing quote to the tag's `@` and
            // the tag replaced the host. Three readings, first match wins:
            // 1. A URL opened by `'` or a backtick is read up to the next
            //    quote character, whatever the neighbouring value holds.
            // 2. Otherwise the userinfo ends at the last `@` that does not
            //    directly follow `,`, `'` or a backtick: such an `@` starts
            //    the next value (`,@tag`), it does not end a password. An
            //    `@` further into the neighbour (`,ops@host`) is not told
            //    apart from password text, and is redacted as password.
            // 3. Otherwise the last `@`, so a password that ends in one of
            //    those characters is still redacted rather than exported.
            // Stopping at the first of those characters instead would keep
            // more hosts and export `ss,word` of `u:p@ss,word@host`. What
            // reading 2 gives up is a password that holds an `@` and also
            // ends in one of them (`u:p@ss,@host` keeps `ss,`): that text
            // has the shape of `u:pw@host,@tag`, where the host must stay.
            // Exactly one of the two prefix groups takes part in a match.
            (
                r#"(?i)(?:(['`][a-z][a-z0-9+.-]*://(?:[^\s/:@?#"<>\[\]'`]|\[REDACTED:[a-z0-9-]+\])*:)[^\s/?#"<>'`]+|([a-z][a-z0-9+.-]*://(?:[^\s/:@?#"<>\[\]]|\[REDACTED:[a-z0-9-]+\])*:)(?:[^\s/?#"<>]*[^\s/?#"<>,'`]|[^\s/?#"<>]+))@"#,
                "${1}${2}[REDACTED:url-userinfo]@",
            ),
            (r"(?i)bearer\s+[A-Za-z0-9._~+/-]{16,}=*", "[REDACTED:bearer-token]"),
            (r"(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}", "[REDACTED:github-token]"),
            (r"github_pat_[A-Za-z0-9_]{20,}", "[REDACTED:github-token]"),
            (r"sk-ant-[A-Za-z0-9_-]{16,}", "[REDACTED:anthropic-key]"),
            (
                r#"(?i)(?:api[_-]?key|apikey|secret[_-]?key|access[_-]?token)["' ]*[:=]["' ]*sk-[A-Za-z0-9_-]{16,}"#,
                "[REDACTED:api-key]",
            ),
            (r"(?:AKIA|ASIA)[0-9A-Z]{16}", "[REDACTED:aws-access-key-id]"),
            (
                r#"(?i)(?:aws[_-]?secret[_-]?access[_-]?key|secret[_-]?access[_-]?key|secret[_-]?key)["']?\s*[:=]\s*["']?[A-Za-z0-9/+=]{40,}"#,
                "[REDACTED:aws-secret-access-key]",
            ),
            // The classes below were added (#5933, 2am) when `session.output`
            // gained an S3 path that bypasses the captain edge's
            // `transform/live-output`: the producer must carry that block's
            // pattern set, since nothing downstream scrubs those bytes.
            (
                r"eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{6,}",
                "[REDACTED:jwt]",
            ),
            (
                r#"(?i)(?:(?:\?|&)(?:sv|sr|sp|spr|st|se|sig|skoid|ske|skt|skv)=[^&\s"'()]*(?:&(?:sv|sr|sp|spr|st|se|sig|skoid|ske|skt|skv)=[^&\s"'()]*)*&(?:sig|skoid|ske|skt)=[^&\s"'()]*(?:&(?:sv|sr|sp|spr|st|se|sig|skoid|ske|skt|skv)=[^&\s"'()]*)*|(?:\?|&)(?:sig|skoid|ske|skt)=[^&\s"'()]*(?:&(?:sv|sr|sp|spr|st|se|sig|skoid|ske|skt|skv)=[^&\s"'()]*)+)"#,
                "[REDACTED:azure-sas]",
            ),
            (
                r#"(?i)https?://[^\s"'()]*?(?:[?&](?:x-amz-signature|signature|sig)=)[^\s"'()]*"#,
                "[REDACTED:signed-url]",
            ),
            (
                r#"(?:^|[\s"'=:;,(])(?:/harness-ops|/2am-logic)(?:/[A-Za-z0-9._*-]+)+"#,
                "[REDACTED:ssm-path]",
            ),
            // A URL-valued credential owns the whole URL, including IPv6
            // brackets, embedded markers and query parameters. Respect the
            // opening quote so an adjacent field survives the replacement.
            (
                r#"(?i)(?:password|passwd|secret|token|api[_-]?key)["' ]*[:=] *(?:'[a-z][a-z0-9+.-]*://[^\s']+|"?[a-z][a-z0-9+.-]*://[^\s"<>]+|["' ]*[^\s"'&\[]{6,})"#,
                "[REDACTED:credential]",
            ),
            // Not in the CI set, and specific to this kind: an agent session
            // routinely prints the operator's own address (git author, forge
            // account). A live feed on a shared dashboard should not.
            (
                r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}",
                "[REDACTED:email]",
            ),
            // A PEM private-key header is never legitimate feed content, and
            // the body that follows it is matched by nothing else here. The
            // first pattern takes the whole block, running to the end of the
            // text when the `END` line is missing (a chunk or a clipped
            // record can cut a key short); the second takes a stray header.
            (
                r"(?i)[^\n]*-----BEGIN[\t ]+(?:[A-Z0-9]+[\t ]+)*PRIVATE KEY-----(?s:.*?)(?:(?i:-----END[\t ]+(?:[A-Z0-9]+[\t ]+)*PRIVATE KEY-----)[^\n]*|\z)",
                "[REDACTED:private-key]",
            ),
            (
                r"(?i)-----BEGIN[\t ]+(?:[A-Z0-9]+[\t ]+)*PRIVATE KEY-----|-----END[\t ]+(?:[A-Z0-9]+[\t ]+)*PRIVATE KEY-----",
                "[REDACTED:private-key]",
            ),
        ];
        specs
            .iter()
            .filter_map(|(pattern, marker)| {
                // A pattern that fails to compile is a build-time bug, but a
                // panic here would take down a daemon over a telemetry
                // nicety. Log loudly and drop the class instead — the
                // `every_class_compiles` test is what actually prevents it.
                match Regex::new(pattern) {
                    Ok(pattern) => Some(Class { pattern, marker }),
                    Err(error) => {
                        log::error!("session.output: redaction class {pattern:?} failed to compile: {error}");
                        None
                    }
                }
            })
            .collect()
    })
}

/// Apply every redaction class to `text`.
#[must_use]
pub fn scrub(text: &str) -> String {
    let mut out = text.to_string();
    for class in classes() {
        // `Cow::into_owned` only allocates when the pattern matched.
        out = class.pattern.replace_all(&out, class.marker).into_owned();
    }
    out
}

/// [`scrub`], then clip to `max_chars` **characters** (not bytes, so the
/// result is never split mid-codepoint).
///
/// Returns `(body, truncated_bytes)`, where `truncated_bytes` counts the UTF-8
/// bytes of scrubbed text that were dropped — `0` when nothing was clipped. A
/// clipped body ends with an explicit `…[+N chars truncated]` suffix so a
/// reader of the body alone, without the attribute, still knows it is partial.
///
/// Scrub-then-clip, never clip-then-scrub: clipping first can cut a secret in
/// half, leaving a prefix that no longer matches any class and is exported
/// verbatim.
#[must_use]
pub fn scrub_bounded(text: &str, max_chars: usize) -> (String, u64) {
    let scrubbed = scrub(text);
    let total = scrubbed.chars().count();
    if total <= max_chars {
        return (scrubbed, 0);
    }
    let kept: String = scrubbed.chars().take(max_chars).collect();
    let dropped = scrubbed.len().saturating_sub(kept.len()) as u64;
    let dropped_chars = total - max_chars;
    (format!("{kept}…[+{dropped_chars} chars truncated]"), dropped)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn every_class_compiles() {
        // `classes()` drops a class that fails to compile rather than
        // panicking; this is the test that makes that degradation unreachable.
        assert_eq!(classes().len(), 17, "a class silently failed to compile");
    }

    #[test]
    fn the_policy_stamp_is_pinned_as_a_literal() {
        // The stamp is what a consumer keys on, so it moves only through a
        // deliberate edit here — `producer/v2` added `url-userinfo` (#17521),
        // `producer/v3` redacts a password through its last `@` (#17544).
        assert_eq!(POLICY, "producer/v3");
    }

    #[test]
    fn credential_shapes_never_survive() {
        for (secret, marker) in [
            ("ghp_abcdefghijklmnopqrstuvwxyz0123", "[REDACTED:github-token]"),
            ("github_pat_11ABCDEFG0abcdefghijklmnop", "[REDACTED:github-token]"),
            ("sk-ant-api03-abcdefghijklmnopqrstuvwxyz", "[REDACTED:anthropic-key]"),
            ("AKIAIOSFODNN7EXAMPLE", "[REDACTED:aws-access-key-id]"),
            (concat!("ASIA", "IOSFODNN7EXAMPLE"), "[REDACTED:aws-access-key-id]"),
            (
                "secret_key=wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
                "[REDACTED:aws-secret-access-key]",
            ),
            (
                "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dBjftJeZ4CVP",
                "[REDACTED:jwt]",
            ),
            (
                "https://bucket.s3.amazonaws.com/k?X-Amz-Signature=0123abcd&X-Amz-Date=1",
                "[REDACTED:signed-url]",
            ),
            ("/harness-ops/github/token", "[REDACTED:ssm-path]"),
            ("/2am-logic/prod/db_password", "[REDACTED:ssm-path]"),
            (
                "Authorization: Bearer abcdefghijklmnopqrstuvwxyz012345",
                "[REDACTED:authorization]",
            ),
            ("password: hunter2hunter2", "[REDACTED:credential]"),
            ("someone@example.com", "[REDACTED:email]"),
            ("postgres://u:pw123456@localhost:5432/db", "[REDACTED:url-userinfo]"),
            ("postgres://u:FA@KE@db.example.com:5432/db", "[REDACTED:url-userinfo]"),
        ] {
            let body = format!("I ran the command and got {secret} back");
            let scrubbed = scrub(&body);
            assert!(!scrubbed.contains(secret), "{secret} survived: {scrubbed}");
            assert!(scrubbed.contains(marker), "{secret} -> {scrubbed}");
        }
    }

    #[test]
    fn a_pem_private_key_block_is_removed_whole() {
        let body = "here it is:\n-----BEGIN RSA PRIVATE KEY-----\nMIIEow\nkey\n-----END RSA PRIVATE KEY-----\ndone";
        let scrubbed = scrub(body);
        assert!(!scrubbed.contains("MIIEow"));
        assert!(scrubbed.contains("[REDACTED:private-key]"));
        assert!(scrubbed.contains("done"));
    }

    #[test]
    fn an_unterminated_or_header_only_pem_block_is_removed_to_the_end() {
        let body = "log:\n-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXk\nmore key bytes";
        let scrubbed = scrub(body);
        assert!(!scrubbed.contains("b3Blbn"), "{scrubbed}");
        assert!(!scrubbed.contains("more key bytes"), "{scrubbed}");
        assert!(scrubbed.contains("log:"));
        let stray = scrub("tail -----END RSA PRIVATE KEY----- x");
        assert!(!stray.contains("-----END"), "{stray}");
    }

    #[test]
    fn an_azure_sas_query_string_is_removed_but_the_path_stays() {
        let scrubbed = scrub("see https://acct.blob.core.windows.net/c/b?sv=2022-11-02&sr=b&sig=abc%2Fdef%3D&se=2026-10-23 ok");
        assert!(!scrubbed.contains("sig=abc"), "{scrubbed}");
        assert!(scrubbed.contains("[REDACTED:azure-sas]"), "{scrubbed}");
        assert!(scrubbed.contains("acct.blob.core.windows.net/c/b"), "{scrubbed}");
    }

    #[test]
    fn the_stricter_union_of_the_edge_and_producer_floors_applies() {
        // The edge floors `github_pat_` at 22, the producer at 20: the
        // producer keeps the lower floor so neither's catch is lost.
        let scrubbed = scrub("x github_pat_abcdefghij0123456789 y");
        assert!(scrubbed.contains("[REDACTED:github-token]"), "{scrubbed}");
    }

    #[test]
    fn scrubbing_is_idempotent_and_never_re_redacts_a_marker() {
        let once = scrub("token: abcdefghijklmnop and ghp_abcdefghijklmnopqrstuvwxyz0123");
        let twice = scrub(&once);
        assert_eq!(once, twice);
    }

    #[test]
    fn ordinary_prose_is_untouched() {
        let body = "Reading builder.md, then running cargo check in the worktree.";
        assert_eq!(scrub(body), body);
    }

    #[test]
    fn a_url_password_is_redacted_whatever_the_host_shape() {
        // #17521. A single-label host gives `email` no dot to require, so the
        // password used to survive verbatim; a dotted host lost the password
        // and the host together, labelled as an email address.
        for url in [
            "postgres://u:pw123456@localhost:5432/db",
            "postgres://u:pw123456@localhost/db",
            "postgres://u:pw123456@db.example.com:5432/db",
            "postgres://u:pw123456@db.example.com/db",
        ] {
            let expected = url.replace("pw123456", "[REDACTED:url-userinfo]");
            assert_eq!(scrub(&format!("x {url} y")), format!("x {expected} y"));
        }
        assert_eq!(
            scrub("DATABASE_URL=postgres://loomu:PWFAKE99@localhost:5432/db"),
            "DATABASE_URL=postgres://loomu:[REDACTED:url-userinfo]@localhost:5432/db"
        );
        // Another scheme, an IPv6 host, a query string, and prose around it.
        assert_eq!(
            scrub("set MONGODB_URI=mongodb+srv://app:s3cret@[::1]:27017/db?tls=true now"),
            "set MONGODB_URI=mongodb+srv://app:[REDACTED:url-userinfo]@[::1]:27017/db?tls=true now"
        );
    }

    #[test]
    fn a_url_password_holding_an_at_sign_is_redacted_in_full() {
        // #17544. The first `@` of the password used to end the match, so
        // `KE` survived on a single-label host and took the host with it
        // under the email marker on a dotted one. The password runs to the
        // last `@` of the authority now, and a second pass changes nothing.
        for url in [
            "postgres://u:FA@KE@localhost:5432/db",
            "postgres://u:FA@KE@localhost/db",
            "postgres://u:FA@KE@db.example.com:5432/db",
            "postgres://u:FA@KE@db.example.com/db",
        ] {
            let expected = url.replace("FA@KE", "[REDACTED:url-userinfo]");
            assert_eq!(scrub(&format!("x {url} y")), format!("x {expected} y"));
            assert_eq!(scrub(&expected), expected);
        }
        // More than one `@`, and a host in IPv6 brackets after them.
        assert_eq!(
            scrub("postgres://u:FA@KE@PW@[::1]:5432/db"),
            "postgres://u:[REDACTED:url-userinfo]@[::1]:5432/db"
        );
    }

    #[test]
    fn the_last_at_sign_is_searched_for_inside_a_quoted_url_only() {
        // A pathless URL has nothing but its closing quote to end the
        // authority. The password must stop there: running on to the `@` of
        // the next list element put `nightly` where the host was.
        for password in ["FAKE", "FA@KE"] {
            let raw = format!("['redis://u:{password}@localhost:6379','@nightly']");
            let expected = "['redis://u:[REDACTED:url-userinfo]@localhost:6379','@nightly']";
            assert_eq!(scrub(&raw), expected, "{raw}");
            assert_eq!(scrub(expected), expected);
        }
        // A double quote already ended the password; it still does.
        assert_eq!(
            scrub(r#"["redis://u:FA@KE@localhost:6379","@nightly"]"#),
            r#"["redis://u:[REDACTED:url-userinfo]@localhost:6379","@nightly"]"#
        );
        // The quote bounds the username too, and a token marker inside it.
        assert_eq!(
            scrub("'https://[REDACTED:github-token]:pw123456@localhost','@nightly'"),
            "'https://[REDACTED:github-token]:[REDACTED:url-userinfo]@localhost','@nightly'"
        );
        // An apostrophe in an unquoted password is password text, with or
        // without an `@` after it.
        assert_eq!(
            scrub("postgres://o'n(e)il:p'ass(word):123@localhost/db"),
            "postgres://o'n(e)il:[REDACTED:url-userinfo]@localhost/db"
        );
        assert_eq!(
            scrub("postgres://u:p'a@ss@localhost/db"),
            "postgres://u:[REDACTED:url-userinfo]@localhost/db"
        );
        // Fail closed: a quoted URL whose password holds the quote character
        // has no userinfo inside the quotes, so the unquoted reading redacts it.
        let once = scrub("'postgres://u:p'w@localhost/db'");
        assert_eq!(once, "'postgres://u:[REDACTED:url-userinfo]@localhost/db'");
        assert_eq!(scrub(&once), once);
    }

    #[test]
    fn an_at_sign_in_the_next_value_does_not_end_the_userinfo() {
        for (raw, expected) in [
            // Backtick quotes, as markdown and a transcript write a URL.
            (
                "`postgres://u:FA@KE@localhost:6379`,`@nightly`",
                "`postgres://u:[REDACTED:url-userinfo]@localhost:6379`,`@nightly`",
            ),
            // Inside quotes the neighbour's `@` need not lead it.
            (
                "`redis://u:FAKE@localhost:6379`,`ops@nightly`",
                "`redis://u:[REDACTED:url-userinfo]@localhost:6379`,`ops@nightly`",
            ),
            (
                "'redis://u:FA@KE@localhost:6379','ops@nightly'",
                "'redis://u:[REDACTED:url-userinfo]@localhost:6379','ops@nightly'",
            ),
            // No quotes: an `@` directly after the comma starts the tag.
            (
                "redis://u:FAKE@localhost:6379,@nightly",
                "redis://u:[REDACTED:url-userinfo]@localhost:6379,@nightly",
            ),
            // An apostrophe in the username of a quoted URL.
            (
                "['postgres://o'u:pw1234@localhost','@tag']",
                "['postgres://o'u:[REDACTED:url-userinfo]@localhost','@tag']",
            ),
            // A v1 token marker for a username, and no opening quote.
            (
                "https://[REDACTED:github-token]:pw123456@localhost','@nightly'",
                "https://[REDACTED:github-token]:[REDACTED:url-userinfo]@localhost','@nightly'",
            ),
            // The quote character inside the password of a quoted URL.
            (
                "['postgres://u:p'w@localhost','@tag']",
                "['postgres://u:[REDACTED:url-userinfo]@localhost','@tag']",
            ),
        ] {
            assert_eq!(scrub(raw), expected, "{raw}");
            assert_eq!(scrub(expected), expected, "{expected}");
        }
    }

    #[test]
    fn a_delimiter_in_the_password_never_leaves_part_of_it_behind() {
        // Ending the password at the first `,`, `'` or backtick would keep
        // the host in more lists and export `ss,word` here. A password that
        // only ends in one of them falls through to the last `@`.
        for password in [
            "p@ss,word",
            "p@a'ss",
            "p@a`ss",
            "p'a@ss",
            "p,a@s`s'x",
            "pass,",
            "pass'",
            "pass`",
        ] {
            let raw = format!("x postgres://u:{password}@localhost:5432/db y");
            let expected = "x postgres://u:[REDACTED:url-userinfo]@localhost:5432/db y";
            assert_eq!(scrub(&raw), expected, "{raw}");
        }
    }

    #[test]
    fn a_scrubbed_url_is_stable_when_the_gateway_scrubs_it_again() {
        // The gateway re-applies every class to a body this producer already
        // scrubbed; the marker must not be taken for a password a second time.
        let once = scrub("x postgres://u:pw123456@db.example.com:5432/db y");
        assert_eq!(once, "x postgres://u:[REDACTED:url-userinfo]@db.example.com:5432/db y");
        assert_eq!(scrub(&once), once);
    }

    #[test]
    fn a_token_shaped_username_and_its_password_are_both_scrubbed() {
        let token = concat!("ghp_", "abcdefghijklmnopqrstuvwxyz012345");
        assert_eq!(
            scrub(&format!("https://{token}:hunter2hunter2@github.com/o/r")),
            "https://[REDACTED:github-token]:[REDACTED:url-userinfo]@github.com/o/r"
        );
    }

    #[test]
    fn a_plain_email_is_still_redacted_and_a_url_without_credentials_survives() {
        // Same fixture as the URL shapes above: the classes that neighbour
        // `url-userinfo` keep their own behaviour.
        assert_eq!(
            scrub("mail someone@example.com or read postgres://localhost:5432/db and postgres://u@localhost/db"),
            "mail [REDACTED:email] or read postgres://localhost:5432/db and postgres://u@localhost/db"
        );
        // A path may carry an `@` and a port; neither makes it a password.
        assert_eq!(
            scrub("https://git.example.com:443/@app/repo/pull/7"),
            "https://git.example.com:443/@app/repo/pull/7"
        );
    }

    #[test]
    fn bounding_reports_what_it_dropped_and_never_splits_a_codepoint() {
        let text = "é".repeat(50);
        let (body, dropped) = scrub_bounded(&text, 10);
        assert!(body.starts_with(&"é".repeat(10)));
        assert!(body.contains("[+40 chars truncated]"));
        // 40 dropped 2-byte chars.
        assert_eq!(dropped, 80);
        assert!(std::str::from_utf8(body.as_bytes()).is_ok());
    }

    #[test]
    fn nothing_is_reported_truncated_when_nothing_was() {
        let (body, dropped) = scrub_bounded("short", 100);
        assert_eq!(body, "short");
        assert_eq!(dropped, 0);
    }

    #[test]
    fn a_secret_straddling_the_bound_is_scrubbed_before_it_is_clipped() {
        // Clip-then-scrub would leave a live token prefix in the body. The
        // token sits past the bound, so only scrub-first removes it.
        let text = format!("{}ghp_abcdefghijklmnopqrstuvwxyz0123", "x".repeat(40));
        let (body, _) = scrub_bounded(&text, 45);
        assert!(!body.contains("ghp_"), "{body}");
    }
}
