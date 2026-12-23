//! Tests for the `sandbox exec` grant list, digest and argument surface
//! (issue #17185) — the half that needs no kernel.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use super::*;
use crate::cli::whole_cli_parse::try_parse_cli;

fn inputs() -> GrantInputs {
    GrantInputs {
        worktree: PathBuf::from("/repo/.loom/worktrees/issue-7"),
        scratch: vec![PathBuf::from("/scratch/a"), PathBuf::from("/scratch/b")],
        cargo_target: Some(PathBuf::from("/repo/.loom/targets/t")),
        git_common_dir: Some(PathBuf::from("/repo/.git")),
        git_worktree_dir: Some(PathBuf::from("/repo/.git/worktrees/issue-7")),
        home: Some(PathBuf::from("/home/agent")),
        tmp: vec![PathBuf::from("/tmp"), PathBuf::from("/scratch/tmp")],
    }
}

/// `(path, access)` per grant, in order.
fn records(grants: &[Grant]) -> Vec<(String, Access)> {
    grants
        .iter()
        .map(|grant| (grant.path.display().to_string(), grant.access))
        .collect()
}

fn record(path: &str, access: Access) -> (String, Access) {
    (path.to_owned(), access)
}

#[test]
fn grant_list_is_read_everywhere_and_write_the_named_dirs() {
    use Access::{Read, Write};
    assert_eq!(
        records(&build_grants(&inputs())),
        vec![
            record("/", Read),
            record("/dev/full", Write),
            record("/dev/null", Write),
            record("/dev/tty", Write),
            record("/home/agent/.claude", Write),
            record("/home/agent/.codex", Write),
            record("/home/agent/.gemini", Write),
            record("/repo/.git/logs", Write),
            record("/repo/.git/objects", Write),
            record("/repo/.git/packed-refs", Write),
            record("/repo/.git/refs", Write),
            record("/repo/.git/worktrees/issue-7", Write),
            record("/repo/.loom/targets/t", Write),
            record("/repo/.loom/worktrees/issue-7", Write),
            record("/scratch/a", Write),
            record("/scratch/b", Write),
            record("/scratch/tmp", Write),
            record("/tmp", Write),
        ]
    );
}

#[test]
fn grant_list_leaves_the_rest_read_only() {
    let grants = build_grants(&inputs());
    let granted: Vec<&Path> = grants.iter().map(|grant| grant.path.as_path()).collect();
    for read_only in [
        "/repo",
        "/repo/.git",
        "/repo/.git/config",
        "/repo/.git/hooks",
        "/repo/.git/worktrees/issue-8",
        "/repo/.loom/hooks",
        "/home/agent",
        "/home/agent/.ssh",
    ] {
        assert!(!granted.contains(&Path::new(read_only)), "{read_only} is granted");
    }
    let beneath_home: Vec<&Path> = granted
        .iter()
        .filter(|path| path.starts_with("/home/agent"))
        .copied()
        .collect();
    assert_eq!(
        beneath_home,
        [
            Path::new("/home/agent/.claude"),
            Path::new("/home/agent/.codex"),
            Path::new("/home/agent/.gemini"),
        ]
    );
    let root = grants.first().unwrap();
    assert_eq!(root.path, Path::new("/"));
    assert_eq!(root.access, Access::Read);
    assert!(grants[1..]
        .iter()
        .all(|grant| grant.access == Access::Write));
}

#[test]
fn a_primary_checkout_gets_the_shared_entries_but_no_worktrees_grant() {
    let mut inputs = inputs();
    inputs.git_worktree_dir = None;
    let grants = build_grants(&inputs);
    assert!(grants
        .iter()
        .all(|grant| { !grant.path.starts_with("/repo/.git/worktrees") }));
    let git: Vec<_> = grants
        .iter()
        .filter(|grant| grant.path.starts_with("/repo/.git"))
        .map(|grant| grant.path.display().to_string())
        .collect();
    assert_eq!(
        git,
        [
            "/repo/.git/logs",
            "/repo/.git/objects",
            "/repo/.git/packed-refs",
            "/repo/.git/refs",
        ]
    );
}

