//! `loom-daemon guide work-plan-receipt record|reset|read` and
//! `loom-daemon guide work-plan-region|work-plan-splice` — Guide Step 3's
//! WORK_PLAN.md read/write path (issues #15219, #17505) — plus the `guide`
//! group they live in, which also
//! holds Step 5's `create-docs-pr` (`guide_docs_pr.rs`, issue #15851).
//!
//! The role prompt's Step 3 block is pasted into a Bash tool call verbatim,
//! so every file write it used to perform inline (`rm -f` and `>` on the
//! variable-built `$DOCS_WT/...` paths, a `mktemp -d TEMPLATE` scratch dir)
//! was denied by the default guard (`guards.rmScope=repo`, #4921 write
//! confinement, #6520 mktemp fast path) BEFORE anything executed — which
//! meant the #13923 provenance gate was unreachable from a guarded shell.
//! Moving the writes behind this verb leaves the pasted block nothing for
//! the guard to deny: the role file calls it with the literal `--docs-worktree`
//! path it already holds, and the verb owns the receipt file, the marker
//! check, the scratch file and the atomic replace.
//!
//! Receipt contract (#14204/#14259): `<docs-worktree>/.loom-work-plan-receipt`
//! holds `key=value` lines (`receipt=`, `render_hash=`), one per line, first
//! match per key wins. The file is never staged (staging is by exact path)
//! and the docs-worktree reset removes it.
//!
//! Splice contract (#13923): replace ONLY the text between the
//! `<!-- guide:plan-body:start -->` / `<!-- guide:plan-body:end -->` markers
//! of `<docs-worktree>/WORK_PLAN.md` with the body read on stdin (markers
//! kept, everything outside untouched). A marker is a line that is exactly
//! the marker, the same boundary the region is read back with: marker text
//! quoted inside another line is static content, not a marker (#17505).
//! Fails non-zero with the file untouched when the original or replacement
//! plan has a missing, duplicated or out-of-order standalone marker pair,
//! or when the staged blob cannot provide a valid render hash; leaves no
//! scratch file behind on success or failure.
//!
//! `written` receipt ownership (#17358): the role prompt used to hash the
//! rendered body in inline shell and hand the result to `record`, which
//! persisted whatever it was given. A tick that hashed the spliced region
//! instead — its `_Generated:` stamp included — still published a
//! syntactically valid receipt, and Judge's #15220 gate, which recomputes
//! the hash stamp-free, refused the docs-only fast path. So the write is
//! now the only producer of that outcome: `work-plan-splice` derives the
//! hash from the plan body it wrote, records the receipt itself and prints
//! the hash, and `work-plan-receipt record` refuses `written`. No failure
//! of the write or of the derivation leaves a `written` receipt behind.

use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use sha2::{Digest, Sha256};

use super::guide_docs_pr::{
    classify_plan_region_change, extract_plan_region, extract_plan_region_lines, strip_plan_stamp,
    PlanRegion, PlanRegionChange,
};
use super::work_docs_archive::{atomic_write, read_regular};

pub(crate) const RECEIPT_FILE: &str = ".loom-work-plan-receipt";
const PLAN_FILE: &str = "WORK_PLAN.md";
pub(crate) const BODY_START: &str = "<!-- guide:plan-body:start -->";
pub(crate) const BODY_END: &str = "<!-- guide:plan-body:end -->";
/// The outcome `work-plan-splice` records for a plan body it wrote.
pub(crate) const WRITTEN: &str = "written";
/// Hex characters of a render hash (`cut -c1-12`).
const RENDER_HASH_LEN: usize = 12;

