//! `loom-daemon merge-pr strict-base` (#17231): the strict-base recovery of
//! the merge-retry ladder, on its own — the arm `merge-pr merge-exec` runs
//! in-process, reached from `merge-pr.sh`'s shell fallback loop (a daemon
//! without `merge-exec`).
//!
//! # Protocol
//!
//! The failed merge's response arrives on **stdin** (the loop's
//! `$MERGE_RESPONSE`, the same bytes `classify-response` saw). The verb
//! decides from that text AND a fresh uncached read of the PR, then either
//! performs the recovery or declines:
//!
//! | outcome | stdout | exit |
//! |---|---|---|
//! | strict base, update accepted | `LOOM-STRICT-BASE UPDATED\n` then the hold warning, verbatim | 0 |
//! | not strict: not a required-check refusal, or the forge does not report `behind` | `LOOM-STRICT-BASE NOT-STRICT state=<mergeable_state or none>` | 0 |
//! | strict base, update refused | `LOOM-STRICT-BASE FAILED\n` then the refusal, verbatim | 1 |
//!
//! The caller exits 5 on `UPDATED` (the new head's CI runs) and on
//! `NOT-STRICT` (the plain required-check hold), and 1 on `FAILED`. A missing
//! or older binary gives no `LOOM-STRICT-BASE ` line at all, which the shell
//! reads as `NOT-STRICT` plus a warning naming the roll: the safe direction,
//! since it updates nothing and merges nothing.
//!
//! Forge I/O goes through `--forge-helpers` exactly as `merge-exec` does, so
//! the write-scope vet and the `gh` permission ladder stay one implementation.

use std::io::{Read, Write};

use anyhow::Result;

use crate::merge_pr::merge_exec::{Host, SystemHost};
use crate::merge_pr::response::{self, MergeResponseKind, MergeState};
use crate::merge_pr::strict_base;

/// Exit code when the forge refused the branch update.
pub const EXIT_UPDATE_FAILED: i32 = 1;

#[derive(clap::Args)]
pub(crate) struct StrictBaseArgs {
    /// `owner/repo`.
    #[arg(long, value_name = "NWO")]
    repo: String,

    /// PR number.
    #[arg(long, value_name = "N")]
    pr: String,

    /// The head the merge was gated on (`$MERGE_PRECONDITION_SHA`); the
    /// update is pinned to it.
    #[arg(long, value_name = "SHA")]
    precondition_sha: String,

    /// Path to `lib/forge-helpers.sh`.
    #[arg(long, value_name = "PATH")]
    forge_helpers: String,

    /// Detected forge type (`github` or `gitea`).
    #[arg(long, value_name = "TYPE", default_value = "github")]
    forge_type: String,

    /// `gh` command path (`gh` or `gh-cached`) passed to `forge_get_pr_nocache`.
    #[arg(long, value_name = "CMD", default_value = "gh")]
    gh_cmd: String,

    /// Repository root directory (cwd for `forge_detect` / `loom_write_repo`).
    #[arg(long, value_name = "DIR", default_value = ".")]
    repo_root: String,
}

/// Decide and act, over any [`Host`]: the verb's `run` binds [`SystemHost`];
/// tests bind a recording host. Returns the stdout bytes and the exit code.
pub(crate) fn run_on(
    host: &dyn Host,
    repo: &str,
    pr: &str,
    gated_head: &str,
    response: &[u8],
) -> (Vec<u8>, i32) {
    let mut out = Vec::new();
    let pr_json = host.get_pr_nocache(repo, pr);
    let state = response::MergeState::from_pr_json(&pr_json);
    let kind = response::classify_with_state(response, state);
    if kind != MergeResponseKind::StrictBaseStale {
        let reported = MergeState::mergeable_state(&pr_json);
        let reported = if reported.is_empty() {
            "none".to_string()
        } else {
            reported
        };
        out.extend_from_slice(format!("LOOM-STRICT-BASE NOT-STRICT state={reported}\n").as_bytes());
        return (out, 0);
    }
    match strict_base::recover(host, repo, pr, gated_head) {
        strict_base::Recovery::Updated(updated) => {
            out.extend_from_slice(b"LOOM-STRICT-BASE UPDATED\n");
            out.extend(strict_base::updated_warning(pr, response, &updated));
            out.push(b'\n');
            (out, 0)
        }
        strict_base::Recovery::UpdateFailed { diagnostic } => {
            out.extend_from_slice(b"LOOM-STRICT-BASE FAILED\n");
            out.extend(strict_base::update_failed_message(pr, response, &diagnostic));
            out.push(b'\n');
            (out, EXIT_UPDATE_FAILED)
        }
    }
}

