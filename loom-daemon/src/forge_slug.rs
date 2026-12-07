//! The one shared `owner/repo` slug validator (#13567), GitHub's owner rule
//! on top of it, and the one strict GitHub remote-URL parser (#16605).
//!
//! A slug is handed to `gh` and to API paths, so it must not be able to smuggle
//! a flag, a path or a host. Previously four hand-rolled validators answered
//! this with four different rules; this is the single canonical one.

/// Whether `slug` is a valid `owner/repo` slug: exactly one `/`; each segment
/// 1–100 bytes of `[A-Za-z0-9._-]`; the owner starts with neither `-` nor `.`;
/// the repo does not start with `-` and is not `.` or `..` (a leading `.` is
/// allowed on the repo half so `owner/.github` is accepted).
#[must_use]
pub fn valid_slug(slug: &str) -> bool {
    let mut parts = slug.split('/');
    let (Some(owner), Some(repo), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let chars_ok = |seg: &str| {
        (1..=100).contains(&seg.len())
            && seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    chars_ok(owner)
        && chars_ok(repo)
        && !owner.starts_with(['-', '.'])
        && !repo.starts_with('-')
        && repo != "."
        && repo != ".."
}

/// Whether `slug` is an `owner/repo` GitHub itself would accept: the shared
/// slug rule plus GitHub's stricter owner (login) rule
/// ([`crate::forge_bucket_book::valid_owner`]), for the callers that hand the
/// slug to GitHub rather than to another forge.
#[must_use]
pub fn valid_github_slug(slug: &str) -> bool {
    valid_slug(slug)
        && slug
            .split_once('/')
            .is_some_and(|(owner, _)| crate::forge_bucket_book::valid_owner(owner))
}

/// The `owner/repo` a GitHub remote URL names, or `None` for any other host
/// or shape: `git@<host>:<owner>/<repo>`, `ssh://[user@]<host>[:22]/…` and
/// `https://[user@]<host>[:443]/…`, each with an optional trailing `/` and
/// `.git`. The host is matched without regard to case; `http://`, any other
/// port, a query and a fragment are rejected, and so is a path that is not
/// one valid [`valid_slug`] *as written*: a URL parser folds `.` and `..`
/// segments, so `team/./project` would otherwise arrive as `team/project`.
#[must_use]
pub fn github_slug_from_url(url: &str, gh_host: &str) -> Option<String> {
    let url = url.trim();
    let parsed;
    let (host, path) = if let Some(rest) = url.strip_prefix("git@") {
        rest.split_once(':')?
    } else {
        let after_scheme = strip_scheme_ci(url, "https").or_else(|| strip_scheme_ci(url, "ssh"))?;
        parsed = reqwest::Url::parse(url).ok()?;
        // HTTPS parsing already folds its default port; SSH retains explicit :22.
        if !matches!((parsed.scheme(), parsed.port()), ("https", None) | ("ssh", None | Some(22)))
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return None;
        }
        let written = written_path(after_scheme)?;
        // The parser and the written text must agree on the path: a leading
        // slash run or a folded segment would otherwise read two components
        // where the parser sees one.
        if parsed.path().strip_prefix('/') != Some(written) {
            return None;
        }
        (parsed.host_str()?, written)
    };
    let path = path.strip_suffix('/').unwrap_or(path);
    let slug = path.strip_suffix(".git").unwrap_or(path);
    (host.eq_ignore_ascii_case(gh_host) && valid_slug(slug)).then(|| slug.to_owned())
}

/// `url` with its leading `<scheme>://` removed, the scheme compared without
/// regard to case (RFC 3986: schemes are case-insensitive).
fn strip_scheme_ci<'a>(url: &'a str, scheme: &str) -> Option<&'a str> {
    let n = scheme.len();
    let head = url.get(..n)?;
    (head.eq_ignore_ascii_case(scheme) && url[n..].starts_with("://")).then(|| &url[n + 3..])
}

/// Whether `url` is an `https://` URL (scheme compared without regard to case).
#[must_use]
pub fn is_https_url(url: &str) -> bool {
    strip_scheme_ci(url.trim(), "https").is_some()
}

/// The path of a URL as written: what follows the `/` that ends its authority,
/// ahead of any normalization. `None` when the authority is empty (a URL
/// parser skips a leading slash run before reading the host, so the host and
/// the path would come from two different readings). Empty when the authority
/// is ended by `\`, `?`, `#`, or end of string (WHATWG special schemes also
/// terminate the authority at `\`, so leaving `\` out would let
/// `https://github.com\@evil.example/o/r` read past the authority).
fn written_path(after_scheme: &str) -> Option<&str> {
    let end = after_scheme
        .find(['/', '\\', '?', '#'])
        .unwrap_or(after_scheme.len());
    if end == 0 {
        return None;
    }
    Some(after_scheme[end..].strip_prefix('/').unwrap_or(""))
}

#[cfg(test)]
mod tests {
    use super::{github_slug_from_url, valid_github_slug, valid_slug};