#[derive(clap::Subcommand)]
pub(crate) enum GuideCommand {
    /// Guide's WORK_PLAN receipt file (#14204/#14259): `record` writes the
    /// outcome classification and render hash, `reset` clears a stale file,
    /// `read` prints one key's value (nothing when the file or key is
    /// absent). Owns `<docs-worktree>/.loom-work-plan-receipt` so the role
    /// prompt's Step 3 block performs no inline file write (#15219).
    /// `record` refuses `written`: only `work-plan-splice` records it, with
    /// a hash it derives from the plan body it wrote (#17358).
    #[command(subcommand)]
    WorkPlanReceipt(WorkPlanReceiptCommand),
    /// Read the current `WORK_PLAN.md` body between exactly one ordered
    /// standalone marker pair. Normalize LF/CRLF checkout line endings
    /// for Step 3's change detection; fail if the region cannot be read.
    WorkPlanRegion(DocsWorktreeArgs),
    /// Replace the `guide:plan-body` marker region of
    /// `<docs-worktree>/WORK_PLAN.md` with the body read on stdin (#13923).
    /// The verb owns the scratch file and the atomic replace; fails
    /// non-zero with the file untouched when the standalone marker pair
    /// (a line that is exactly each marker) is missing, duplicated or out
    /// of order in the original or replacement plan — marker text quoted
    /// inside another line is static content, not a marker (#17505).
    /// With `--if-changed` it returns `current` and preserves the original
    /// plan when Git would commit the same stamp-free region as HEAD.
    /// For a replacement it records the `written` receipt
    /// with a render hash derived from the plan body it wrote — stamp
    /// removed, one trailing newline, as the #15220 gate recomputes it — and
    /// prints that hash; no failure leaves a `written` receipt (#17358).
    WorkPlanSplice(WorkPlanSpliceArgs),
    /// Guide Step 5 as one command (#15851): stage the fixed doc paths and
    /// the `work_log/` archives minus evidence-pinned ones, run the repo's
    /// post-stage hook, commit, re-run the open-docs-PR check, push, and open
    /// the docs PR with the template body, the #14204 WORK_PLAN receipt line
    /// read from the receipt file and the footer — then telemetry and the
    /// docs-guide lock release. The role prompt names this verb instead of
    /// carrying the 274-line shell function a runtime could read as a spec
    /// and hand-write around.
    CreateDocsPr(super::guide_docs_pr::CreateDocsPrArgs),
}

#[derive(clap::Subcommand)]
pub(crate) enum WorkPlanReceiptCommand {
    /// Write `receipt=<outcome>` and `render_hash=<hash>` to the receipt
    /// file, replacing any previous content. `written` is refused: it is
    /// `work-plan-splice`'s to record, with the hash it derives (#17358).
    Record(RecordArgs),
    /// Remove the receipt file (a no-op when absent), so a previous tick's
    /// outcome can never be read as this tick's.
    Reset(ResetArgs),
    /// Print the first `<field>=` value from the receipt file; print
    /// nothing when the file or the key is absent.
    Read(ReadArgs),
}

#[derive(clap::Args)]
pub(crate) struct DocsWorktreeArgs {
    /// The Guide docs worktree holding WORK_PLAN.md and its receipt (the literal
    /// `DOCS_WT` path Step 1 already resolved).
    #[arg(long, value_name = "DIR")]
    pub(super) docs_worktree: PathBuf,
}

#[derive(clap::Args)]
pub(crate) struct RecordArgs {
    #[command(flatten)]
    wt: DocsWorktreeArgs,

    /// Outcome classification (`current`, `debounced (...)`,
    /// `provenance-refused`, `inventory-unreadable`, `write-failed`).
    /// `written` is refused: `work-plan-splice` records that one itself.
    #[arg(long, value_name = "TEXT")]
    outcome: String,

    /// First 12 hex of the rendered body's sha256. Empty when unset.
    #[arg(long, value_name = "HEX", default_value_t)]
    render_hash: String,
}

#[derive(clap::Args)]
pub(crate) struct ResetArgs {
    #[command(flatten)]
    wt: DocsWorktreeArgs,
}

#[derive(clap::Args)]
pub(crate) struct ReadArgs {
    #[command(flatten)]
    wt: DocsWorktreeArgs,