#[test]
fn outside_a_repository_no_git_dir_is_granted() {
    let mut inputs = inputs();
    inputs.git_common_dir = None;
    inputs.git_worktree_dir = None;
    inputs.home = None;
    let grants = build_grants(&inputs);
    assert!(grants
        .iter()
        .all(|grant| !grant.path.starts_with("/repo/.git")));
    assert!(grants.iter().all(|grant| !grant.path.starts_with("/home")));
}

#[test]
fn digest_is_stable_and_order_independent() {
    let grants = build_grants(&inputs());
    let expected = digest(&grants);
    assert_eq!(expected.len(), 16);
    assert!(expected.bytes().all(|byte| byte.is_ascii_hexdigit()));

    let mut reordered = inputs();
    reordered.scratch.reverse();
    reordered.tmp.reverse();
    assert_eq!(digest(&build_grants(&reordered)), expected);

    let mut other_worktree = inputs();
    other_worktree.worktree = PathBuf::from("/repo/.loom/worktrees/issue-8");
    other_worktree.git_worktree_dir = Some(PathBuf::from("/repo/.git/worktrees/issue-8"));
    assert_ne!(digest(&build_grants(&other_worktree)), expected);

    let mut one_scratch_more = inputs();
    one_scratch_more.scratch.push(PathBuf::from("/scratch/c"));
    assert_ne!(digest(&build_grants(&one_scratch_more)), expected);
}

#[test]
fn digest_covers_path_and_access_but_not_required() {
    let write = Grant {
        path: PathBuf::from("/a"),
        access: Access::Write,
        required: false,
    };
    let mut read = write.clone();
    read.access = Access::Read;
    let mut required = write.clone();
    required.required = true;
    let mut both = vec![write.clone()];
    both.push(Grant {
        path: PathBuf::from("/b"),
        access: Access::Write,
        required: false,
    });
    let alone = digest(std::slice::from_ref(&write));
    assert_ne!(alone, digest(&[read]));
    assert_ne!(alone, digest(&both));
    assert_eq!(alone, digest(&[required]));
}

#[test]
fn a_path_granted_twice_keeps_its_widest_entry() {
    let mut inputs = inputs();
    inputs.scratch.push(PathBuf::from("/home/agent/.codex"));
    inputs.scratch.push(PathBuf::from("/scratch/a"));
    let grants = build_grants(&inputs);
    let codex: Vec<&Grant> = grants
        .iter()
        .filter(|grant| grant.path == Path::new("/home/agent/.codex"))
        .collect();
    assert_eq!(codex.len(), 1);
    assert_eq!(codex[0].access, Access::Write);
    assert!(codex[0].required);
    let a: Vec<&Grant> = grants
        .iter()
        .filter(|grant| grant.path == Path::new("/scratch/a"))
        .collect();
    assert_eq!(a.len(), 1);
}

#[test]
fn status_line_names_the_verdict_the_abi_and_the_ruleset() {
    let line = |report: Report| report.line("0123456789abcdef");
    assert_eq!(
        line(Report {
            enforcement: Enforcement::Enforced,
            abi: Some(6),
        }),
        "# LOOM_SANDBOX status=enforced abi=6 ruleset=0123456789abcdef"
    );
    assert_eq!(
        line(Report {
            enforcement: Enforcement::Partial,
            abi: Some(1),
        }),
        "# LOOM_SANDBOX status=partial abi=1 ruleset=0123456789abcdef"
    );
    assert_eq!(
        line(Report::unsupported()),
        "# LOOM_SANDBOX status=unsupported abi=none ruleset=0123456789abcdef"
    );
}

#[test]
fn git_dirs_follow_a_linked_worktree_into_the_shared_dir() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let git = crate::test_git_helpers::run;
    git(&repo, &["init", "-q", "-b", "main"]);
    crate::test_git_helpers::configure(&repo);
    crate::test_git_helpers::commit_file(&repo, "f", "one", "one");
    let linked = dir.path().join("issue-1");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature/issue-1",
            linked.to_str().unwrap(),
        ],
    );

    let common = Some(std::fs::canonicalize(repo.join(".git")).unwrap());
    assert_eq!(
        git_dirs(&std::fs::canonicalize(&linked).unwrap()),
        (common.clone(), Some(common.as_ref().unwrap().join("worktrees/issue-1")))
    );
    assert_eq!(git_dirs(&std::fs::canonicalize(&repo).unwrap()), (common, None));
    assert_eq!(git_dirs(dir.path()), (None, None));
}