    #[test]
    fn slug_rule_is_table_driven() {
        let long = "a".repeat(101);
        let max = "a".repeat(100);
        for ok in [
            "o/r",
            "rjwalters/loom",
            "2AMLogic/2am",
            "a-b/c.d_e",
            "a.b-c_d/e.f",
            "acme/private",
            "owner/kicad-tools.git",
            "owner/.github",
            &format!("{max}/{max}"),
        ] {
            assert!(valid_slug(ok), "{ok:?} should be accepted");
        }
        for bad in [
            "",
            "o",
            "acme",
            "o/",
            "/r",
            "/",
            "a/b/c",
            "-a/b",
            ".a/b",
            "a/-b",
            "a/.",
            "a/..",
            "..",
            "./x",
            "a b/c",
            "a/lo om",
            "a/b;ls",
            "o/r?x",
            "github.com/o/r/x",
            "https://github.com/o/r",
            &format!("{long}/r"),
            &format!("o/{long}"),
        ] {
            assert!(!valid_slug(bad), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn github_slug_rule_adds_the_login_rule_on_the_owner() {
        for ok in ["o/r", "2AMLogic/2am", "Acme-1/w.i_k-i", "acme/.github"] {
            assert!(valid_github_slug(ok), "{ok} should be accepted");
        }
        // GitHub owners are `[A-Za-z0-9-]`, at most 39 bytes: `.`, `_` and a
        // 40-byte owner pass the shared rule and fail this one.
        let long = format!("{}/r", "a".repeat(40));
        for bad in [
            "a.b/r",
            "a_b/r",
            "-a/r",
            long.as_str(),
            "o/-r",
            "o/..",
            "a/b/c",
        ] {
            assert!(!valid_github_slug(bad), "{bad} should be rejected");
        }
    }

    #[test]
    fn github_slug_from_url_accepts_the_three_remote_forms() {
        for (url, slug) in [
            ("https://github.com/acme/widgets.git", "acme/widgets"),
            ("https://github.com/acme/widgets", "acme/widgets"),
            ("https://github.com/acme/widgets/", "acme/widgets"),
            ("https://alice@github.com/acme/widgets.git", "acme/widgets"),
            ("git@github.com:acme/widgets.git", "acme/widgets"),
            ("git@github.com:acme/widgets/", "acme/widgets"),
            ("ssh://git@github.com/acme/widgets.git", "acme/widgets"),
            ("ssh://git@github.com:22/acme/widgets.git", "acme/widgets"),
            ("\thttps://github.com/acme/widgets.git \n", "acme/widgets"),
            // A mixed-case host, the default port spelled out, a dotted repo.
            ("https://GitHub.com:443/team/.github.git", "team/.github"),
            ("ssh://git@GitHub.com:22/team/.github", "team/.github"),
            ("git@GitHub.com:team/.github.git", "team/.github"),
            // The scheme is case-insensitive.
            ("HTTPS://github.com/team/project", "team/project"),
            ("Ssh://git@github.com/team/project", "team/project"),
        ] {
            assert_eq!(github_slug_from_url(url, "github.com").as_deref(), Some(slug), "{url}");
        }
        assert_eq!(
            github_slug_from_url("https://ghe.example/o/r", "ghe.example").as_deref(),
            Some("o/r")
        );
    }

    #[test]
    fn github_slug_from_url_rejects_other_hosts_schemes_ports_and_shapes() {
        for url in [
            "",
            "garbage",
            "http://github.com/acme/widgets.git",
            "https:github.com/acme/widgets",
            "git://github.com/acme/widgets.git",
            "file:///srv/git/widgets",
            "git@gitlab.example.com:acme/widgets.git",
            "https://ghe.example/acme/widgets.git",
            "https://github.com@other.example/acme/widgets.git",
            "https://github.com:8443/acme/widgets.git",
            "ssh://git@github.com:2222/acme/widgets.git",
            "https://github.com/acme/widgets.git?mirror=1",
            "https://github.com/acme/widgets.git#frag",
            "https://github.com/acme",
            "https://github.com/acme/widgets/extra",
            "https://github.com/acme/-widgets",
            "https://github.com/acme/wi ki",
            "https://github.com//acme/widgets",
            "git@github.com:/acme/widgets.git",
            "https:///github.com/acme/widgets",
            "https:////github.com/acme/widgets",
            "ssh:///github.com/acme/widgets",
        ] {
            assert_eq!(github_slug_from_url(url, "github.com"), None, "{url}");
        }
    }

    /// A URL parser folds `.` and `..` path segments, so the slug is read from
    /// the path as written: `team/./project` must not arrive as `team/project`.
    #[test]
    fn github_slug_from_url_validates_the_path_before_normalization() {
        for url in [
            "https://github.com/team/./project",
            "https://github.com/team/project/.",
            "https://github.com/acme/../etc",
            "https://github.com/acme/%2e%2e/etc",
            "https://github.com/team/./project.git",
            "ssh://git@github.com/team/./project",
            // WHATWG special schemes also end the authority at `\`: the
            // parser sees host `github.com` while git resolves `evil.example`.
            r"https://github.com\@evil.example/o/r",
            r"https://github.com\team\project",
            r"ssh://git@github.com\@evil.example/o/r",
        ] {
            assert_eq!(github_slug_from_url(url, "github.com"), None, "{url}");
        }
        assert_eq!(
            github_slug_from_url("https://github.com/team/project", "github.com").as_deref(),
            Some("team/project")
        );
    }
}
