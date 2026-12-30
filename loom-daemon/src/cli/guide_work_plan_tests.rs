//! Tests for `loom-daemon guide work-plan-receipt|work-plan-splice`
//! (issue #15219), for the `written` receipt the splice owns
//! (issue #17358), and for the standalone-marker boundary the splice
//! shares with the region extractor (issue #17505).

use std::fs;
use std::os::unix::fs::PermissionsExt;

use sha2::{Digest, Sha256};

use super::*;
use crate::cli::guide_docs_pr::{extract_plan_region, read_work_plan_receipt, render_pr_body};

// On the primary-checkout fixtures below, Git keeps worktree metadata in .git.
const TEST_RECEIPT: &str = ".git/info/.loom-work-plan-receipt";

fn git_worktree() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "core.autocrlf", "false"],
    ] {
        let status = Command::new("git")
            .current_dir(dir.path())
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }
    dir
}

fn read(root: &std::path::Path, rel: &str) -> String {
    fs::read_to_string(root.join(rel)).unwrap()
}

const MARKED_PLAN: &str = "head\n\
                           <!-- guide:plan-body:start -->\n\
                           OLD\n\
                           <!-- guide:plan-body:end -->\n\
                           tail\n";

/// The #17505 report: one standalone marker pair, both marker strings
/// quoted inside a preamble line (a `git log -L` example).
const INLINE_PREAMBLE_PLAN: &str = "# Work Plan\n\
See git log -L from \"<!-- guide:plan-body:start -->\" to \"<!-- guide:plan-body:end -->\".\n\
\n\
<!-- guide:plan-body:start -->\n\
OLD\n\
<!-- guide:plan-body:end -->\n\
tail\n";

/// `INLINE_PREAMBLE_PLAN` with `OLD` replaced by `body`, built by hand so
/// the byte-identity of the static lines is what the assertions compare.
fn inline_preamble_plan_spliced(body: &str) -> String {
    format!(
        "# Work Plan\n\
         See git log -L from \"{BODY_START}\" to \"{BODY_END}\".\n\
         \n\
         {BODY_START}\n\
         {body}\n\
         {BODY_END}\n\
         tail\n"
    )
}

#[test]
fn read_region_uses_worktree_line_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(PLAN_FILE);
    let body = format!("first line\nquoted {BODY_END}\n\nlast line");
    let plan = inline_preamble_plan_spliced(&body);
    for text in [plan.clone(), plan.replace('\n', "\r\n")] {
        fs::write(&path, &text).unwrap();
        assert_eq!(read_plan_region(dir.path()).unwrap(), body);
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }
    for malformed in [
        format!("quoted {BODY_START} and {BODY_END}\n"),
        format!("{BODY_END}\n{BODY_START}\n"),
        format!("{BODY_START}\n{BODY_START}\n{BODY_END}\n"),
        format!("{BODY_START}\n{BODY_END}\n{BODY_END}\n"),
        format!("{BODY_START}\n{BODY_END}\r"),
    ] {
        fs::write(&path, malformed).unwrap();
        assert!(read_plan_region(dir.path()).is_err());
    }
}

#[test]
fn record_read_round_trip() {
    let dir = git_worktree();
    record_written_receipt(dir.path(), "6c47a827e98f").unwrap();
    assert_eq!(
        read(dir.path(), TEST_RECEIPT),
        "receipt=written\nrender_hash=6c47a827e98f\nslot=none\n"
    );
    assert_eq!(read_field(dir.path(), "receipt").unwrap().as_deref(), Some("written"));
    assert_eq!(read_field(dir.path(), "render_hash").unwrap().as_deref(), Some("6c47a827e98f"));
}

#[test]
fn linked_worktree_receipt_is_private_and_leaves_git_status_clean() {
    use crate::test_git_helpers::run as git;

    let main = git_worktree();
    git(main.path(), &["commit", "--allow-empty", "-m", "base"]);
    let temp = tempfile::tempdir().unwrap();
    let docs = temp.path().join("docs-guide");
    git(main.path(), &["worktree", "add", "--detach", docs.to_str().unwrap()]);
    record_receipt(&docs, "current", "cafe00112233").unwrap();
    assert_eq!(git(&docs, &["status", "--porcelain=v1", "--untracked-files=all"]), "");
    assert_eq!(read_field(&docs, "receipt").unwrap().as_deref(), Some("current"));
    assert_eq!(read_field(&docs, "render_hash").unwrap().as_deref(), Some("cafe00112233"));
    assert_eq!(read_field(main.path(), "receipt").unwrap(), None);
    git(main.path(), &["worktree", "remove", docs.to_str().unwrap()]);
}