    /// Key to read (`receipt`, `render_hash`).
    #[arg(long, value_name = "NAME")]
    field: String,
}

#[derive(clap::Args)]
pub(crate) struct WorkPlanSpliceArgs {
    #[command(flatten)]
    wt: DocsWorktreeArgs,

    /// Preserve the working plan and print `current` if Git would commit
    /// the same stamp-free region as HEAD. Otherwise print the written hash.
    #[arg(long)]
    if_changed: bool,
}

impl GuideCommand {
    pub(crate) fn run(self) -> Result<()> {
        match self {
            Self::WorkPlanReceipt(cmd) => cmd.run(),
            Self::WorkPlanRegion(args) => {
                println!("{}", read_plan_region(&args.docs_worktree)?);
                Ok(())
            }
            Self::WorkPlanSplice(args) => {
                // Invalidate before the fallible read: a failed stdin read
                // must not leave the previous tick's `written` visible.
                reset_receipt(&args.wt.docs_worktree)?;
                let mut body = String::new();
                std::io::stdin()
                    .read_to_string(&mut body)
                    .context("read splice body on stdin")?;
                let hash = splice_file_with_mode(&args.wt.docs_worktree, &body, args.if_changed)?;
                println!("{}", hash.as_deref().unwrap_or("current"));
                Ok(())
            }
            Self::CreateDocsPr(args) => args.run(),
        }
    }
}

impl WorkPlanReceiptCommand {
    pub(crate) fn run(self) -> Result<()> {
        match self {
            Self::Record(args) => {
                record_receipt(&args.wt.docs_worktree, &args.outcome, &args.render_hash)?;
            }
            Self::Reset(args) => {
                reset_receipt(&args.wt.docs_worktree)?;
            }
            Self::Read(args) => {
                // Absent file or key prints nothing and still exits 0, the
                // same answer the role file's old `sed -n | head -n1` gave.
                if let Some(value) = read_field(&args.wt.docs_worktree, &args.field)? {
                    println!("{value}");
                }
            }
        }
        Ok(())
    }
}

fn receipt_path(docs_worktree: &Path) -> PathBuf {
    docs_worktree.join(RECEIPT_FILE)
}

/// Write the two-line receipt for an outcome the caller classified,
/// replacing any previous file. `written` is refused and the existing
/// receipt is left as it is (#17358): that outcome claims a plan body was
/// written and carries the hash the #15220 gate recomputes, so only the
/// write itself can establish it — see [`splice_file_with_mode`].
pub(crate) fn record_receipt(docs_worktree: &Path, outcome: &str, render_hash: &str) -> Result<()> {
    if outcome.contains(['\r', '\n']) || render_hash.contains(['\r', '\n']) {
        bail!("receipt fields must not contain CR or LF; the existing receipt was left untouched");
    }
    if outcome == WRITTEN {
        bail!(
            "outcome '{WRITTEN}' cannot be recorded by hand and the existing receipt was left \
             untouched: `loom-daemon guide work-plan-splice` derives the render hash from the \
             plan body it writes and records that receipt itself (#17358)"
        );
    }
    write_receipt(docs_worktree, outcome, render_hash)
}

/// Write the `written` receipt for `render_hash`, which the caller derived
/// from the plan body it wrote ([`splice_file_with_mode`]).
pub(crate) fn record_written_receipt(docs_worktree: &Path, render_hash: &str) -> Result<()> {
    write_receipt(docs_worktree, WRITTEN, render_hash)
}

fn write_receipt(docs_worktree: &Path, outcome: &str, render_hash: &str) -> Result<()> {
    let text = format!("receipt={outcome}\nrender_hash={render_hash}\n");
    atomic_write(&receipt_path(docs_worktree), &text)
}

/// Remove the receipt file; a missing file is success (idempotent `rm -f`).
pub(crate) fn reset_receipt(docs_worktree: &Path) -> Result<()> {
    match fs::remove_file(receipt_path(docs_worktree)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => {
            Err(e).with_context(|| format!("remove {}", receipt_path(docs_worktree).display()))
        }
    }
}

