use super::*;
use anyhow::{bail, Context, Result};
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Instant;

use crate::tokens_pool::private_workspace::seat_reclaim::{is_step_scratch_dir, STEP_SCRATCH_ENV};
use crate::tokens_pool::private_workspace::CACHE;

/// Direct children cannot have their PIDs reused until WE reap them. Repeated
/// subreaper adoption reaches detached descendants without scanning/killing
/// unrelated processes or trusting stale PID metadata.
fn children() -> Result<Vec<i32>> {
    let path = format!("/proc/self/task/{}/children", std::process::id());
    std::fs::read_to_string(path)?
        .split_whitespace()
        .map(|pid| pid.parse().context("invalid child PID"))
        .collect()
}

fn signal_children(signal: i32) -> Result<()> {
    for pid in children()? {
        if pid <= 1 {
            bail!("refusing unsafe child PID");
        }
        // No wait/reap between the owned-child snapshot and signalling.
        unsafe { libc::kill(pid, signal) };
    }
    Ok(())
}

fn reap(root: i32, result: &mut Option<i32>) -> Result<bool> {
    loop {
        let mut status = 0;
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if pid == 0 {
            return Ok(false);
        }
        if pid < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ECHILD) {
                return Ok(true);
            }
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error.into());
            }
        } else if pid == root {
            *result = Some(if libc::WIFEXITED(status) {
                libc::WEXITSTATUS(status)
            } else {
                128 + libc::WTERMSIG(status)
            });
        }
    }
}