#[test]
fn receipt_operations_refuse_an_info_directory_linked_to_another_checkout() {
    let docs = git_worktree();
    let other = git_worktree();
    record_receipt(other.path(), "current", "cafe00112233").unwrap();
    let original = fs::read(other.path().join(TEST_RECEIPT)).unwrap();
    let info = docs.path().join(".git/info");
    if info.exists() {
        fs::rename(&info, docs.path().join("saved-info")).unwrap();
    }
    std::os::unix::fs::symlink(other.path().join(".git/info"), info).unwrap();

    assert!(read_field(docs.path(), "receipt").is_err());
    assert!(record_receipt(docs.path(), "write-failed", "").is_err());
    assert_eq!(fs::read(other.path().join(TEST_RECEIPT)).unwrap(), original);
    assert!(reset_receipt(docs.path()).is_err());
    assert_eq!(fs::read(other.path().join(TEST_RECEIPT)).unwrap(), original);
}

/// An installed `docs-worktree.sh` that predates the receipt's move rewrites
/// the slot marker, resets, cleans and takes the branch again, but leaves the
/// receipt behind, whether or not the branch name changes (#14015).
#[test]
fn a_receipt_from_an_earlier_run_of_the_slot_is_not_read() {
    use crate::test_git_helpers::run as git;
    use std::time::{Duration, SystemTime};

    for next in ["docs/guide-update-1", "docs/guide-update-2"] {
        let dir = git_worktree();
        let wt = dir.path();
        git(wt, &["commit", "--allow-empty", "-m", "base"]);
        // Distinct mtimes without depending on the filesystem's clock tick.
        let run_helper = |branch: &str, seconds: u64| {
            let marker = fs::File::create(wt.join(".loom-managed")).unwrap();
            marker
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
                .unwrap();
            git(wt, &["reset", "--hard", "-q", "HEAD"]);
            git(wt, &["clean", "-qfd", "-e", ".loom-managed"]);
            git(wt, &["checkout", "-q", "-B", branch]);
        };
        run_helper("docs/guide-update-1", 1);
        record_receipt(wt, "current", "abcdef012345").unwrap();
        assert_eq!(read_field(wt, "receipt").unwrap().as_deref(), Some("current"));

        run_helper(next, 2);

        assert!(wt.join(TEST_RECEIPT).exists(), "fixture: the old reset leaves it");
        assert_eq!(read_field(wt, "receipt").unwrap(), None, "{next}");
        let body = render_pr_body(read_work_plan_receipt(wt).as_ref(), "2026-12-29T00:00:00Z");
        assert!(body.contains("NOT RUN (render-hash none,"), "{body}");
    }
}

#[test]
fn record_allows_parens_spaces_and_comparators() {
    // The debounced classification carries spaces, parens and `<` — it must
    // survive the file byte-for-byte (issue #14204).
    let dir = git_worktree();
    let outcome = "debounced (elapsed 300s < window 3600s)";
    record_receipt(dir.path(), outcome, "abc").unwrap();
    assert_eq!(read_field(dir.path(), "receipt").unwrap().as_deref(), Some(outcome));
}

#[test]
fn record_replaces_previous_content() {
    let dir = git_worktree();
    record_receipt(dir.path(), "current", "aaa").unwrap();
    record_receipt(dir.path(), "write-failed", "").unwrap();
    assert_eq!(
        read(dir.path(), TEST_RECEIPT),
        "receipt=write-failed\nrender_hash=\nslot=none\n"
    );
    assert_eq!(read_field(dir.path(), "render_hash").unwrap().as_deref(), Some(""));
}

#[test]
fn reset_removes_and_is_idempotent() {
    let dir = git_worktree();
    record_written_receipt(dir.path(), "h").unwrap();
    reset_receipt(dir.path()).unwrap();
    assert!(!dir.path().join(TEST_RECEIPT).exists());
    // A second reset (no file) is success, like `rm -f`.
    reset_receipt(dir.path()).unwrap();
}

#[test]
fn read_missing_file_or_key_prints_none() {
    let dir = git_worktree();
    assert!(read_field(dir.path(), "receipt").unwrap().is_none());
    record_written_receipt(dir.path(), "h").unwrap();
    assert!(read_field(dir.path(), "nosuchkey").unwrap().is_none());
}

