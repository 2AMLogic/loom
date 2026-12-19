//! Version skew between the waiver producer and an installed Champion guide (#17467).
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

// The installed reader from 2e164711f, frozen so this test keeps exercising
// the deployed protocol even as the current Champion guide evolves.
const LEGACY_READER: &str = r#"resync_waiver_eval() {
  local out rc=0 line errf why
  RESYNC_WAIVER_RESULT="NOT ELIGIBLE"; RESYNC_WAIVER_TAG=""; RESYNC_WAIVER_RECORD=""; RESYNC_WAIVER_REASON=""
  errf=$(mktemp)
  out=$("${LOOM_DAEMON_BIN:-loom-daemon}" forge resync-waiver "$PR_NUMBER" 2>"$errf") || rc=$?
  why=$(grep -m1 . "$errf" 2>/dev/null | head -c 300); rm -f "$errf"
  if [ "$rc" -ne 0 ]; then RESYNC_WAIVER_REASON="waiver proof did not hold (exit $rc)${why:+: $why}"; return 0; fi
  printf '%s\n' "$out" | grep -qx 'RESYNC_WAIVER=ELIGIBLE' || { RESYNC_WAIVER_REASON="no ELIGIBLE answer${why:+: $why}"; return 0; }
  RESYNC_WAIVER_TAG=$(printf '%s\n' "$out" | sed -n 's/^RESYNC_WAIVER_TAG=//p' | head -n1)
  while IFS= read -r line; do RESYNC_WAIVER_RECORD="${RESYNC_WAIVER_RECORD}${line}"$'\n'; done \
    < <(printf '%s\n' "$out" | sed -n 's/^RESYNC_WAIVER_RECORD=//p')
  if [ -z "$RESYNC_WAIVER_TAG" ] || [ -z "$RESYNC_WAIVER_RECORD" ]; then
    RESYNC_WAIVER_RESULT="NOT ELIGIBLE"; RESYNC_WAIVER_TAG=""; RESYNC_WAIVER_RECORD=""
    RESYNC_WAIVER_REASON="ELIGIBLE answer without a tag or record"; return 0
  fi
  RESYNC_WAIVER_RESULT="ELIGIBLE"
}
PR_NUMBER=7
resync_waiver_eval
printf '%s' "$RESYNC_WAIVER_RESULT"
"#;

#[test]
fn old_champion_holds_content_only_proofs_from_the_new_binary() {
    let root = tempfile::tempdir().unwrap();
    let gh = root.path().join("gh");
    fs::write(&gh, r#"#!/bin/bash
if [[ $1 == repo && $2 == view ]]; then echo owner/repo; exit 0; fi
case "${!#}" in
  repos/owner/repo/pulls/7)
    echo '{"state":"open","title":"Bump Repo Skills 1.0.0 -> 1.2.3","changed_files":1,"head":{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},"base":{"ref":"main"}}' ;;
  repos/owner/repo/git/ref/heads/main)
    echo '{"ref":"refs/heads/main","object":{"type":"commit","sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}' ;;
  repos/owner/repo/contents/.claude/skills/repo/install-metadata.json*) echo '{"version":"1.2.3"}' ;;
  repos/2AMLogic/repo/git/ref/tags/v1.2.3) echo '{"ref":"refs/tags/v1.2.3"}' ;;
  repos/owner/repo/pulls/7/files*)
    printf '{"filename":".claude/skills/repo/%s","sha":"blob","status":"modified"}\n' "$DEST" ;;
  repos/owner/repo/git/trees/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb) echo '{"tree":[],"truncated":false}' ;;
  repos/2AMLogic/repo/contents/"$UPSTREAM"?ref=v1.2.3) echo '{"type":"file","sha":"blob"}' ;;
  *) echo "unexpected read: $*" >&2; exit 1 ;;
esac
"#).unwrap();
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();

    let daemon = env!("CARGO_BIN_EXE_loom-daemon");
    for (dest, upstream, status, marker, legacy) in [
        (
            "references/guard-config.md",
            "skills/repo/references/guard-config.md",
            3,
            "CONTENT_VERIFIED",
            "NOT ELIGIBLE",
        ),
        ("hooks/guard-y.sh", "hooks/repo/guard-y.sh", 0, "ELIGIBLE", "ELIGIBLE"),
    ] {
        let command = |program: &str| {
            let mut cmd = Command::new(program);
            cmd.env_clear()
                .current_dir(root.path())
                .env("HOME", root.path())
                .env("PATH", "/usr/bin:/bin")
                .env("LOOM_GH_BIN", &gh)
                .env("LOOM_DAEMON_BIN", daemon)
                .env("DEST", dest)
                .env("UPSTREAM", upstream);
            cmd
        };
        let proof = command(daemon)
            .args(["forge", "resync-waiver", "7", "--repo", "owner/repo"])
            .output()
            .unwrap();
        assert_eq!(proof.status.code(), Some(status), "{}", String::from_utf8_lossy(&proof.stderr));
        let text = String::from_utf8(proof.stdout).unwrap();
        assert_eq!(text.lines().next().unwrap(), format!("RESYNC_WAIVER={marker}"));
        assert!(text.contains(&format!("RESYNC_WAIVER_RECORD=.claude/skills/repo/{dest}: blob")));
        let result = command("bash")
            .args(["-c", LEGACY_READER])
            .output()
            .unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        assert_eq!(String::from_utf8(result.stdout).unwrap(), legacy);
    }
}
