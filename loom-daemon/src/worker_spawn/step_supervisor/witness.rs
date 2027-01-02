//! A child in the launcher's process group distinguishes group delivery from
//! a signal addressed to the launcher alone. It consumes the pending signal
//! on request so a later interrupt can be classified independently.

use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixDatagram;
use std::time::Duration;

const NAME: &std::ffi::CStr = c"loom-step-wit";
const READY: u8 = 0;

pub(super) struct Witness {
    pub(super) pid: i32,
    socket: UnixDatagram,
}

impl Witness {
    pub(super) fn start() -> io::Result<Self> {
        let (socket, child_socket) = UnixDatagram::pair()?;
        socket.set_read_timeout(Some(Duration::from_secs(2)))?;
        socket.set_write_timeout(Some(Duration::from_secs(2)))?;
        // SAFETY: block signals across fork. The child uses only system calls,
        // holds no inherited pipes open and never returns into the runtime.
        let pid = unsafe {
            let mut all = std::mem::zeroed();
            let mut old = std::mem::zeroed();
            libc::sigfillset(&mut all);
            let err = libc::pthread_sigmask(libc::SIG_SETMASK, &all, &mut old);
            if err != 0 {
                return Err(io::Error::from_raw_os_error(err));
            }
            let parent = libc::getpid();
            let pid = libc::fork();
            if pid == 0 {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                if libc::getppid() != parent || libc::dup2(child_socket.as_raw_fd(), 0) < 0 {
                    libc::_exit(1);
                }
                libc::syscall(libc::SYS_close_range, 1_u32, u32::MAX, 0_u32);
                libc::prctl(libc::PR_SET_NAME, NAME.as_ptr());
                answer_signals();
            }
            let error = io::Error::last_os_error();
            libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
            if pid < 0 {
                return Err(error);
            }
            pid
        };
        let witness = Self { pid, socket };
        // The name is observable before a nested launcher starts its harness.
        let mut ready = [0xff];
        if witness.socket.recv(&mut ready)? != 1 || ready != [READY] {
            return Err(io::Error::other("step signal witness failed to start"));
        }
        Ok(witness)
    }

    pub(super) fn saw(&self, signal: i32) -> bool {
        let request = [u8::try_from(signal).expect("standard shutdown signal")];
        let mut reply = [0];
        self.socket.send(&request).is_ok()
            && self.socket.recv(&mut reply).is_ok_and(|n| n == 1)
            && reply == request
    }

    /// A witness is a fork of its supervisor, with its own short name.
    pub(super) fn supervisor_of(pid: i32) -> Option<i32> {
        let comm = std::fs::read(format!("/proc/{pid}/comm")).ok()?;
        if comm.trim_ascii_end() != NAME.to_bytes() {
            return None;
        }
        let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
        let parent = crate::subreaper::parse_ppid(&String::from_utf8_lossy(&stat))?;
        let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
        let owner = std::fs::read_link(format!("/proc/{parent}/exe")).ok()?;
        (exe == owner).then_some(parent)
    }
}

// SAFETY: called only in the post-fork child with all signals blocked and
// its private socket on fd 0. Each request asks about one standard signal.
unsafe fn answer_signals() -> ! {
    unsafe {
        let mut byte = READY;
        while libc::write(0, (&raw const byte).cast(), 1) == 1
            && libc::read(0, (&raw mut byte).cast(), 1) == 1
        {
            let mut set = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, i32::from(byte));
            let delivery = libc::timespec {
                tv_sec: 0,
                tv_nsec: 20_000_000,
            };
            if libc::sigtimedwait(&set, std::ptr::null_mut(), &delivery) != i32::from(byte) {
                byte = 0;
            }
        }
        libc::_exit(0);
    }
}

impl Drop for Witness {
    fn drop(&mut self) {
        // SAFETY: signal only our own unreaped child.
        unsafe {
            if libc::waitpid(self.pid, std::ptr::null_mut(), libc::WNOHANG) == 0 {
                libc::kill(self.pid, libc::SIGKILL);
                libc::waitpid(self.pid, std::ptr::null_mut(), 0);
            }
        }
    }
}