#[test]
fn read_takes_the_first_match_only() {
    let dir = git_worktree();
    fs::create_dir_all(dir.path().join(".git/info")).unwrap();
    fs::write(dir.path().join(TEST_RECEIPT), "receipt=first\nreceipt=second\n").unwrap();
    assert_eq!(read_field(dir.path(), "receipt").unwrap().as_deref(), Some("first"));
}

#[test]
fn splice_replaces_only_the_marker_region() {
    let dir = git_worktree();
    fs::write(dir.path().join(PLAN_FILE), MARKED_PLAN).unwrap();
    splice_file(dir.path(), "NEW1\nNEW2").unwrap();
    assert_eq!(
        read(dir.path(), PLAN_FILE),
        "head\n\
         <!-- guide:plan-body:start -->\n\
         NEW1\nNEW2\n\
         <!-- guide:plan-body:end -->\n\
         tail\n"
    );
}

#[test]
fn splice_refuses_when_either_marker_is_missing() {
    let dir = git_worktree();
    for plan in [
        "no markers at all\n",
        "start only\n<!-- guide:plan-body:start -->\n",
        // #17505: marker text that is not alone on its line is no marker,
        // so a plan of quotations only has none — it must not be spliced at
        // the quotation, which would drop everything after it.
        "See \"<!-- guide:plan-body:start -->\" and \"<!-- guide:plan-body:end -->\".\n",
        "preamble\n<!-- guide:plan-body:start --> quoted\n<!-- guide:plan-body:end -->\n",
        "preamble\n<!-- guide:plan-body:start -->\nsee <!-- guide:plan-body:end --> above\n",
    ] {
        fs::write(dir.path().join(PLAN_FILE), plan).unwrap();
        let err = splice_file(dir.path(), "X").unwrap_err().to_string();
        assert!(err.contains("refusing to write"), "refused for {plan:?}: {err}");
        assert_eq!(read(dir.path(), PLAN_FILE), plan, "file untouched");
    }
}

#[test]
fn splice_refuses_when_the_plan_is_absent() {
    let dir = git_worktree();
    assert!(splice_file(dir.path(), "X").is_err());
    assert!(!dir.path().join(PLAN_FILE).exists());
}

#[test]
fn splice_leaves_no_scratch_behind() {
    // #13923: no per-tick scratch dir may outlive the splice, on success or
    // on refusal. The verb stages inside the OS temp machinery and renames,
    // so nothing may remain either in the docs worktree or under TMPDIR in
    // the guide-plan.* shape the old shell scratch used.
    let tmp = std::env::temp_dir();
    let before: Vec<_> = fs::read_dir(&tmp)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("guide-plan."))
        .collect();
    let dir = git_worktree();
    fs::write(dir.path().join(PLAN_FILE), MARKED_PLAN).unwrap();
    splice_file(dir.path(), "NEW").unwrap();
    assert!(splice_file(dir.path(), "NEW2").is_ok());
    let after: Vec<_> = fs::read_dir(&tmp)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("guide-plan."))
        .collect();
    assert_eq!(before.len(), after.len(), "no guide-plan.* scratch left behind");
    let mut names: Vec<String> = fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, [".git", "WORK_PLAN.md"], "only the plan remains in the checkout");
}

#[test]
fn splice_empty_body_inserts_one_blank_line() {
    // `printf '%s\n' ""` wrote a single newline: an empty region is one
    // empty line, not zero lines.
    let out = splice_text(MARKED_PLAN, "").unwrap();
    assert_eq!(
        out,
        "head\n\
         <!-- guide:plan-body:start -->\n\
         \n\
         <!-- guide:plan-body:end -->\n\
         tail\n"
    );
}

#[test]
fn splice_normalizes_a_missing_final_newline_like_the_awk() {
    let plan = "head\n<!-- guide:plan-body:start -->\nOLD\n<!-- guide:plan-body:end -->";
    let out = splice_text(plan, "NEW").unwrap();
    assert_eq!(out, "head\n<!-- guide:plan-body:start -->\nNEW\n<!-- guide:plan-body:end -->\n");
}

#[test]
fn splice_body_without_trailing_newline_is_terminated() {
    let out = splice_text(MARKED_PLAN, "A\nB").unwrap();
    assert!(out.contains("start -->\nA\nB\n<!-- guide:plan-body:end -->"));
}

#[test]
fn splice_replaces_the_whole_single_marker_region() {
    // Multi-line old content between the single marker pair is replaced
    // wholesale, not concatenated with the new body.
    let plan = "a\n<!-- guide:plan-body:start -->\nOLD\nmiddle\n<!-- guide:plan-body:end -->\nb\n";
    let out = splice_text(plan, "NEW").unwrap();
    assert_eq!(out, "a\n<!-- guide:plan-body:start -->\nNEW\n<!-- guide:plan-body:end -->\nb\n");
}