/// First `<field>=` value in the receipt file; `None` when file or key is
/// absent. Line-based literal prefix match (the file is data, never code).
pub(crate) fn read_field(docs_worktree: &Path, field: &str) -> Result<Option<String>> {
    let Some(text) = read_regular(&receipt_path(docs_worktree))? else {
        return Ok(None);
    };
    let prefix = format!("{field}=");
    Ok(text
        .lines()
        .find_map(|line| line.strip_prefix(&prefix).map(str::to_owned)))
}

/// Read the region in the working file for Step 3's unchanged-body check.
/// Share Step 5's extractor, which accepts LF and CRLF checkout lines.
/// A malformed or absent region must not compare equal to an empty render.
fn read_plan_region(docs_worktree: &Path) -> Result<String> {
    let plan_path = docs_worktree.join(PLAN_FILE);
    let Some(plan) = read_regular(&plan_path)? else {
        bail!("{PLAN_FILE} not found in {}", docs_worktree.display());
    };
    let PlanRegion::Present(lines) = extract_plan_region(&plan) else {
        bail!("cannot read {PLAN_FILE}: expected one ordered standalone marker pair");
    };
    Ok(lines.join("\n"))
}

/// The line without its terminator: LF, or the CRLF a `text eol=crlf`
/// checkout gives it (the parity case of the receipt suite's test 6c). A
/// final line without a terminator is taken as it is.
fn line_content(line: &str) -> &str {
    match line.strip_suffix('\n') {
        Some(bare) => bare.strip_suffix('\r').unwrap_or(bare),
        None => line,
    }
}

/// Index of the one line of `lines` that is exactly `marker`, or an error
/// naming the marker when the plan has none or more than one.
fn standalone_marker_line(lines: &[&str], marker: &str) -> Result<usize> {
    let mut found = None;
    for (index, line) in lines.iter().enumerate() {
        if line_content(line) != marker {
            continue;
        }
        if found.is_some() {
            bail!(
                "WORK_PLAN.md has more than one standalone {marker} marker line; refusing to write"
            );
        }
        found = Some(index);
    }
    found.ok_or_else(|| {
        anyhow!("WORK_PLAN.md has no standalone {marker} marker line; refusing to write")
    })
}

/// The new plan text with `body` spliced between the markers, or an error
/// describing the invalid marker pair. Pure: reads nothing, writes nothing.
///
/// The boundary is the one the working region is read back with
/// ([`extract_plan_region`]): a marker is a line that is exactly the marker,
/// and the plan must carry one such `BODY_START` line followed by one such
/// `BODY_END` line. Marker text
/// quoted inside another line — a `git log -L` example in the static
/// preamble (#17505) — is static content like any other: neither a boundary
/// nor a duplicate, before the region, after it or inside the old body.
///
/// On a plan whose only marker text is the standalone pair, the output is
/// byte-identical to the awk this verb retired (issue #13923): the
/// start-marker line is kept and the body inserted after it, the old lines
/// up to the end-marker line are dropped, everything else passes through.
/// Every emitted line is newline-terminated, so a plan missing its final
/// newline is normalized exactly as the awk's `print` normalized it.
/// Everything else is a deliberate divergence from that awk, which matched
/// the marker mid-line: a second standalone marker meant a corrupt plan the
/// awk silently emptied (it never re-read the body file after the first
/// drain), and neither that nor re-inserting the body repairs one, so a
/// missing, duplicated or unordered standalone marker refuses and the
/// caller's file stays untouched (#15225).
pub(crate) fn splice_text(plan: &str, body: &str) -> Result<String> {
    let lines: Vec<&str> = plan.split_inclusive('\n').collect();
    let start = standalone_marker_line(&lines, BODY_START)?;
    let end = standalone_marker_line(&lines, BODY_END)?;
    if end < start {
        bail!("WORK_PLAN.md has its {BODY_END} marker line before its {BODY_START} marker line; refusing to write");
    }
    // The role file piped the body through `printf '%s\n'`, and awk's
    // `getline`+`print` newline-terminates every line: strip one trailing
    // newline, then split. An empty body is one empty line, matching
    // `printf '%s\n' ""`.
    let body = body.strip_suffix('\n').unwrap_or(body);
    let mut out = String::new();
    for (index, line) in lines.iter().enumerate() {
        // Emitted with any CR kept, so a CRLF checkout stays CRLF.
        let bare = line.strip_suffix('\n').unwrap_or(line);
        if index > start && index < end {
            continue;
        }
        out.push_str(bare);
        out.push('\n');
        if index == start {
            for body_line in body.split('\n') {
                out.push_str(body_line);
                out.push('\n');
            }
        }
    }
    // Adding LF to an unterminated line or inserting a CRLF-terminated
    // marker in the body can create a duplicate marker. Validate the
    // complete candidate with the same reader used on the next Guide tick.
    if !matches!(extract_plan_region(&out), PlanRegion::Present(_)) {
        bail!("replacement {PLAN_FILE} has an invalid standalone marker pair; refusing to write");
    }
    Ok(out)
}

