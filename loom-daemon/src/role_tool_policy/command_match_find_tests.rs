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