#[test]
fn splice_refuses_a_duplicate_start_marker() {
    // A second standalone start-marker line means a corrupt plan: refuse
    // rather than splice into either region (#15225). Marker text quoted
    // inside another line is not a marker (#17505) — the positive controls
    // below cover that.
    for plan in [
        "a\n<!-- guide:plan-body:start -->\nX\n<!-- guide:plan-body:start -->\nY\n<!-- guide:plan-body:end -->\nb\n"
            .to_string(),
        "a\n<!-- guide:plan-body:start -->\nX\n<!-- guide:plan-body:end -->\nb\n<!-- guide:plan-body:start -->\nc\n"
            .to_string(),
        format!(
            "{INLINE_PREAMBLE_PLAN}<!-- guide:plan-body:start -->\nX\n<!-- guide:plan-body:end -->\n"
        ),
    ] {
        let err = splice_text(&plan, "NEW").unwrap_err().to_string();
        assert!(err.contains(BODY_START), "names the start marker: {err}");
        assert!(err.contains("refusing to write"), "{err}");
    }
}

#[test]
fn splice_refuses_a_duplicate_end_marker() {
    for plan in [
        "a\n<!-- guide:plan-body:start -->\nOLD\n<!-- guide:plan-body:end -->\nb\n<!-- guide:plan-body:end -->\nc\n"
            .to_string(),
        format!("{INLINE_PREAMBLE_PLAN}<!-- guide:plan-body:end -->\n"),
    ] {
        let err = splice_text(&plan, "NEW").unwrap_err().to_string();
        assert!(err.contains(BODY_END), "names the end marker: {err}");
        assert!(err.contains("refusing to write"), "{err}");
    }
}

#[test]
fn splice_refuses_an_end_marker_line_before_the_start_marker_line() {
    // Unordered standalone markers: the region the gate reads back would
    // be malformed, so nothing is spliced rather than a corrupt candidate
    // written and restored.
    let err = splice_text(
        "head\n<!-- guide:plan-body:end -->\nmid\n<!-- guide:plan-body:start -->\ntail\n",
        "NEW",
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains(BODY_START) && err.contains(BODY_END), "names both markers: {err}");
    assert!(err.contains("refusing to write"), "{err}");
}

#[test]
fn splice_splices_a_plan_whose_preamble_quotes_the_markers_inline() {
    // #17505: the reported plan. The quoted literals are static content,
    // not a second marker: the body is replaced exactly once and every
    // static line, the quoted one included, comes back byte-identical.
    let out = splice_text(INLINE_PREAMBLE_PLAN, "NEW1\nNEW2").unwrap();
    assert_eq!(out, inline_preamble_plan_spliced("NEW1\nNEW2"));
    assert_eq!(out.matches("NEW1\nNEW2\n").count(), 1, "the new body appears exactly once");
    assert!(!out.contains("\nOLD\n"), "the old body is gone");
}

#[test]
fn splice_ignores_inline_marker_text_after_the_region_and_inside_the_old_body() {
    // The boundary lookup and the replacement use the same standalone
    // predicate: marker strings after the region and inside the old body
    // bound nothing, and the old body (such text included) is dropped.
    let plan = "head\n\
                <!-- guide:plan-body:start -->\n\
                OLD, see <!-- guide:plan-body:end --> and <!-- guide:plan-body:start -->\n\
                <!-- guide:plan-body:end -->\n\
                Between <!-- guide:plan-body:start --> and <!-- guide:plan-body:end -->.\n\
                tail\n";
    assert_eq!(
        splice_text(plan, "NEW").unwrap(),
        "head\n\
         <!-- guide:plan-body:start -->\n\
         NEW\n\
         <!-- guide:plan-body:end -->\n\
         Between <!-- guide:plan-body:start --> and <!-- guide:plan-body:end -->.\n\
         tail\n"
    );
}

#[test]
fn splice_treats_a_crlf_marker_line_as_a_standalone_marker() {
    // A `text eol=crlf` checkout gives every line a CRLF (the receipt
    // suite's test 6c): the terminator is not part of the marker. Emitted
    // lines keep their CR, and the new body keeps its own line endings.
    let out = splice_text(&MARKED_PLAN.replace('\n', "\r\n"), "A\r\nB\n").unwrap();
    assert_eq!(
        out,
        "head\r\n\
         <!-- guide:plan-body:start -->\r\n\
         A\r\nB\n\
         <!-- guide:plan-body:end -->\r\n\
         tail\r\n"
    );
}