#[test]
fn retain_present_drops_what_is_missing_unless_the_caller_named_it() {
    let dir = tempfile::tempdir().unwrap();
    let there = dir.path().join("there");
    std::fs::create_dir(&there).unwrap();
    let missing = dir.path().join("missing");
    let grant = |path: &Path, required| Grant {
        path: path.to_path_buf(),
        access: Access::Write,
        required,
    };

    let kept = retain_present(vec![
        grant(&there, false),
        grant(&missing, false),
        grant(&there, true),
    ])
    .unwrap();
    assert_eq!(kept, vec![grant(&there, false), grant(&there, true)]);

    let err = retain_present(vec![grant(&missing, true)]).unwrap_err();
    assert!(err.to_string().contains("missing"), "{err}");
}

#[test]
fn a_caller_named_path_must_be_an_existing_directory() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("file");
    std::fs::write(&file, "x").unwrap();

    assert_eq!(
        directory(&dir.path().join("nope"), "--worktree")
            .unwrap_err()
            .to_string(),
        format!("--worktree {}", dir.path().join("nope").display())
    );
    let err = directory(&file, "--scratch").unwrap_err();
    assert!(err.to_string().contains("--scratch"), "{err}");
    assert!(err.to_string().contains("not a directory"), "{err:#}");
    assert_eq!(
        directory(&dir.path().join("."), "--cargo-target").unwrap(),
        std::fs::canonicalize(dir.path()).unwrap()
    );
}

#[test]
fn tmpdirs_is_tmp_then_tmpdir_ignoring_what_cannot_resolve() {
    let dir = tempfile::tempdir().unwrap();
    let tmp = std::fs::canonicalize("/tmp").unwrap();
    assert_eq!(tmpdirs(None), vec![tmp.clone()]);
    assert_eq!(tmpdirs(Some(OsStr::new(""))), vec![tmp.clone()]);
    assert_eq!(
        tmpdirs(Some(dir.path().as_os_str())),
        vec![tmp, std::fs::canonicalize(dir.path()).unwrap()]
    );
    assert_eq!(
        tmpdirs(Some(OsStr::new("/no/such/dir"))),
        vec![std::fs::canonicalize("/tmp").unwrap()]
    );
}

#[test]
fn exec_takes_everything_after_the_separator_as_the_command() {
    let parsed = try_parse_cli(&[
        "loom-daemon",
        "sandbox",
        "exec",
        "--worktree",
        "/w",
        "--scratch",
        "/s",
        "--scratch",
        "/t",
        "--cargo-target",
        "/c",
        "--",
        "sh",
        "-c",
        "echo x > /w/f",
        "--worktree",
        "/not-a-flag",
    ])
    .expect("parses");
    let Some(crate::cli::Commands::ScriptPorts(
        crate::cli::script_ports::ScriptPortCommand::Sandbox(SandboxCommand::Exec(args)),
    )) = parsed.command
    else {
        panic!("parsed to another command");
    };
    assert_eq!(args.worktree, PathBuf::from("/w"));
    assert_eq!(args.scratch, [PathBuf::from("/s"), PathBuf::from("/t")]);
    assert_eq!(args.cargo_target, Some(PathBuf::from("/c")));
    let command: Vec<String> = args
        .command
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(command, ["sh", "-c", "echo x > /w/f", "--worktree", "/not-a-flag"]);
}

#[test]
fn exec_without_a_command_is_a_usage_error() {
    let usage = |args: &[&str], kind, named: &str| {
        let err = try_parse_cli(args).err().expect("a usage error");
        assert!(err.kind() == kind, "{err}");
        assert!(err.to_string().contains(named), "{err}");
    };
    usage(
        &["loom-daemon", "sandbox", "exec", "--worktree", "/w", "--"],
        clap::error::ErrorKind::MissingRequiredArgument,
        "<CMD>",
    );
    usage(
        &["loom-daemon", "sandbox", "exec", "--", "true"],
        clap::error::ErrorKind::MissingRequiredArgument,
        "--worktree",
    );
    usage(
        &["loom-daemon", "sandbox", "exec", "--worktree"],
        clap::error::ErrorKind::InvalidValue,
        "<PATH>",
    );
}