/// Splice `body` into `<docs_worktree>/WORK_PLAN.md` and record the
/// `written` receipt for the plan body that write produced (#17358).
/// Returns the derived render hash, or `None` for an unchanged conditional splice.
///
/// The previous receipt goes first, so an earlier `written` can never be
/// read as this call's. Stage the new plan privately in the docs worktree
/// so clean filters see the same files as Step 5. Restore the original
/// plan when its committed region would stay current, or on failure.
fn splice_file_with_mode(
    docs_worktree: &Path,
    body: &str,
    if_changed: bool,
) -> Result<Option<String>> {
    reset_receipt(docs_worktree)?;
    let plan_path = docs_worktree.join(PLAN_FILE);
    let Some(plan) = read_regular(&plan_path)? else {
        bail!("{} not found in {}", PLAN_FILE, docs_worktree.display());
    };
    let spliced = splice_text(&plan, body)?;
    let original = tempfile::NamedTempFile::new_in(docs_worktree)?;
    fs::copy(&plan_path, original.path()).context("back up WORK_PLAN before staging")?;
    atomic_write(&plan_path, &spliced)?;
    let result = record_spliced_plan_receipt(docs_worktree, if_changed);
    if !matches!(result, Ok(Some(_))) {
        original.persist(&plan_path).map_err(|mut restore| {
            restore.file.disable_cleanup(true);
            anyhow!(
                "could not restore {PLAN_FILE} after splice preview ({result:?}): {} (original kept at {})",
                restore.error,
                restore.file.path().display()
            )
        })?;
    }
    result
}

/// Shorthand for the default, unconditional splice in Guide tests.
#[cfg(test)]
pub(crate) fn splice_file(docs_worktree: &Path, body: &str) -> Result<String> {
    splice_file_with_mode(docs_worktree, body, false)?.context("expected an unconditional splice")
}

