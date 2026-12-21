//! Verify the fetch endpoint before allowing checkout writes after an origin repair.

use std::path::Path;

use reqwest::Url;

use super::{classify, say, writable};
use crate::fleet_sync::checkout_ff::{git, host, Env, Level, Net, UNREACHABLE_STOP};

/// Parse only forge repository endpoints. A default SSH/HTTPS transport change
/// is harmless, but two non-default ports can serve different repositories.
fn endpoint(remote: &str) -> Option<Url> {
    if remote.contains(['?', '#', '\\'])
        || remote.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    if remote.starts_with('-') {
        return None;
    }
    let (url, path) = if let Some((_, rest)) = remote.split_once("://") {
        (Url::parse(remote).ok()?, rest.split_once('/')?.1)
    } else {
        let (host, path) = remote.split_once(':')?;
        if host.contains('/') {
            return None;
        }
        (Url::parse(&format!("ssh://{host}/{path}")).ok()?, path)
    };
    if !matches!(url.scheme(), "https" | "http" | "ssh" | "git" | "git+ssh")
        || url.host().is_none()
        || url.path().strip_prefix('/')? != path
    {
        return None;
    }
    let (owner, repo) = path.trim_end_matches('/').split_once('/')?;
    let name_ok = |s: &str| {
        !s.is_empty()
            && !s.starts_with(['.', '-'])
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    };
    (name_ok(owner) && name_ok(repo.strip_suffix(".git").unwrap_or(repo))).then_some(url)
}

fn repo(url: &Url) -> &str {
    let path = url.path().trim_end_matches('/');
    path.strip_suffix(".git").unwrap_or(path)
}

pub(in crate::fleet_sync::checkout_ff) fn origin_matches(actual: &str, expected: &str) -> bool {
    if actual == expected {
        return true;
    }
    let (Some(a), Some(b)) = (endpoint(actual), endpoint(expected)) else {
        return false;
    };
    let port = |u: &Url| match (u.scheme(), u.port()) {
        ("ssh" | "git+ssh", Some(22)) | ("git", Some(9418)) => None,
        (_, p) => p,
    };
    a.host_str()
        .zip(b.host_str())
        .is_some_and(|(x, y)| x.eq_ignore_ascii_case(y))
        && port(&a) == port(&b)
        && repo(&a).eq_ignore_ascii_case(repo(&b))
}

/// Roster values can enter Git argv and the spawn log. Only accept plain
/// forge endpoints, including the conventional SSH transport user.
pub(in crate::fleet_sync) fn canonical_origin_url(remote: &str) -> Option<String> {
    let remote = remote.trim();
    let url = endpoint(remote)?;
    if url.password().is_some()
        || !(url.username().is_empty()
            || (matches!(url.scheme(), "ssh" | "git+ssh") && url.username() == "git"))
    {
        return None;
    }
    Some(crate::fleet_sync::roster_clone::github_slug(remote).map_or_else(
        || remote.to_owned(),
        |slug| crate::fleet_sync::roster_clone::https_url(&slug),
    ))
}

/// A cached effective URL on the common path. A missing answer can also
/// mean a read timed out; only Git's explicit missing-remote exit means add.
fn effective(env: &Env<'_>, root: &Path) -> Result<Option<String>, &'static str> {
    let local = || env.bound(git::LOCAL_TIMEOUT);
    if let Some(url) =
        crate::git_utils::checkout_facts::checkout_origin_url("checkout_ff", root, local())
    {
        return Ok(Some(url));
    }
    let failed = "could not read the effective origin URL";
    let out = git::run(root, &[], &["remote", "get-url", "origin"], local()).map_err(|_| failed)?;
    match out.status.code() {
        Some(0) => Ok(Some(git::stdout(&out))),
        Some(2) => Ok(None),
        _ => Err(failed),
    }
}

/// A single-valued remote can be replaced without passing its old URL to
/// Git. For multiple URLs select only an unambiguous, credential-free first
/// value; leave every mirror and push URL in place.
fn set_url(
    env: &Env<'_>,
    root: &Path,
    expected: &str,
    remote_exists: bool,
) -> Result<(), &'static str> {
    const FAILED: &str = "could not update the local origin URL";
    let local = || env.bound(git::LOCAL_TIMEOUT);
    let read = git::run(
        root,
        &[],
        &[
            "config",
            "--local",
            "--null",
            "--get-all",
            "remote.origin.url",
        ],
        local(),
    )
    .map_err(|_| FAILED)?;
    let text = std::str::from_utf8(&read.stdout).map_err(|_| FAILED)?;
    let mut values = text.split_terminator('\0');
    let args = match (read.status.code(), values.next()) {
        (Some(1), None) if !remote_exists => vec!["remote", "add", "origin", expected],
        (Some(0), Some(first)) if values.clone().next().is_some() => {
            if values.any(|v| v == first) || !safe_git_argument(first) {
                return Err("origin has multiple URLs and its first value cannot be replaced unambiguously and safely");
            }
            vec![
                "config",
                "--local",
                "--fixed-value",
                "--replace-all",
                "remote.origin.url",
                expected,
                first,
            ]
        }
        (Some(1), None) | (Some(0), Some(_)) => vec!["remote", "set-url", "origin", expected],
        _ => return Err(FAILED),
    };
    git::ok(root, &args, local())
        .map(|_| ())
        .map_err(|_| FAILED)
}

