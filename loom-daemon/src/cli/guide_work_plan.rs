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
//! Receipt contract (#14204/#14259): `<worktree-git-dir>/info/.loom-work-plan-receipt`
//! holds `key=value` lines (`receipt=`, `render_hash=`, `slot=`), one per
//! line, first match per key wins. The file is local to this worktree, outside
//! the checkout, and the docs-worktree reset removes it. The reader also
//! ignores a receipt from an earlier run of `docs-worktree.sh` (`slot=`): an
//! installed copy-mode helper that predates the removal can run against this
//! daemon (#14015).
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

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use sha2::{Digest, Sha256};

use super::guide_docs_pr::{
    classify_plan_region_change, extract_plan_region, extract_plan_region_lines, strip_plan_stamp,
    PlanRegion, PlanRegionChange, SENTINEL,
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
    /// absent). Lives in the worktree’s Git directory so the role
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
    /// With `--if-changed` it returns `current` when Git would commit the
    /// same stamp-free region as HEAD, restoring the committed region if
    /// a prior attempt changed it. Add `--check` to report a prospective
    /// change without installing it before the caller's debounce and
    /// provenance gates.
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

    /// Print `current` if Git would commit the same stamp-free region as
    /// HEAD, keeping its original stamp. Otherwise print the written hash.
    #[arg(long)]
    if_changed: bool,

    /// Print `changed` if the candidate changes the generated region,
    /// leaving the working plan in place and recording no written receipt.
    #[arg(long, requires = "if_changed")]
    check: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SpliceMode {
    Always,
    IfChanged,
    Check,
}

#[derive(Debug)]
enum SpliceOutcome {
    Current,
    Changed,
    Written(String),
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
                let mode = match (args.if_changed, args.check) {
                    (_, true) => SpliceMode::Check,
                    (true, false) => SpliceMode::IfChanged,
                    (false, false) => SpliceMode::Always,
                };
                match splice_file_with_mode(&args.wt.docs_worktree, &body, mode)? {
                    SpliceOutcome::Current => println!("current"),
                    SpliceOutcome::Changed => println!("changed"),
                    SpliceOutcome::Written(hash) => println!("{hash}"),
                }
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

fn receipt_path(docs_worktree: &Path) -> Result<PathBuf> {
    // Resolve this checkout's .git explicitly. A linked worktree has its own
    // admin directory, while "git rev-parse --git-path info/..." is shared.
    let output =
        crate::git_utils::git_run(docs_worktree, &["rev-parse", "--resolve-git-dir", ".git"])?;
    if !output.status.success() {
        bail!("cannot resolve the Git directory for docs worktree {}", docs_worktree.display());
    }
    let dir = output
        .stdout
        .strip_suffix(b"\n")
        .context("missing docs worktree Git directory")?;
    let checkout = docs_worktree.canonicalize()?;
    let gitdir = checkout.join(OsStr::from_bytes(dir));
    let dot_git = checkout.join(".git");
    // A primary checkout owns its .git directory directly. A linked checkout
    // must also be the worktree named by the registration Git resolved.
    if !(gitdir == dot_git && dot_git.symlink_metadata()?.is_dir()) {
        crate::git_utils::reciprocal_gitdir(&checkout, |candidate| candidate == gitdir)
            .with_context(|| format!("Git directory does not belong to {}", checkout.display()))?;
    }
    let info = gitdir.join("info");
    if info.is_symlink() {
        bail!("refusing redirected receipt directory {}", info.display());
    }
    Ok(info.join(RECEIPT_FILE))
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

/// Which run of `docs-worktree.sh` the slot belongs to: the mtime of the
/// marker that helper rewrites on every run, or `none` without a marker. A
/// receipt is bound to it, so one from an earlier run is not read even when an
/// older helper left the file behind and reused the branch name (#14015).
fn slot_stamp(docs_worktree: &Path) -> Result<String> {
    let marker = docs_worktree.join(SENTINEL);
    match fs::symlink_metadata(&marker) {
        Ok(meta) => Ok(format!("{}.{:09}", meta.mtime(), meta.mtime_nsec())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok("none".to_owned()),
        Err(e) => Err(e).with_context(|| format!("inspect {}", marker.display())),
    }
}

fn write_receipt(docs_worktree: &Path, outcome: &str, render_hash: &str) -> Result<()> {
    let slot = slot_stamp(docs_worktree)?;
    let text = format!("receipt={outcome}\nrender_hash={render_hash}\nslot={slot}\n");
    atomic_write(&receipt_path(docs_worktree)?, &text)
}

/// Remove the receipt file; a missing file is success (idempotent `rm -f`).
pub(crate) fn reset_receipt(docs_worktree: &Path) -> Result<()> {
    let path = receipt_path(docs_worktree)?;
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("remove {}", path.display())),
    }
}

/// First `<field>=` value in the receipt file; `None` when file or key is
/// absent, or the receipt is from an earlier run of the slot ([`slot_stamp`]).
/// Line-based literal prefix match (the file is data, never code).
pub(crate) fn read_field(docs_worktree: &Path, field: &str) -> Result<Option<String>> {
    let Some(text) = read_regular(&receipt_path(docs_worktree)?)? else {
        return Ok(None);
    };
    let first = |key: &str| {
        let prefix = format!("{key}=");
        text.lines()
            .find_map(|line| line.strip_prefix(&prefix).map(str::to_owned))
    };
    if let Some(slot) = first("slot") {
        if slot != slot_stamp(docs_worktree)? {
            return Ok(None);
        }
    }
    Ok(first(field))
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

/// Split the plan at its standalone marker lines, retaining all original
/// bytes. The marker lines belong to the prefix and suffix.
fn plan_parts(plan: &str) -> Result<(&str, &str, &str)> {
    let lines: Vec<&str> = plan.split_inclusive('\n').collect();
    let start = standalone_marker_line(&lines, BODY_START)?;
    let end = standalone_marker_line(&lines, BODY_END)?;
    if end < start {
        bail!("WORK_PLAN.md has its {BODY_END} marker line before its {BODY_START} marker line; refusing to write");
    }
    let prefix_end = lines[..=start].iter().map(|line| line.len()).sum();
    let (prefix, rest) = plan.split_at(prefix_end);
    let region_len = lines[start + 1..end].iter().map(|line| line.len()).sum();
    let (region, suffix) = rest.split_at(region_len);
    Ok((prefix, region, suffix))
}

/// Replace the region while keeping the standalone markers and static text.
/// Keep the old awk splice's final newline behavior (#13923).
pub(crate) fn splice_text(plan: &str, body: &str) -> Result<String> {
    let (prefix, _, suffix) = plan_parts(plan)?;
    let body = body.strip_suffix('\n').unwrap_or(body);
    let mut out = format!("{prefix}{body}\n{suffix}");
    if !out.ends_with('\n') {
        out.push('\n');
    }
    // A new LF can turn an unterminated marker literal into a duplicate.
    if !matches!(extract_plan_region(&out), PlanRegion::Present(_)) {
        bail!("replacement {PLAN_FILE} has an invalid standalone marker pair; refusing to write");
    }
    Ok(out)
}

/// Validate the complete candidate off the live path before deciding whether
/// to publish it. Only a write or reconciliation replaces the working plan.
fn splice_file_with_mode(
    docs_worktree: &Path,
    body: &str,
    mode: SpliceMode,
) -> Result<SpliceOutcome> {
    reset_receipt(docs_worktree)?;
    let plan_path = docs_worktree.join(PLAN_FILE);
    let Some(plan) = read_regular(&plan_path)? else {
        bail!("{} not found in {}", PLAN_FILE, docs_worktree.display());
    };
    let spliced = splice_text(&plan, body)?;
    let blob = staged_plan(docs_worktree, &spliced)?;
    if mode != SpliceMode::Always && reconcile_current_plan(docs_worktree, &plan, &blob)? {
        return Ok(SpliceOutcome::Current);
    }

    let render_hash = written_render_hash(&blob)?;
    if mode == SpliceMode::Check {
        return Ok(SpliceOutcome::Changed);
    }

    let original = tempfile::NamedTempFile::new_in(docs_worktree)?;
    fs::copy(&plan_path, original.path()).context("back up WORK_PLAN before writing")?;
    atomic_write(&plan_path, &spliced)?;
    if let Err(err) = record_written_receipt(docs_worktree, &render_hash) {
        original.persist(&plan_path).map_err(|mut restore| {
            restore.file.disable_cleanup(true);
            anyhow!(
                "could not restore {PLAN_FILE} after receipt write failed ({err}): {} (original kept at {})",
                restore.error,
                restore.file.path().display()
            )
        })?;
        return Err(err);
    }
    Ok(SpliceOutcome::Written(render_hash))
}

/// Compare the preview with HEAD (or the working plan when HEAD lacks one).
/// Before returning current, restore a superseded working region if needed.
fn reconcile_current_plan(docs_worktree: &Path, plan: &str, candidate: &str) -> Result<bool> {
    let oid = String::from_utf8(plan_git(docs_worktree, |git| {
        git.args(["rev-parse", "--revs-only", "HEAD:WORK_PLAN.md"]);
    })?)?;
    let oid = oid.trim_end();
    let base = if oid.is_empty() {
        staged_plan(docs_worktree, plan)?
    } else {
        read_plan_blob(docs_worktree, &["cat-file", "blob", oid])?
    };
    if !matches!(extract_plan_region(candidate), PlanRegion::Present(_))
        || !matches!(
            classify_plan_region_change(Some(&base), Some(candidate)),
            PlanRegionChange::Unchanged | PlanRegionChange::StampOnly
        )
    {
        return Ok(false);
    }
    if !oid.is_empty()
        && classify_plan_region_change(Some(&base), Some(&staged_plan(docs_worktree, plan)?))
            != PlanRegionChange::Unchanged
    {
        restore_committed_region(docs_worktree, plan, oid, &base)?;
    }
    Ok(true)
}

/// A retry can leave an obsolete generated region in the working plan.
/// Combine the committed region's checkout bytes with the working plan's
/// static text, then confirm what Step 5 would see after clean conversion.
fn restore_committed_region(
    docs_worktree: &Path,
    plan: &str,
    oid: &str,
    committed: &str,
) -> Result<()> {
    let checkout =
        read_plan_blob(docs_worktree, &["cat-file", "--filters", "--path=WORK_PLAN.md", oid])?;
    let (_, region, _) = plan_parts(&checkout)?;
    let (prefix, _, suffix) = plan_parts(plan)?;
    let restored = format!("{prefix}{region}{suffix}");
    plan_parts(&restored)?;
    let staged = staged_plan(docs_worktree, &restored)?;
    if classify_plan_region_change(Some(committed), Some(&staged)) != PlanRegionChange::Unchanged {
        bail!("restored {PLAN_FILE} region does not match HEAD after Git conversion");
    }
    atomic_write(&docs_worktree.join(PLAN_FILE), &restored)
}

/// Shorthand for the default, unconditional splice in Guide tests.
#[cfg(test)]
pub(crate) fn splice_file(docs_worktree: &Path, body: &str) -> Result<String> {
    match splice_file_with_mode(docs_worktree, body, SpliceMode::Always)? {
        SpliceOutcome::Written(hash) => Ok(hash),
        _ => bail!("expected an unconditional splice"),
    }
}

fn read_plan_blob(docs_worktree: &Path, args: &[&str]) -> Result<String> {
    String::from_utf8(plan_git(docs_worktree, |git| {
        git.args(args);
    })?)
    .context("read committed WORK_PLAN as UTF-8")
}

/// Stage candidate bytes under the real Git path in a temporary worktree.
/// Copy the index so `git add` retains legacy CRLF blobs with `text=auto`.
fn staged_plan(docs_worktree: &Path, plan: &str) -> Result<String> {
    let original_path = |name| {
        plan_git(docs_worktree, |git| {
            git.args(["rev-parse", "--path-format=absolute", "--git-path", name]);
        })
    };
    let scratch = tempfile::tempdir().context("create temporary WORK_PLAN staging directory")?;
    let worktree = scratch.path().join("worktree");
    fs::create_dir(&worktree)?;
    fs::write(worktree.join(PLAN_FILE), plan)?;
    // WORK_PLAN.md is at the root, so only these worktree files affect
    // its attributes and ignore rules. Git skips symlinks for both.
    for name in [".gitattributes", ".gitignore"] {
        let source = docs_worktree.join(name);
        match fs::symlink_metadata(&source) {
            Ok(meta) if meta.is_file() => {
                fs::copy(source, worktree.join(name))?;
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err).with_context(|| format!("stat {name}")),
        }
    }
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
    let preview = || {
        let mut git = Command::new("git");
        git.current_dir(docs_worktree)
            .env("GIT_INDEX_FILE", &index)
            .env("GIT_OBJECT_DIRECTORY", &objects)
            .args([
                "-c",
                "core.splitIndex=false",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
                "--work-tree",
            ])
            .arg(&worktree);
        git
    };
    let mut add = preview();
    configure_preview_conversion(docs_worktree, &mut add)?;
    add.args(["add", "--", PLAN_FILE]);
    run_plan_git(add)?;
    let mut read = preview();
    read.args(["cat-file", "blob", ":WORK_PLAN.md"]);
    String::from_utf8(run_plan_git(read)?).context("read staged WORK_PLAN as UTF-8")
}

/// Resolve relative Git config from the real checkout. Git still
/// passes the candidate to filters on stdin with the original path (`%f`).
fn configure_preview_conversion(docs_worktree: &Path, git: &mut Command) -> Result<()> {
    let docs_worktree = docs_worktree.canonicalize()?;
    for (key, variable) in [
        ("core.attributesFile", "LOOM_PLAN_PREVIEW_ATTRIBUTES"),
        ("core.excludesFile", "LOOM_PLAN_PREVIEW_EXCLUDES"),
    ] {
        let value = plan_git(&docs_worktree, |git| {
            git.args(["config", "--null", "--get", "--path", "--default", "", key]);
        })?;
        let value = value
            .strip_suffix(b"\0")
            .with_context(|| format!("read {key}"))?;
        let path = Path::new(OsStr::from_bytes(value));
        if !value.is_empty() && path.is_relative() {
            git.arg(format!("--config-env={key}={variable}"))
                .env(variable, docs_worktree.join(path));
        }
    }

    let attrs = plan_git(&docs_worktree, |git| {
        git.args(["check-attr", "-z", "filter", "--", PLAN_FILE]);
    })?;
    let filter = attrs
        .split(|&byte| byte == 0)
        .nth(2)
        .context("read WORK_PLAN Git filter attribute")?;
    for (kind, variable) in [
        ("clean", "LOOM_PLAN_PREVIEW_CLEAN"),
        ("process", "LOOM_PLAN_PREVIEW_PROCESS"),
    ] {
        let key = [b"filter.", filter, b".", kind.as_bytes()].concat();
        let value = plan_git(&docs_worktree, |git| {
            git.args(["config", "--null", "--get", "--default", ""])
                .arg(OsStr::from_bytes(&key));
        })?;
        let command = value
            .strip_suffix(b"\0")
            .context("read Git filter command")?;
        if command.is_empty() {
            continue;
        }
        let mut script = OsString::from(
            "cd \"$LOOM_PLAN_PREVIEW_ROOT\" && export GIT_WORK_TREE=\"$LOOM_PLAN_PREVIEW_ROOT\" &&\n",
        );
        script.push(OsStr::from_bytes(command));
        let mut arg = OsString::from("--config-env=");
        arg.push(OsStr::from_bytes(&key));
        arg.push(format!("={variable}"));
        git.arg(arg)
            .env(variable, script)
            .env("LOOM_PLAN_PREVIEW_ROOT", &docs_worktree);
    }
    Ok(())
}

fn plan_git(docs_worktree: &Path, setup: impl FnOnce(&mut Command)) -> Result<Vec<u8>> {
    let mut git = Command::new("git");
    git.current_dir(docs_worktree);
    setup(&mut git);
    run_plan_git(git)
}

fn run_plan_git(mut git: Command) -> Result<Vec<u8>> {
    git.stdin(Stdio::null());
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