#[test]
fn splice_file_leaves_a_duplicate_marker_plan_untouched() {
    let dir = git_worktree();
    for plan in [
        "a\n<!-- guide:plan-body:start -->\nX\n<!-- guide:plan-body:start -->\nY\n<!-- guide:plan-body:end -->\nb\n"
            .to_string(),
        "a\n<!-- guide:plan-body:start -->\nX\n<!-- guide:plan-body:end -->\nY\n<!-- guide:plan-body:end -->\nb\n"
            .to_string(),
        format!("{INLINE_PREAMBLE_PLAN}<!-- guide:plan-body:start -->\nX\n<!-- guide:plan-body:end -->\n"),
        format!("{INLINE_PREAMBLE_PLAN}<!-- guide:plan-body:end -->\n"),
        // Unordered: previously spliced into a candidate and only refused
        // by the hash derivation; now refused before anything is written.
        format!(
            "{BODY_END}\nSee git log -L from \"{BODY_START}\" to \"{BODY_END}\".\n{BODY_START}\n"
        ),
    ] {
        fs::write(dir.path().join(PLAN_FILE), &plan).unwrap();
        assert!(splice_file(dir.path(), "NEW").is_err(), "refused for {plan:?}");
        assert_eq!(read(dir.path(), PLAN_FILE), plan, "file untouched");
    }
}

#[test]
fn receipt_file_name_is_the_documented_one() {
    assert_eq!(RECEIPT_FILE, ".loom-work-plan-receipt");
    assert_eq!(BODY_START, "<!-- guide:plan-body:start -->");
    assert_eq!(BODY_END, "<!-- guide:plan-body:end -->");
}

// ---------------------------------------------------------------------------
// The `written` receipt belongs to the splice (#17358)
// ---------------------------------------------------------------------------

const STAMP: &str = "_Generated: 2026-12-10T09:00:00Z (snapshot; compare against live labels)_";
const OTHER_STAMP: &str =
    "_Generated: 2026-12-11T00:00:00Z (snapshot; compare against live labels)_";
const REGION_BODY: &str = "## Ready\n\n- **#1**: First\n- **#2**: Second";

/// `printf '%s\n' "$1" | sha256sum | cut -c1-12`: the #15220 gate's
/// arithmetic, computed without the code under test.
fn gate_hash(text: &str) -> String {
    let mut digest = hex::encode(Sha256::digest(format!("{text}\n").as_bytes()));
    digest.truncate(12);
    digest
}

fn stamped_region(stamp: &str) -> String {
    format!("{stamp}\n{REGION_BODY}\n")
}

fn committed_plan(stamp: &str, body: &str) -> String {
    format!("# Work Plan\n\n{BODY_START}\n{stamp}\n{body}\n{BODY_END}\n\nFooter.\n")
}

fn running_as_root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

#[test]
fn written_render_hash_is_the_stamp_free_sha256_prefix_the_gate_recomputes() {
    let plan = committed_plan(STAMP, REGION_BODY);
    let hash = written_render_hash(&plan).unwrap();
    assert_eq!(hash, gate_hash(REGION_BODY));
    assert_eq!(hash, "acee8c26a3e6", "pinned: another digest or length cannot pass");
    assert_ne!(hash, gate_hash(&format!("{STAMP}\n{REGION_BODY}")));

    // A pre-#13909 region carries no stamp and hashes as its bare body.
    let legacy = format!("# Work Plan\n\n{BODY_START}\n{REGION_BODY}\n{BODY_END}\n");
    assert_eq!(written_render_hash(&legacy).unwrap(), hash);
}

#[test]
fn written_render_hash_keeps_interior_blank_lines_and_trims_trailing_ones() {
    let interior = committed_plan(STAMP, "A\n\nB");
    assert_eq!(written_render_hash(&interior).unwrap(), gate_hash("A\n\nB"));
    assert_ne!(written_render_hash(&interior).unwrap(), gate_hash("A\nB"));

    let trailing = format!("# Work Plan\n\n{BODY_START}\n{STAMP}\nA\nB\n\n\n{BODY_END}\n");
    assert_eq!(written_render_hash(&trailing).unwrap(), gate_hash("A\nB"));

    let empty = format!("# Work Plan\n\n{BODY_START}\n{STAMP}\n{BODY_END}\n");
    assert_eq!(written_render_hash(&empty).unwrap(), gate_hash(""));
}