fn safe_git_argument(url: &str) -> bool {
    canonical_origin_url(url).is_some()
        || (Path::new(url).is_absolute()
            && url
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-')))
}

pub(in crate::fleet_sync::checkout_ff) fn prepare(
    env: &Env<'_>,
    root: &Path,
    net: &mut Net,
) -> Result<(), &'static str> {
    let dot_git = root.join(".git");
    let common = if dot_git.is_dir() {
        dot_git
    } else if dot_git.is_file() {
        git::ok(
            root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            env.bound(git::LOCAL_TIMEOUT),
        )
        .map(std::path::PathBuf::from)
        .map_err(|_| "could not locate the shared Git directory")?
    } else {
        return Ok(());
    };
    // Persist across a failed fetch, an offline pass, and a daemon restart.
    // This empty marker contains no repository URL or credentials.
    let marker = common.join("loom-origin-fetch-pending");
    let pending = marker
        .try_exists()
        .map_err(|_| "could not read the origin verification marker")?;
    net.origin_repaired = pending;
    let Some(expected) = (env.expected_origin)(root) else {
        return if pending {
            Err("waiting for a live roster to verify the repaired origin")
        } else {
            Ok(())
        };
    };
    if !safe_git_argument(&expected) {
        return Err("registered origin is not a credential-free repository URL");
    }
    let matches = |url: &str| origin_matches(url, &expected);
    let actual = effective(env, root)?;
    let drifted = !actual.as_deref().is_some_and(matches);
    if !drifted && !pending {
        return Ok(());
    }
    net.origin_repaired = true;
    let hold = if classify::live_git(root) {
        None
    } else {
        writable(env, root)
    };
    let Some(_hold) = hold else {
        let why =
            "origin URL mismatch left alone: a write gate or live git process holds the checkout";
        net.self_heal_left
            .push(format!("{}: {why}", root.display()));
        return Err(why);
    };
    host::forget_remote_head(root);
    if drifted {
        if !pending {
            std::fs::File::create_new(&marker)
                .map_err(|_| "could not mark origin for verification")?;
        }
        if let Err(why) = set_url(env, root, &expected, actual.is_some()) {
            say(net, root, "repair-failed", Level::Warn, why.to_string());
            return Err(why);
        }
        if !effective(env, root)?.as_deref().is_some_and(matches) {
            let why =
                "the effective origin still differs from the registered endpoint after repair";
            say(net, root, "repair-failed", Level::Warn, why.to_string());
            return Err(why);
        }
        say(
            net,
            root,
            "origin-repaired",
            Level::Warn,
            "restored the registered origin URL".to_owned(),
        );
    }
    if env.network && !net.breaker_open {
        net.breaker_open = (env.breaker_open)();
    }
    if !env.network || net.misses >= UNREACHABLE_STOP || net.breaker_open {
        return Err("waiting to fetch the repaired origin before moving the checkout");
    }
    if crate::fetch_headroom::skip_reason(root).is_some() {
        net.low_disk += 1;
        return Err("insufficient disk space to fetch the repaired origin");
    }
    net.probes += 1;
    let branch =
        git::advertised_default_branch(root, env.bound(git::PROBE_TIMEOUT)).ok_or_else(|| {
            net.misses += 1;
            "could not resolve a usable default branch from the repaired origin"
        })?;
    net.fetches += 1;
    git::fetch(root, &branch, env.bound(git::FETCH_TIMEOUT)).map_err(|_| {
        net.misses += 1;
        "could not fetch the registered branch after origin repair"
    })?;
    net.misses = 0;
    let head = git::tracking_head(root, &branch, env.bound(git::LOCAL_TIMEOUT))
        .ok_or("could not read the fetched branch after origin repair")?;
    git::ok(
        root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            &git::tracking(&branch),
        ],
        env.bound(git::LOCAL_TIMEOUT),
    )
    .map_err(|_| "could not update origin/HEAD to the fetched default branch")?;
    std::fs::remove_file(marker).map_err(|_| "could not clear the origin verification marker")?;
    net.last_head = Some(head);
    Ok(())
}
