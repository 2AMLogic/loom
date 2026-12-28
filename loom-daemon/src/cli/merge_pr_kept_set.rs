//! `loom-daemon merge-pr kept-set` (#17672): the protected-file gate
//! for a caller about to merge. `merge-pr.sh` does not call it yet (#17672).
//!
//! | outcome | first stdout line | exit |
//! |---|---|---|
//! | may merge | `LOOM-KEPT-SET-OK settles=<true\|false> base=<sha> ref=<name>`, then the decision comment | 0 |
//! | held | `LOOM-KEPT-SET-HELD`, then why | 10 |
//! | could not decide, nothing written | `LOOM-KEPT-SET-UNREADABLE`, then why | 5 |
//! | the head moved | `LOOM-KEPT-SET-HEAD-MOVED <sha>`, then why | 3 |
//!
//! The caller merges only on exit 0 **and** the sentinel. The decision comment
//! is posted by the caller, after the forge confirmed the merge.
//!
//! `--own-hold` answers one earlier question instead: is the `loom:blocked` on
//! this PR the gate's own hold, which the gate itself may end? Exit 0 with
//! `LOOM-KEPT-SET-OWN-HOLD`, else 1. Logic: [`crate::merge_pr::kept_set`].

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;

use crate::merge_pr::kept_set::forge::{enforce, Forge, Outcome, Sink};
use crate::merge_pr::kept_set::{
    decision_comment, own_hold, Basis, HoldCleanup, Source, EXIT_HELD,
};

/// Reads of a release `--release-hold` just posted, and the pause between.
const RELEASE_READS: u32 = 4;
const RELEASE_PAUSE: Duration = Duration::from_secs(3);

#[derive(clap::Args)]
pub(crate) struct KeptSetArgs {
    /// The PR number.
    #[arg(long, value_name = "N")]
    pr: u32,
    /// The repository as owner/repo.
    #[arg(long, value_name = "OWNER/REPO")]
    repo: String,
    /// The head SHA about to be merged.
    #[arg(
        long,
        value_name = "SHA",
        default_value = "",
        required_unless_present = "own_hold"
    )]
    head_sha: String,
    /// The checkout whose config, comment trust and clone the reads use.
    #[arg(long, value_name = "PATH", default_value = ".")]
    repo_root: PathBuf,
    /// Only report whether the hold on the PR is the gate's own.
    #[arg(long)]
    own_hold: bool,
    /// Write nothing.
    #[arg(long)]
    dry_run: bool,
    /// The caller let the gate's own `loom:blocked` past its guards: merge
    /// only if that hold is still the only one.
    #[arg(long)]
    own_hold_admitted: bool,
    /// An operator release of this head was just posted: wait for it to be
    /// readable, and never record a hold over it.
    #[arg(long)]
    expect_release: bool,
}

impl KeptSetArgs {
    pub(crate) fn run(self) -> Result<()> {
        let (lines, code) = self.answer();
        println!("{lines}");
        std::process::exit(code)
    }

    fn answer(&self) -> (String, i32) {
        let unreadable = |why: String| {
            let why = Outcome::Unreadable(why).refusal(self.pr);
            (format!("LOOM-KEPT-SET-UNREADABLE\n{why}"), 5)
        };
        if !crate::forge_pr_diff::valid_repo(&self.repo) {
            return unreadable("--repo is not a plain OWNER/REPO".into());
        }
        let root = match self.repo_root.canonicalize() {
            Ok(r) => r,
            Err(e) => return unreadable(format!("--repo-root: {e}")),
        };
        let gh = crate::gh_invocation::gh_bin();
        let forge = Forge::new(&gh, &root, &self.repo, self.pr);
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let open = |b: &crate::park_record::BlockerRef| forge.is_open(b);
        if self.own_hold {
            let own = forge
                .pull()
                .and_then(|p| Ok(own_hold(&p, &forge.bodies()?, &now, &open)));
            return match own {
                Ok(true) => ("LOOM-KEPT-SET-OWN-HOLD".into(), 0),
                Ok(false) => ("LOOM-KEPT-SET-OTHER-HOLD".into(), 1),
                Err(why) => (format!("LOOM-KEPT-SET-OTHER-HOLD\n{why}"), 1),
            };
        }
        let auth = crate::champion_hold::standing_auth::resolved_digest(&root);
        let sink: Option<&dyn Sink> = (!self.dry_run && !self.expect_release).then_some(&forge);
        let ask = || enforce(&forge, sink, &self.head_sha, &auth, &now, &open);
        let mut outcome = ask();
        if self.expect_release {
            for _ in 1..RELEASE_READS {
                if !matches!(outcome, Outcome::Held { .. } | Outcome::Unreadable(_)) {
                    break;
                }
                std::thread::sleep(RELEASE_PAUSE);
                outcome = ask();
            }
            if matches!(outcome, Outcome::Held { .. }) {
                return unreadable(
                    "the operator release just posted is not readable yet, or does not cover \
                     this head"
                        .into(),
                );
            }
        }
        if self.own_hold_admitted {
            outcome = outcome.still_own_hold();
        }
        render(&outcome, self.pr, &self.head_sha)
    }
}

fn render(outcome: &Outcome, pr: u32, head: &str) -> (String, i32) {
    let why = outcome.refusal(pr);
    match outcome {
        Outcome::Admitted {
            basis,
            cleanup,
            base_ref,
            base_sha,
            ..
        } => {
            let settles = *cleanup != HoldCleanup::None;
            let record = decision_comment(basis, head, settles, false);
            if !matches!(basis, Basis::NoKeptFile) {
                eprintln!("kept-set gate: PR #{pr} may merge at {head}: {}", basis.token());
            }
            (
                format!(
                    "LOOM-KEPT-SET-OK settles={settles} base={base_sha} ref={base_ref}\n{record}"
                ),
                0,
            )
        }
        Outcome::Held { .. } => (format!("LOOM-KEPT-SET-HELD\n{why}"), EXIT_HELD),
        Outcome::Unreadable(_) => (format!("LOOM-KEPT-SET-UNREADABLE\n{why}"), 5),
        Outcome::HeadMoved(now) => (format!("LOOM-KEPT-SET-HEAD-MOVED {now}\n{why}"), 3),
    }
}