/// Absolute expiry still gates lease ACCEPTANCE — a buffered heartbeat that
/// arrives already expired can neither authorize launch nor extend a lease —
/// but an out-of-window line is skipped, never treated as cancellation
/// (#9067): under CI load the docker-exec stdin transport buffers heartbeats
/// for longer than `LEASE_MS`, and the arriving data itself proves the host
/// is alive. A stale burst followed by a fresh tail therefore extends the
/// lease, exactly like a heartbeat that arrived on time. Cancellation is
/// decisive only via the explicit non-numeric `cancel` line, a read error, or
/// EOF with nothing accepted in the same pass; a merely silent channel is the
/// caller's decision, measured from the last data arrival (`received` updates
/// on any bytes, not only accepted leases, so delayed-but-flowing data never
/// looks like silence). Host and VM clocks must still agree within the lease
/// for a heartbeat to be accepted, but transient disagreement now stalls
/// acceptance rather than killing the dispatch.
fn read_lease(
    input: &mut impl Read,
    pending: &mut Vec<u8>,
    expiry: &mut u64,
    received: &mut Instant,
) -> Option<bool> {
    let mut bytes = [0; 256];
    let mut accepted = false;
    let mut eof = false;
    loop {
        if eof {
            break;
        }
        match input.read(&mut bytes) {
            Ok(0) => eof = true,
            Ok(n) => {
                pending.extend_from_slice(&bytes[..n]);
                // Any data is channel liveness, even when every line in it is
                // outside the acceptance window (#9067).
                *received = Instant::now();
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Some(false),
        }
        while let Some(end) = pending.iter().position(|b| *b == b'\n') {
            let line: Vec<_> = pending.drain(..=end).collect();
            let Ok(value) = std::str::from_utf8(&line)
                .unwrap_or("")
                .trim()
                .parse::<u64>()
            else {
                return Some(false);
            };
            if value <= now_ms() || value > now_ms() + LEASE_MS + 250 {
                continue;
            }
            *expiry = value;
            *received = Instant::now();
            accepted = true;
        }
        if pending.len() > 32 {
            return Some(false);
        }
    }
    // An EOF sharing a pass with an accepted lease cannot veto the grant
    // (#8793): the host's authorization is already in hand, so the recorded
    // outcome stays the invocation's own (launch failure 127), not a
    // cancellation the caller never requested. Only a pass that accepted
    // nothing (pure EOF, explicit cancel, broken expiry) cancels.
    if accepted {
        return Some(true);
    }
    if eof {
        return Some(false);
    }
    None
}

pub(super) fn run(args: WorkerArgs) -> Result<i32> {
    // The ID binds only the acknowledgement, never a PID lookup or kill target.
    uuid::Uuid::parse_str(&args.id).context("invalid invocation ID")?;
    signals();
    unsafe {
        if libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let flags = libc::fcntl(0, libc::F_GETFL);
        if flags < 0 || libc::fcntl(0, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    // Validate procfs and the ownership mechanism BEFORE creating any worker.
    children()?;
    let mut input = std::io::stdin();
    let mut pending = Vec::new();
    let mut expiry = 0;
    let mut received = Instant::now();
    let start = Instant::now();
    let mut lease_valid = false;
    let mut startup_trigger = "";
    // STALL_MS, not LEASE_MS: a docker exec attach under CI load can take
    // longer than one lease horizon to deliver the first heartbeat (#9067).
    // EOF and explicit `cancel` still refuse instantly; only a channel that
    // stays silent-and-open for the whole window expires here.
    while start.elapsed() < Duration::from_millis(STALL_MS) {
        if SIGNAL.load(Ordering::Relaxed) != 0 {
            startup_trigger = "worker-signal";
            break;
        }
        if let Some(valid) = read_lease(&mut input, &mut pending, &mut expiry, &mut received) {
            lease_valid = valid;
            if !valid {
                startup_trigger = "lease-channel-closed-or-corrupt";
            }
            break;
        }
        std::thread::sleep(POLL);
    }
    if lease_valid && (expiry <= now_ms() || SIGNAL.load(Ordering::Relaxed) != 0) {
        startup_trigger = if SIGNAL.load(Ordering::Relaxed) != 0 {
            "worker-signal"
        } else {
            "lease-expired-before-launch"
        };
        lease_valid = false;
    }
    if !lease_valid {
        if startup_trigger.is_empty() {
            startup_trigger = "startup-window-expired";
        }
        eprintln!(
            "session-exec: worker {} cancelled before launch (trigger={}, waited_ms={}, expiry={}, now={})",
            args.id,
            startup_trigger,
            start.elapsed().as_millis(),
            expiry,
            now_ms()
        );
        std::io::stderr().write_all(&ack(&args.id))?;
        return Ok(143);
    }
    // Entries this invocation can own are created at/after this instant
    // (#14929: the drain's ownership gate).
    let invocation_start = std::time::SystemTime::now();
    let scratch = StepScratch::named(CACHE, std::env::var(STEP_SCRATCH_ENV).ok().as_deref())
        .filter(|scratch| scratch.create());
    if scratch.is_some() {
        remove_legacy_tmp_uv_venv(&crate::forge_etag_store::host_tmp_base());
    }
    let child = step_command(&args, scratch.as_ref()).spawn();
    let root = match child {
        Ok(child) => child.id() as i32,
        Err(error) => {
            eprintln!("session-exec: worker launch failed: {error}");
            std::io::stderr().write_all(&ack(&args.id))?;
            return Ok(127);
        }
    };
    let mut result = None;
    let mut stopping = None;
    let mut cancelled = false;
    loop {
        if reap(root, &mut result)? {
            // The invocation's lease is over: every descendant is reaped, and
            // the seat's exclusive lease means no sibling step can hold
            // scratch of its own. Drain this run's step scratch from the
            // resolved temp base (#14929) — a seat whose tmpfs never drains
            // between jobs fills its 512 MB `/tmp` across days. Best-effort:
            // the age-gated seat reclaim stays the backstop for a worker
            // killed before it reaches here. The scratch directory this
            // invocation created goes first, whole (#17174).
            if let Some(scratch) = &scratch {
                scratch.remove();
            }
            clean_step_scratch(&crate::forge_etag_store::host_tmp_base(), invocation_start);
            std::io::stderr().write_all(&ack(&args.id))?;
            return Ok(if cancelled {
                143
            } else {
                result.unwrap_or(127)
            });
        }
        if stopping.is_none() {
            // #9067: cancellation is decisive only on explicit channel
            // events — the `cancel` line, a read error, or EOF — or on a
            // channel that has been SILENT for a full lease horizon (the
            // wedged-host revocation contract: a SIGSTOPped or frozen host
            // must lose its container tree promptly; any bytes at all reset
            // the silence clock). What no longer cancels is DATA: a
            // heartbeat delayed past its expiry by the docker-exec transport
            // under CI load used to SIGTERM perfectly healthy work — the
            // exit-143 flake — and is now merely skipped by read_lease while
            // the arriving bytes prove the host is alive.
            let signalled = SIGNAL.load(Ordering::Relaxed) != 0;
            let channel = read_lease(&mut input, &mut pending, &mut expiry, &mut received);
            cancelled = signalled
                || matches!(channel, Some(false))
                || received.elapsed() >= Duration::from_millis(LEASE_MS);
            if cancelled || result.is_some() {
                if cancelled {
                    let trigger = if signalled {
                        "worker-signal"
                    } else if matches!(channel, Some(false)) {
                        "lease-channel-closed-or-corrupt"
                    } else {
                        "lease-channel-stalled"
                    };
                    eprintln!(
                        "session-exec: worker {} cancelling invocation (trigger={}, expiry={}, now={}, last_data_ago_ms={})",
                        args.id,
                        trigger,
                        expiry,
                        now_ms(),
                        received.elapsed().as_millis()
                    );
                }
                stopping = Some(Instant::now());
            }
        }
        if let Some(since) = stopping {
            signal_children(if since.elapsed() < GRACE {
                libc::SIGTERM
            } else {
                libc::SIGKILL
            })?;
        }
        std::thread::sleep(POLL);
    }
}

/// The step's process: its command, stdio and process group, and — when the
/// host named a scratch directory this invocation created — `TMPDIR` pointed
/// at it and `UV_PROJECT_ENVIRONMENT` pinned to `<cache>/uv-venv` (migrating
/// pre-existing seat containers off the 512 MB `/tmp` tmpfs without recreation).
/// Without one (another seat kind, an older host, a directory that could not
/// be made) the child inherits the container's own temp base.
fn step_command(args: &WorkerArgs, scratch: Option<&StepScratch>) -> Command {
    let mut command = Command::new(&args.command[0]);
    command
        .args(&args.command[1..])
        .stdin(Stdio::null())
        .process_group(0);
    if let Some(scratch) = scratch {
        command.env("TMPDIR", &scratch.dir);
        if let Some(cache_root) = scratch.dir.parent() {
            command.env("UV_PROJECT_ENVIRONMENT", cache_root.join("uv-venv"));
        }
    }
    super::worker_env::apply(&mut command);
    command
}

/// Remove a pre-existing container's legacy `/tmp/loom-uv-venv` real directory
/// once `UV_PROJECT_ENVIRONMENT` moves onto `/workspace/cache/uv-venv`, freeing
/// ~332 MiB on the 512 MB `/tmp` tmpfs without recreating the seat container.
/// Never follows a symlink.
fn remove_legacy_tmp_uv_venv(base: &std::path::Path) -> bool {
    let legacy = base.join("loom-uv-venv");
    let Ok(meta) = std::fs::symlink_metadata(&legacy) else {
        return false;
    };
    if !meta.is_dir() {
        return false;
    }
    std::fs::remove_dir_all(&legacy).is_ok()
}

/// The per-step scratch directory this invocation owns (#17174).
///
/// A private-clone seat's `/tmp` is a 512 MB tmpfs that no in-volume pass
/// sees, and the lease-end drain below knows two name shapes only: scratch a
/// step made under any other name — `mktemp -t judge497-release.XXXXXX`,
/// `tmp.XXXXXXXXXX` — stayed there until the container was recreated. So the
/// host names the step a directory on the seat's cache volume, this worker
/// creates it and points the step's `TMPDIR` at it, and removes it — contents
/// whatever their names — once the invocation's process tree is reaped. A
/// worker killed before that leaves a step-scratch-shaped entry under `cache/`
/// ([`is_step_scratch_dir`]), which the idle seat pass reclaims past its age
/// floor. The worker's own environment is left alone, so the drain below
/// still reads the temp base it always did.
struct StepScratch {
    dir: PathBuf,
}

impl StepScratch {
    /// The directory the host named for this invocation, when it is one this
    /// worker may act on: `value` is the entry's value, `root` the cache root
    /// it has to sit directly below.
    fn named(root: &str, value: Option<&str>) -> Option<Self> {
        value
            .filter(|value| is_step_scratch_dir(root, value))
            .map(|dir| Self {
                dir: PathBuf::from(dir),
            })
    }

    /// Create the directory. `false`, with the cause on stderr, when it cannot
    /// be used; the step then keeps the container's own temp base exactly as
    /// before #17174.
    fn create(&self) -> bool {
        // Never adopt a link or a file: the removal below deletes a directory
        // tree, and the seat's own earlier steps can write under the cache.
        if std::fs::symlink_metadata(&self.dir).is_ok_and(|meta| !meta.is_dir()) {
            eprintln!(
                "session-exec: step scratch {} is not a directory; the step's temp files stay on the container's temp base",
                self.dir.display()
            );
            return false;
        }
        match std::fs::create_dir_all(&self.dir) {
            Ok(()) => true,
            Err(error) => {
                eprintln!(
                    "session-exec: step scratch {} not created ({error}); the step's temp files stay on the container's temp base",
                    self.dir.display()
                );
                false
            }
        }
    }

    /// Remove the directory with everything the step left in it. Nothing else
    /// under the cache root is touched, and a link swapped in for the
    /// directory is left alone rather than followed.
    fn remove(&self) {
        if !std::fs::symlink_metadata(&self.dir).is_ok_and(|meta| meta.is_dir()) {
            return;
        }
        if let Err(error) = std::fs::remove_dir_all(&self.dir) {
            log::debug!("session-exec: step scratch not removed: {}: {error}", self.dir.display());
        }
    }
}

/// Backward slack on the ownership gate: filesystem mtimes can trail
/// `SystemTime::now()` by a few ms (coarse kernel clock). A resident old
/// enough to matter predates the invocation by far more than this.
const MTIME_SLACK: Duration = Duration::from_secs(2);

/// Remove the finished invocation's per-run step scratch from `base`
/// (#14929): entries named for the step that made them (`<role>-<n>.*`,
/// `*-tmp` — the shapes [`seat_reclaim`]'s idle pass already owns on the
/// volume) are per-invocation by construction. Nothing else is touched: the
/// long-lived caches and Loom state dirs live on the cache volume after
/// #14929, and the shapes never match them (`loom-uv-cache` has no
/// `<role>-<digits>` head). Best-effort by design — a removal that fails is
/// left for the idle pass, never for the next job to inherit.
///
/// **Ownership, not just shape.** `<word>-<digits>` is a loose shape and the
/// temp base is a namespace Loom does not own: a seat's `/tmp` also holds the
/// long-lived tmux server's `tmux-1000` socket dir, which matches
/// [`is_step_scratch_name`] byte-for-byte. So an entry is removed only when
/// its mtime is at/after `since` (the invocation's start, less
/// [`MTIME_SLACK`] for coarse filesystem timestamps): scratch this run made
/// is newer than that, a resident that predates the run is not. Symlinks are
/// removed as links, never followed.
fn clean_step_scratch(base: &std::path::Path, since: std::time::SystemTime) -> usize {
    use crate::tokens_pool::private_workspace::seat_reclaim::{
        is_step_scratch_name, is_tmp_step_name,
    };
    let Ok(entries) = std::fs::read_dir(base) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !is_step_scratch_name(name) && !is_tmp_step_name(name) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let owned = meta
            .modified()
            .is_ok_and(|m| m >= since.checked_sub(MTIME_SLACK).unwrap_or(since));
        if !owned {
            continue;
        }
        let removed_ok = if meta.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        if removed_ok.is_ok() {
            removed += 1;
        } else {
            log::debug!("session-exec: step scratch not removed: {}", path.display());
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    /// Worker-stdin shape: return exactly what was written, then block
    /// forever (the channel stays open). Models a live-but-slow docker exec
    /// stdin transport (#9067).
    struct BytesThenWouldBlock(Vec<u8>, bool);
    impl Read for BytesThenWouldBlock {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            if self.1 {
                return Err(std::io::ErrorKind::WouldBlock.into());
            }
            self.1 = true;
            let n = self.0.len().min(out.len());
            out[..n].copy_from_slice(&self.0);
            self.0.drain(..n);
            Ok(n)
        }
    }

    /// Worker-stdin shape: return exactly what was written, then EOF (0). A
    /// single `read_lease` call over it is one read pass whose data and
    /// channel-close arrive together — the mixed burst #8793 races on.
    struct Pipe(Vec<u8>);
    impl Read for Pipe {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            let n = self.0.len().min(out.len());
            out[..n].copy_from_slice(&self.0[..n]);
            self.0.drain(..n);
            Ok(n)
        }
    }

    /// A channel that blocks once (no data yet), then closes.
    struct WouldBlockOnce {
        blocked: bool,
    }
    impl Read for WouldBlockOnce {
        fn read(&mut self, _out: &mut [u8]) -> std::io::Result<usize> {
            if self.blocked {
                self.blocked = false;
                Err(std::io::ErrorKind::WouldBlock.into())
            } else {
                Ok(0)
            }
        }
    }

    fn lease_line() -> Vec<u8> {
        format!("{}\n", now_ms() + LEASE_MS).into_bytes()
    }

    /// #14929 AC: per-run scratch present before the invocation's lease ends
    /// is gone after it, while everything else under the temp base — the
    /// long-lived caches, foreign `mkdtemp` shapes — is left exactly as it
    /// was.
    #[test]
    fn step_scratch_is_removed_at_invocation_end_and_nothing_else_is() {
        let base = tempfile::tempdir().unwrap();
        // A long-lived resident that matches the *shape* (`<word>-<digits>`):
        // the seat's tmux socket dir, created before the invocation started.
        let tmux_dir = base.path().join("tmux-1000");
        std::fs::create_dir(&tmux_dir).unwrap();
        std::fs::write(tmux_dir.join("default"), "").unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::open(&tmux_dir)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let since = std::time::SystemTime::now();
        let scratch_dir = base.path().join("doctor-6422-tmp");
        std::fs::create_dir(&scratch_dir).unwrap();
        std::fs::write(scratch_dir.join("repro.log"), "x").unwrap();
        let scratch_file = base.path().join("builder-6940.tar.gz");
        std::fs::write(&scratch_file, "x").unwrap();
        let uv_cache = base.path().join("loom-uv-cache");
        std::fs::create_dir(&uv_cache).unwrap();
        let python_tmp = base.path().join("tmp0unndweb");
        std::fs::create_dir(&python_tmp).unwrap();
        std::fs::write(python_tmp.join("fleet.json"), "{}").unwrap();
        assert_eq!(clean_step_scratch(base.path(), since), 2);
        assert!(!scratch_dir.exists(), "per-run scratch dir must be removed");
        assert!(!scratch_file.exists(), "per-run scratch file must be removed");
        assert!(
            tmux_dir.join("default").exists(),
            "a pre-existing shape-matching resident (tmux-1000) must survive the drain"
        );
        assert!(uv_cache.exists(), "a long-lived cache must never match step scratch");
        assert!(python_tmp.exists(), "a foreign mkdtemp shape is not ours to remove");
        // A base that does not exist is a no-op, not an error.
        let gone = base.path().join("gone");
        assert_eq!(clean_step_scratch(&gone, since), 0);
        assert_eq!(clean_step_scratch(base.path(), since), 0, "a second pass is a no-op");
    }

    fn step_command_for(scratch: Option<&StepScratch>, command: &[&str]) -> Command {
        step_command(
            &WorkerArgs {
                id: "step-17174-1".into(),
                command: command.iter().map(|c| (*c).to_string()).collect(),
            },
            scratch,
        )
    }

    /// What `mktemp` prints when run as the step's process.
    fn mktemp_as_the_step(scratch: Option<&StepScratch>, args: &[&str]) -> PathBuf {
        let mut command = vec!["mktemp"];
        command.extend_from_slice(args);
        let output = step_command_for(scratch, &command)
            .output()
            .expect("mktemp runs");
        assert!(output.status.success(), "mktemp {args:?}: {:?}", output.stderr);
        String::from_utf8(output.stdout).unwrap().trim().into()
    }

    /// #17174: with the step scratch directory the host named, the step's
    /// process runs with `TMPDIR` pointed at it, so what `mktemp` makes lands
    /// there — the names the filing found filling a seat's `/tmp` included —
    /// and not in the inherited temp base, where the same command goes without
    /// one. The directory goes whole when the invocation ends, its contents
    /// matched by no name rule, while the rest of the cache root stays.
    #[test]
    fn a_named_step_scratch_dir_holds_the_steps_mktemp_and_goes_at_invocation_end() {
        use crate::tokens_pool::private_workspace::seat_reclaim::{
            is_step_scratch_name, is_tmp_step_name, step_scratch_dir,
        };
        use std::path::Path;

        let root = tempfile::tempdir().unwrap();
        let named = |role: &str, issue: u64, id: &str| {
            format!(
                "{}/{}",
                root.path().display(),
                Path::new(&step_scratch_dir(Some(role), Some(issue), id))
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
            )
        };
        let scratch = StepScratch::named(
            root.path().to_str().unwrap(),
            Some(&named("judge", 1414, "1a2b3c4d")),
        )
        .expect("a step scratch name directly under the root");
        assert!(scratch.create());
        assert!(scratch.dir.is_dir());
        assert_eq!(named("judge", 1414, "1a2b3c4d"), scratch.dir.display().to_string());

        // The long-lived caches and a step's direct volume scratch are the
        // worker's to leave alone.
        let uv = root.path().join("uv");
        std::fs::create_dir(&uv).unwrap();
        let verdict = root.path().join("judge-9661.json");
        std::fs::write(&verdict, "verdict").unwrap();

        // The control: with no step scratch directory the same command lands
        // in the inherited temp base, where no pass of the seat volume reaches.
        let inherited = mktemp_as_the_step(None, &["-d"]);
        assert_eq!(inherited.parent(), Some(std::env::temp_dir().as_path()));
        std::fs::remove_dir(&inherited).unwrap();

        // The bare form, and `-t` under each template behind a name the filing
        // found (`loom-judge-1414.VITbTlZZ`, `judge497-release.vWFeYu`,
        // `tpor574-loom.nUOMhzok`).
        let mut made = vec![mktemp_as_the_step(Some(&scratch), &["-d"])];
        for template in [
            "loom-judge-1414.XXXXXXXX",
            "judge497-release.XXXXXX",
            "tpor574-loom.XXXXXXXX",
        ] {
            made.push(mktemp_as_the_step(Some(&scratch), &["-d", "-t", template]));
        }
        for path in &made {
            assert!(
                path.parent().is_some_and(|parent| parent == scratch.dir),
                "{path:?} is not directly under the step scratch dir"
            );
            let name = path.file_name().unwrap().to_str().unwrap();
            assert!(
                !is_step_scratch_name(name) && !is_tmp_step_name(name),
                "{name} is a shape the drain never matched"
            );
        }
        std::fs::write(made[1].join("evidence.log"), "x").unwrap();

        scratch.remove();
        assert!(!scratch.dir.exists(), "the step scratch dir goes whole at invocation end");
        assert!(uv.is_dir());
        assert!(verdict.exists());
        // Again, and for one that was never made: nothing to do.
        scratch.remove();
        let never = StepScratch::named(
            root.path().to_str().unwrap(),
            Some(&named("judge", 1414, "ffffffff")),
        )
        .unwrap();
        never.remove();
        assert!(!never.dir.exists());
    }

    /// The worker acts on the host's entry only as one step-scratch-shaped
    /// directory directly under the cache root: anything else the value could
    /// name — the root, a cache, a path off the volume, a traversal — is
    /// ignored, and the step runs as before.
    #[test]
    fn a_step_scratch_entry_is_acted_on_only_as_one_directory_under_the_cache_root() {
        use crate::tokens_pool::private_workspace::CACHE;
        for value in [
            "/workspace/cache/builder-17174.1a2b3c4d",
            "/workspace/cache/step-0.0",
            "/workspace/cache/sweep_lifecycle-9.abcdef01",
        ] {
            assert_eq!(
                StepScratch::named(CACHE, Some(value)).map(|scratch| scratch.dir),
                Some(PathBuf::from(value)),
                "{value}"
            );
        }
        for value in [
            "",
            "builder-17174.1a2b3c4d",
            "/workspace/cache",
            "/workspace/cache/",
            "/workspace/cache/uv",
            "/workspace/cache/builder-x",
            "/workspace/cache/builder-1714.x/y",
            "/workspace/cache/../repo/builder-1.x",
            "/workspace/cache/loom-judge-1414.VITbTlZZ",
            "/tmp/builder-17174.1a2b3c4d",
            "/workspace/cachex/builder-1.x",
        ] {
            assert!(StepScratch::named(CACHE, Some(value)).is_none(), "{value}");
        }
        assert!(StepScratch::named(CACHE, None).is_none());
    }

    /// The removal deletes a directory tree, so the worker takes possession
    /// only of a real directory: a link — which the seat's own earlier steps
    /// could plant under the cache — is neither created through nor followed,
    /// and a file in its place is refused the same way.
    #[test]
    fn a_link_or_file_where_the_step_scratch_dir_would_be_is_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = root.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("keep"), "x").unwrap();
        let name = format!("{}/builder-17174.1a2b3c4d", root.path().display());
        std::os::unix::fs::symlink(&elsewhere, &name).unwrap();
        let scratch = StepScratch::named(root.path().to_str().unwrap(), Some(&name)).unwrap();

        assert!(!scratch.create());
        scratch.remove();
        assert!(std::fs::symlink_metadata(&name)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(elsewhere.join("keep").exists(), "the link's target is never followed");

        std::fs::remove_file(&name).unwrap();
        std::fs::write(&name, "x").unwrap();
        assert!(!scratch.create());
        scratch.remove();
        assert!(std::fs::symlink_metadata(&name).unwrap().is_file());
    }

    /// A directory that cannot be made is reported and skipped: the step then
    /// inherits the container's own temp base, exactly as before #17174.
    #[test]
    fn a_step_scratch_dir_that_cannot_be_made_leaves_the_step_on_the_temp_base() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("not-a-directory");
        std::fs::write(&file, "x").unwrap();
        let name = format!("{}/builder-17174.1a2b3c4d", file.display());
        let scratch = StepScratch::named(file.to_str().unwrap(), Some(&name)).unwrap();

        assert!(!scratch.create());
        assert!(step_command_for(None, &["true"])
            .get_envs()
            .all(|(key, _)| key != "TMPDIR"));
    }

    #[test]
    fn eof_in_the_same_pass_cannot_veto_an_accepted_lease() {
        let mut expiry = 0;
        let mut received = Instant::now();
        assert_eq!(
            read_lease(&mut Pipe(lease_line()), &mut Vec::new(), &mut expiry, &mut received),
            Some(true)
        );
        // A later pass over the now-closed channel is a pure EOF and cancels.
        assert_eq!(
            read_lease(&mut Pipe(Vec::new()), &mut Vec::new(), &mut expiry, &mut received),
            Some(false)
        );
    }

    #[test]
    fn eof_without_a_lease_cancels() {
        let mut expiry = 0;
        let mut received = Instant::now();
        assert_eq!(
            read_lease(&mut Pipe(Vec::new()), &mut Vec::new(), &mut expiry, &mut received),
            Some(false)
        );
    }

    #[test]
    fn explicit_cancel_still_wins_after_a_grant() {
        // The host cancels with the explicit line, never by closing stdin:
        // it must cancel even when it follows a valid lease in one burst
        // (the fifth-suite's fourth case).
        let mut bytes = lease_line();
        bytes.extend_from_slice(b"cancel\n");
        let mut expiry = 0;
        let mut received = Instant::now();
        assert_eq!(
            read_lease(&mut Pipe(bytes), &mut Vec::new(), &mut expiry, &mut received),
            Some(false)
        );
    }

    #[test]
    fn garbage_lease_lines_cancel() {
        for line in [b"cancel\n".to_vec(), b"not-a-number\n".to_vec()] {
            let mut expiry = 0;
            let mut received = Instant::now();
            assert_eq!(
                read_lease(&mut Pipe(line), &mut Vec::new(), &mut expiry, &mut received),
                Some(false)
            );
        }
    }

    #[test]
    fn stale_lease_lines_do_not_cancel_an_open_channel() {
        // #9067: a heartbeat buffered by the docker exec transport longer than
        // the lease horizon arrives expired. Old behavior: immediate
        // cancellation (Some(false)) — the exit-143 flake. The line is data,
        // so the host is provably alive; it must be skipped, not acted on.
        let mut expiry = 0;
        let mut received = Instant::now() - Duration::from_secs(5);
        assert_eq!(
            read_lease(
                &mut BytesThenWouldBlock(b"1\n".to_vec(), false),
                &mut Vec::new(),
                &mut expiry,
                &mut received
            ),
            None
        );
        assert_eq!(expiry, 0);
        // The stale data still proves the channel is delivering.
        assert!(received.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn stale_burst_with_fresh_tail_extends_the_lease() {
        // A transport backlog delivered as one burst: expired beats first, the
        // current heartbeat last. Only the fresh tail is accepted.
        let fresh = now_ms() + LEASE_MS;
        let mut bytes = b"1\n".to_vec();
        bytes.extend_from_slice(&format!("{fresh}\n").into_bytes());
        let mut expiry = 0;
        let mut received = Instant::now();
        assert_eq!(
            read_lease(
                &mut BytesThenWouldBlock(bytes, false),
                &mut Vec::new(),
                &mut expiry,
                &mut received
            ),
            Some(true)
        );
        assert_eq!(expiry, fresh);
    }

    #[test]
    fn far_future_lease_line_is_skipped_not_cancelled() {
        // Host/container clock skew beyond the acceptance band must not
        // cancel a dispatch whose host is demonstrably heartbeating (#9067).
        let skewed = format!("{}\n", now_ms() + LEASE_MS + 5_000);
        let mut expiry = 0;
        let mut received = Instant::now();
        assert_eq!(
            read_lease(
                &mut BytesThenWouldBlock(skewed.into_bytes(), false),
                &mut Vec::new(),
                &mut expiry,
                &mut received
            ),
            None
        );
        assert_eq!(expiry, 0);
    }

    #[test]
    fn pass_with_no_data_and_no_grant_yet_keeps_waiting() {
        // WouldBlock before the host's first beat: no decision (None) so the
        // launch gate keeps polling until the lease window is spent.
        let mut expiry = 0;
        let mut received = Instant::now();
        let mut input = WouldBlockOnce { blocked: true };
        assert_eq!(read_lease(&mut input, &mut Vec::new(), &mut expiry, &mut received), None);
        // The same channel closing later is a pure EOF: cancel.
        assert_eq!(
            read_lease(&mut input, &mut Vec::new(), &mut expiry, &mut received),
            Some(false)
        );
    }

    #[test]
    fn private_seat_step_pins_uv_project_environment_to_cache_and_clears_legacy_tmp_venv() {
        let root = tempfile::tempdir().unwrap();
        let scratch = StepScratch {
            dir: root.path().join("judge-42.1a2b3c4d"),
        };
        assert!(scratch.create());
        let cmd = step_command_for(Some(&scratch), &["true"]);
        let uv_env = cmd
            .get_envs()
            .find(|(k, _)| *k == "UV_PROJECT_ENVIRONMENT")
            .and_then(|(_, v)| v.map(PathBuf::from));
        assert_eq!(uv_env, Some(root.path().join("uv-venv")));

        let plain = step_command_for(None, &["true"]);
        assert!(
            !plain
                .get_envs()
                .any(|(k, _)| *k == "UV_PROJECT_ENVIRONMENT"),
            "non-private invocations keep the container's own UV_PROJECT_ENVIRONMENT"
        );

        let tmp = tempfile::tempdir().unwrap();
        let legacy = tmp.path().join("loom-uv-venv");
        std::fs::create_dir(&legacy).unwrap();
        std::fs::write(legacy.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        assert!(remove_legacy_tmp_uv_venv(tmp.path()));
        assert!(!legacy.exists());
        assert!(!remove_legacy_tmp_uv_venv(tmp.path()));

        // Symlink in place of loom-uv-venv must never be followed or traversed.
        let outside = tempfile::tempdir().unwrap();
        let sentinel = outside.path().join("keep");
        std::fs::write(&sentinel, "ok").unwrap();
        std::os::unix::fs::symlink(outside.path(), &legacy).unwrap();
        assert!(!remove_legacy_tmp_uv_venv(tmp.path()));
        assert!(sentinel.exists());
    }
}