#[test]
fn written_render_hash_refuses_a_region_the_gate_cannot_read() {
    for plan in [
        "no markers\n".to_string(),
        format!("head\n{BODY_END}\nmid\n{BODY_START}\ntail\n"),
        format!("head {BODY_START}\n{BODY_END}\n"),
        format!("{BODY_START}\n{BODY_START}\n{BODY_END}\n"),
    ] {
        let err = written_render_hash(&plan).unwrap_err().to_string();
        assert!(err.contains("cannot derive"), "{plan:?}: {err}");
    }
}

#[test]
fn splice_records_the_stamp_free_hash_of_the_body_it_wrote() {
    let dir = git_worktree();
    fs::write(dir.path().join(PLAN_FILE), MARKED_PLAN).unwrap();
    let derived = splice_file(dir.path(), &stamped_region(STAMP)).unwrap();

    let stamp_free = gate_hash(REGION_BODY);
    let stamped = gate_hash(&format!("{STAMP}\n{REGION_BODY}"));
    assert_ne!(stamp_free, stamped, "fixture: the stamp must change the hash");
    assert_eq!(derived, stamp_free);
    assert_eq!(
        read(dir.path(), TEST_RECEIPT),
        format!("receipt=written\nrender_hash={stamp_free}\nslot=none\n")
    );

    // What Step 5's PR-body formatter consumes.
    let receipt = read_work_plan_receipt(dir.path()).unwrap();
    assert_eq!(receipt.outcome, "written");
    assert_eq!(receipt.render_hash.as_deref(), Some(stamp_free.as_str()));
    let pr_body = render_pr_body(Some(&receipt), "2026-12-10T09:00:00Z");
    assert!(pr_body.contains(&format!(
        "- **WORK_PLAN check**: written (render-hash {stamp_free}, 2026-12-10T09:00:00Z)"
    )));
    assert!(!pr_body.contains(&stamped), "{pr_body}");
}

#[test]
fn splice_file_splices_the_reported_plan_and_receipts_its_stamp_free_hash() {
    // #17505, the real entry point on the reported fixture: the quoted
    // preamble is spliced through, the static lines come back byte-identical
    // with both standalone marker lines retained, and the receipt carries
    // the stamp-free hash of the staged region — the derivation the #15220
    // gate repeats on the region it reads back, which the quotations do not
    // bound.
    let dir = git_worktree();
    fs::write(dir.path().join(PLAN_FILE), INLINE_PREAMBLE_PLAN).unwrap();
    let derived = splice_file(dir.path(), &stamped_region(STAMP)).unwrap();

    let stamp_free = gate_hash(REGION_BODY);
    assert_eq!(derived, stamp_free);
    // The verb keeps the body minus the one trailing newline it was piped.
    let spliced = inline_preamble_plan_spliced(&format!("{STAMP}\n{REGION_BODY}"));
    assert_eq!(read(dir.path(), PLAN_FILE), spliced);
    assert_eq!(
        read(dir.path(), TEST_RECEIPT),
        format!("receipt=written\nrender_hash={stamp_free}\nslot=none\n")
    );
    assert_eq!(written_render_hash(&spliced).unwrap(), stamp_free);
    let region: Vec<String> = stamped_region(STAMP).lines().map(str::to_owned).collect();
    assert_eq!(extract_plan_region(&spliced), PlanRegion::Present(region));
}

#[test]
fn identical_bodies_with_different_stamps_yield_one_written_hash() {
    let dir = git_worktree();
    fs::write(dir.path().join(PLAN_FILE), MARKED_PLAN).unwrap();
    let first = splice_file(dir.path(), &stamped_region(STAMP)).unwrap();
    let second = splice_file(dir.path(), &stamped_region(OTHER_STAMP)).unwrap();
    assert_eq!(first, second);
    let plan = read(dir.path(), PLAN_FILE);
    assert!(plan.contains(OTHER_STAMP) && !plan.contains(STAMP), "the stamp was rewritten");
}