/// Stage the actual file through a copy of the index and record the render hash
/// of its staged blob. `git add` needs the existing entry for `text=auto`.
fn record_spliced_plan_receipt(docs_worktree: &Path, if_changed: bool) -> Result<Option<String>> {
    let original_path = |name| {
        plan_git(docs_worktree, |git| {
            git.args(["rev-parse", "--path-format=absolute", "--git-path", name]);
        })
    };
    let scratch = tempfile::tempdir().context("create temporary WORK_PLAN staging directory")?;
    let index = scratch.path().join("index");
    let index_path = original_path("index")?;
    let index_path = index_path
        .strip_suffix(b"\n")
        .context("missing Git index path")?;
    match fs::copy(Path::new(OsStr::from_bytes(index_path)), &index) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err).context("copy Git index for WORK_PLAN staging"),
    }

    // Read existing blobs through the alternate. Candidate blobs and the
    // temporary index disappear together, even when validation refuses.
    let objects = scratch.path().join("objects");
    fs::create_dir_all(objects.join("info"))?;
    fs::write(objects.join("info/alternates"), original_path("objects")?)?;
    let preview = |args: &[&str]| {
        plan_git(docs_worktree, |git| {
            git.env("GIT_INDEX_FILE", &index)
                .env("GIT_OBJECT_DIRECTORY", &objects)
                .args([
                    "-c",
                    "core.splitIndex=false",
                    "-c",
                    "core.fsmonitor=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(args);
        })
    };
    preview(&["add", "--", PLAN_FILE])?;
    let blob = String::from_utf8(preview(&["cat-file", "blob", ":WORK_PLAN.md"])?)
        .context("read staged WORK_PLAN as UTF-8")?;
    let render_hash = written_render_hash(&blob)?;
    // Step 5 compares HEAD with the staged blob. A clean filter or ident
    // expansion can turn a working-file difference into just a new stamp.
    if if_changed {
        // An unborn HEAD or a first plan has no committed blob to preserve.
        let base_oid =
            String::from_utf8(preview(&["rev-parse", "--revs-only", "HEAD:WORK_PLAN.md"])?)?;
        if !base_oid.is_empty() {
            let head = String::from_utf8(preview(&["cat-file", "blob", base_oid.trim_end()])?)
                .context("read committed WORK_PLAN as UTF-8")?;
            if matches!(
                classify_plan_region_change(Some(&head), Some(&blob)),
                PlanRegionChange::Unchanged | PlanRegionChange::StampOnly
            ) {
                return Ok(None);
            }
        }
    }
    record_written_receipt(docs_worktree, &render_hash)?;
    Ok(Some(render_hash))
}

fn plan_git(docs_worktree: &Path, setup: impl FnOnce(&mut Command)) -> Result<Vec<u8>> {
    let mut git = Command::new("git");
    git.current_dir(docs_worktree).stdin(Stdio::null());
    setup(&mut git);
    let output = crate::cmd_out::run_command(git, Duration::from_secs(60))
        .into_result()
        .map_err(|err| anyhow!("cannot stage a preview of {PLAN_FILE}: {err}"))?;
    if !output.status.success() {
        bail!(
            "cannot stage a preview of {PLAN_FILE}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

/// The render hash of a spliced plan: the first 12 hex of the sha256 of its
/// `guide:plan-body` body, with a leading `_Generated:` stamp removed,
/// trailing empty lines trimmed and one newline appended — the text Judge's
/// #15220 gate recomputes from the committed head region, read here through
/// the same region extraction and stamp strip the #16079 check uses.
/// Interior blank lines are kept, and the stamp is the only part two
/// renders of one body differ in, so they hash alike.
pub(super) fn written_render_hash(plan: &str) -> Result<String> {
    // Clean filters can change marker boundaries too. The staged blob
    // must remain readable under the working-file rules used by Step 5
    // and the next tick, including CRLF lines.
    if !matches!(extract_plan_region(plan), PlanRegion::Present(_)) {
        bail!(
            "cannot derive the {PLAN_FILE} render hash: its staged marker pair is invalid under LF/CRLF line rules"
        );
    }
    // Judge's shell extraction splits on LF only and keeps any CR, so do the
    // same: CRLF marker lines are not markers and a CR in a body line is hashed.
    let PlanRegion::Present(lines) = extract_plan_region_lines(plan.split('\n')) else {
        bail!(
            "cannot derive the {PLAN_FILE} render hash: its `guide:plan-body` markers are \
             missing, duplicated, unordered or not alone on their lines"
        );
    };
    let mut body = strip_plan_stamp(&lines).join("\n");
    body.push('\n');
    let mut digest = hex::encode(Sha256::digest(body.as_bytes()));
    digest.truncate(RENDER_HASH_LEN);
    Ok(digest)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "guide_work_plan_tests.rs"]
mod tests;