impl StrictBaseArgs {
    pub(crate) fn run(self) -> Result<()> {
        let mut response = Vec::new();
        std::io::stdin().read_to_end(&mut response)?;
        let host =
            SystemHost::new(self.forge_helpers, self.forge_type, self.gh_cmd, self.repo_root);
        let (out, code) = run_on(&host, &self.repo, &self.pr, &self.precondition_sha, &response);
        {
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(&out)?;
            stdout.flush()?;
        }
        if code != 0 {
            std::process::exit(code);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::merge_pr::merge_exec::MergeCallResult;

    const GATED: &str = "aaaa1111bbbb2222cccc3333dddd4444eeee5555";
    const REFUSAL: &[u8] =
        b"405 Repository rule violations found\n\n4 of 4 required status checks are expected.";
    const BEHIND: &str = r#"{"merged":false,"mergeable_state":"behind","head":{"sha":"aaaa1111bbbb2222cccc3333dddd4444eeee5555"}}"#;
    const MOVED: &str = r#"{"merged":false,"mergeable_state":"blocked","head":{"sha":"ffff9999"}}"#;

    struct FakeHost {
        gets: RefCell<Vec<String>>,
        update: Result<(), Vec<u8>>,
        update_calls: RefCell<usize>,
    }

    impl FakeHost {
        fn new(gets: Vec<&str>, update: Result<(), Vec<u8>>) -> Self {
            Self {
                gets: RefCell::new(gets.into_iter().map(String::from).collect()),
                update,
                update_calls: RefCell::new(0),
            }
        }
    }

    impl Host for FakeHost {
        fn merge_pr(
            &self,
            _repo: &str,
            _pr_number: &str,
            _expected_head_sha: &str,
            _merge_method: &str,
        ) -> MergeCallResult {
            panic!("strict-base never calls the merge API");
        }

        fn get_pr_nocache(&self, _repo: &str, _pr_number: &str) -> String {
            let mut q = self.gets.borrow_mut();
            if q.is_empty() {
                "{}".to_string()
            } else {
                q.remove(0)
            }
        }

        fn update_branch(
            &self,
            _repo: &str,
            _pr_number: &str,
            _expected_head_sha: &str,
        ) -> Result<(), Vec<u8>> {
            *self.update_calls.borrow_mut() += 1;
            self.update.clone()
        }

        fn sleep_secs(&self, _secs: u64) {}
    }

    #[test]
    fn a_strict_refusal_updates_once_and_prints_the_hold_warning() {
        let host = FakeHost::new(vec![BEHIND, MOVED], Ok(()));
        let (out, code) = run_on(&host, "owner/repo", "42", GATED, REFUSAL);
        assert_eq!(code, 0);
        assert_eq!(*host.update_calls.borrow(), 1);
        let out = String::from_utf8(out).unwrap();
        assert!(out.starts_with("LOOM-STRICT-BASE UPDATED\n"), "{out}");
        assert!(
            out.contains(&format!("Branch updated from base once: head {GATED} -> ffff9999.")),
            "{out}"
        );
        assert!(out.ends_with('\n'), "{out}");
    }

    #[test]
    fn a_non_strict_refusal_is_declined_with_the_reported_state_and_no_write() {
        for (pr_json, state) in [
            (r#"{"merged":false,"mergeable_state":"clean"}"#, "clean"),
            (r#"{"merged":false,"mergeable_state":"blocked"}"#, "blocked"),
            (r#"{"merged":false}"#, "none"),
            ("not json", "none"),
        ] {
            let host = FakeHost::new(vec![pr_json], Ok(()));
            let (out, code) = run_on(&host, "owner/repo", "42", GATED, REFUSAL);
            assert_eq!(code, 0, "{pr_json}");
            assert_eq!(*host.update_calls.borrow(), 0, "{pr_json}: no update");
            assert_eq!(
                String::from_utf8(out).unwrap(),
                format!("LOOM-STRICT-BASE NOT-STRICT state={state}\n"),
                "{pr_json}"
            );
        }
    }

    #[test]
    fn text_that_is_not_a_required_check_refusal_is_declined_even_when_behind() {
        let host = FakeHost::new(vec![BEHIND], Ok(()));
        let (out, code) =
            run_on(&host, "owner/repo", "42", GATED, b"gh: Pull Request is not mergeable");
        assert_eq!(code, 0);
        assert_eq!(*host.update_calls.borrow(), 0);
        assert_eq!(String::from_utf8(out).unwrap(), "LOOM-STRICT-BASE NOT-STRICT state=behind\n");
    }

    #[test]
    fn a_refused_update_prints_the_refusal_and_exits_1() {
        let host = FakeHost::new(vec![BEHIND], Err(b"HTTP 422: nope".to_vec()));
        let (out, code) = run_on(&host, "owner/repo", "42", GATED, REFUSAL);
        assert_eq!(code, 1);
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.starts_with("LOOM-STRICT-BASE FAILED\nMerge blocked: PR #42 is behind"),
            "{out}"
        );
        assert!(out.contains("HTTP 422: nope"), "{out}");
        assert!(out.contains("gh pr update-branch 42"), "{out}");
    }

    #[test]
    fn the_updated_exit_is_zero_so_the_caller_owns_the_hold() {
        let host = FakeHost::new(vec![BEHIND, MOVED], Ok(()));
        assert_eq!(run_on(&host, "o/r", "7", GATED, REFUSAL).1, 0);
    }
}