#[test]
fn a_refused_splice_leaves_no_written_receipt_behind() {
    let dir = git_worktree();
    // An earlier call's receipt: a later refusal must not leave it to be
    // read as the refused call's outcome.
    fs::write(dir.path().join(PLAN_FILE), INLINE_PREAMBLE_PLAN).unwrap();
    splice_file(dir.path(), &stamped_region(STAMP)).unwrap();
    assert!(
        dir.path().join(TEST_RECEIPT).exists(),
        "fixture: the earlier write left its receipt"
    );

    for plan in [
        "no markers at all\n".to_string(),
        "start only\n<!-- guide:plan-body:start -->\n".to_string(),
        // #17505: quotations only, so no standalone pair.
        "# Work Plan\nSee git log -L from \"<!-- guide:plan-body:start -->\" to \
         \"<!-- guide:plan-body:end -->\".\n"
            .to_string(),
        // A standalone pair, out of order.
        format!("{BODY_END}\nmid\n{BODY_START}\n"),
        // A second standalone start line beside the quoted preamble.
        format!("{INLINE_PREAMBLE_PLAN}<!-- guide:plan-body:start -->\n"),
    ] {
        fs::write(dir.path().join(PLAN_FILE), &plan).unwrap();
        assert!(splice_file(dir.path(), "X").is_err(), "refused for {plan:?}");
        assert_eq!(read(dir.path(), PLAN_FILE), plan, "file untouched");
        assert!(!dir.path().join(TEST_RECEIPT).exists(), "no receipt survives {plan:?}");
    }
}

#[test]
fn a_splice_must_leave_a_readable_working_plan_region() {
    let dir = git_worktree();
    let path = dir.path().join(PLAN_FILE);
    fs::write(dir.path().join(".gitattributes"), "WORK_PLAN.md -text\n").unwrap();
    // Both inputs are readable. The replacement must remain readable after
    // it supplies a final LF and inserts the complete body.
    for (plan, body) in [
        (format!("{INLINE_PREAMBLE_PLAN}{BODY_END}\r"), "NEW".to_owned()),
        (INLINE_PREAMBLE_PLAN.to_owned(), format!("NEW\n{BODY_END}\r\nmore")),
        (INLINE_PREAMBLE_PLAN.to_owned(), format!("NEW\n{BODY_START}\r")),
    ] {
        fs::write(&path, INLINE_PREAMBLE_PLAN).unwrap();
        splice_file(dir.path(), &stamped_region(STAMP)).unwrap();
        fs::write(&path, &plan).unwrap();
        assert_eq!(read_plan_region(dir.path()).unwrap(), "OLD");
        assert!(splice_file(dir.path(), &body).is_err(), "refused for {plan:?}, {body:?}");
        assert_eq!(read(dir.path(), PLAN_FILE), plan, "file untouched");
        assert!(!dir.path().join(TEST_RECEIPT).exists(), "no earlier receipt survives");
    }
}

#[test]
fn a_splice_must_leave_a_readable_staged_plan_region() {
    let dir = git_worktree();
    let path = dir.path().join(PLAN_FILE);
    fs::write(dir.path().join(".gitattributes"), "WORK_PLAN.md text eol=lf\n").unwrap();
    fs::write(&path, INLINE_PREAMBLE_PLAN).unwrap();
    splice_file(dir.path(), &stamped_region(STAMP)).unwrap();
    // Git's clean conversion removes one CR. The extra line then becomes
    // a duplicate marker to the working-file reader even though Judge's
    // LF-only hash extraction could still succeed.
    let plan = format!("{INLINE_PREAMBLE_PLAN}{BODY_END}\r\r\n");
    fs::write(&path, &plan).unwrap();
    assert_eq!(read_plan_region(dir.path()).unwrap(), "OLD");
    let candidate = splice_text(&plan, "NEW").unwrap();
    assert!(matches!(extract_plan_region(&candidate), PlanRegion::Present(_)));
    let err = splice_file(dir.path(), "NEW").unwrap_err().to_string();
    assert!(err.contains("cannot derive"), "{err}");
    assert_eq!(read(dir.path(), PLAN_FILE), plan, "file untouched after staging failure");
    assert!(!dir.path().join(TEST_RECEIPT).exists(), "no earlier receipt survives");
}

#[test]
fn a_splice_refuses_an_ignored_untracked_plan() {
    let dir = git_worktree();
    let path = dir.path().join(PLAN_FILE);
    fs::write(dir.path().join(".gitignore"), "WORK_PLAN.md\n").unwrap();
    fs::write(&path, MARKED_PLAN).unwrap();

    let err = splice_file(dir.path(), "NEW").unwrap_err().to_string();
    assert!(err.contains("ignored"), "{err}");
    assert_eq!(read(dir.path(), PLAN_FILE), MARKED_PLAN);
    assert!(!dir.path().join(TEST_RECEIPT).exists());
}

#[test]
fn a_splice_whose_hash_cannot_be_derived_writes_nothing_and_publishes_no_written() {
    let dir = git_worktree();
    fs::write(dir.path().join(PLAN_FILE), MARKED_PLAN).unwrap();
    splice_file(dir.path(), &stamped_region(STAMP)).unwrap();

    // CRLF marker lines in a checkout Git does not normalize: the text
    // splice accepts them (a CRLF checkout is test 6c's parity case), but
    // the staged blob keeps the CR and the #15220 gate cannot read such a
    // region, so it has no hash to receipt.
    let crlf = MARKED_PLAN.replace('\n', "\r\n");
    assert!(splice_text(&crlf, "NEW").is_ok(), "fixture: the text splice accepts it");
    fs::write(dir.path().join(PLAN_FILE), &crlf).unwrap();
    let err = splice_file(dir.path(), "NEW").unwrap_err().to_string();
    assert!(err.contains("cannot derive"), "{err}");
    assert_eq!(read(dir.path(), PLAN_FILE), crlf, "file untouched");
    assert!(!dir.path().join(TEST_RECEIPT).exists(), "the earlier receipt is gone too");
}

#[test]
fn a_splice_that_cannot_write_the_plan_publishes_no_written_receipt() {
    if running_as_root() {
        return;
    }
    let dir = git_worktree();
    fs::write(dir.path().join(PLAN_FILE), MARKED_PLAN).unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o555)).unwrap();
    let result = splice_file(dir.path(), &stamped_region(STAMP));
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();

    assert!(result.is_err());
    assert_eq!(read(dir.path(), PLAN_FILE), MARKED_PLAN, "file untouched");
    assert!(!dir.path().join(TEST_RECEIPT).exists());
}

#[test]
fn record_refuses_a_caller_supplied_written_receipt() {
    // A hash of the STAMPED region is what a tick published. It is
    // syntactically valid, so the outcome is refused outright rather than
    // the hash validated.
    let stamped = gate_hash(&format!("{STAMP}\n{REGION_BODY}"));
    let fresh = git_worktree();
    let err = record_receipt(fresh.path(), WRITTEN, &stamped)
        .unwrap_err()
        .to_string();
    assert!(err.contains("work-plan-splice"), "{err}");
    assert!(!fresh.path().join(TEST_RECEIPT).exists(), "nothing was published");

    // A receipt the splice derived survives the refusal: an older role
    // prompt still calls `record` after a successful splice.
    let dir = git_worktree();
    fs::write(dir.path().join(PLAN_FILE), MARKED_PLAN).unwrap();
    let derived = splice_file(dir.path(), &stamped_region(STAMP)).unwrap();
    assert!(record_receipt(dir.path(), "written", &stamped).is_err());
    assert_eq!(read_field(dir.path(), "receipt").unwrap().as_deref(), Some(WRITTEN));
    assert_eq!(
        read_field(dir.path(), "render_hash").unwrap().as_deref(),
        Some(derived.as_str())
    );

    // Every other classification is still the caller's to record.
    record_receipt(dir.path(), "current", &stamped).unwrap();
    assert_eq!(read_field(dir.path(), "receipt").unwrap().as_deref(), Some("current"));
}

#[test]
fn record_refuses_line_endings_in_either_field_and_keeps_the_genuine_receipt() {
    let dir = git_worktree();
    fs::write(dir.path().join(PLAN_FILE), MARKED_PLAN).unwrap();
    let derived = splice_file(dir.path(), "body\n").unwrap();
    for (outcome, hash) in [
        ("current\n", "abc"),
        ("current\r", "abc"),
        ("written\n", "abc"),
        ("current", "abc\ndef"),
        ("current", "abc\r"),
    ] {
        assert!(record_receipt(dir.path(), outcome, hash).is_err(), "{outcome:?} {hash:?}");
        assert_eq!(read_field(dir.path(), "receipt").unwrap().as_deref(), Some(WRITTEN));
        assert_eq!(
            read_field(dir.path(), "render_hash").unwrap().as_deref(),
            Some(derived.as_str())
        );
    }
}

#[test]
fn written_render_hash_keeps_a_body_cr_and_refuses_crlf_markers() {
    // Judge's shell hash splits on LF only: a CR inside a body line is hashed.
    let lf = splice_text(MARKED_PLAN, "A\r\nB\n").unwrap();
    let got = written_render_hash(&lf).unwrap();
    let mut want = hex::encode(Sha256::digest(b"A\r\nB\n"));
    want.truncate(RENDER_HASH_LEN);
    assert_eq!(got, want);

    // CRLF marker lines are not markers to Judge's extractor.
    let crlf = lf.replace('\n', "\r\n");
    assert!(written_render_hash(&crlf).is_err());
}
