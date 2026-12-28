//! Keep lazy sccache starts outside the agent scope. A client automatically
//! starts a server on a refused connection. Point it at a listener owned by
//! the launcher so only the launcher ever has to start the shared server.
//! The client and any local compilation stay in the agent scope.

use super::{
    server_command, shared_server_executable, PROBE_TIMEOUT, REAL_WRAPPER_ENV, WRAPPER_ENV,
};
use std::io::{self, ErrorKind, Write};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener as StdListener};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpStream, UnixListener, UnixStream};
use tokio::runtime::{Builder, Runtime};
use tokio::sync::Mutex;

const UDS: &str = "SCCACHE_SERVER_UDS";
const PREFIX: &str = "loom-sccache-";

pub(super) fn inherited() -> bool {
    std::env::var(UDS).is_ok_and(|addr| addr.starts_with(r"\x00loom-sccache-"))
}

/// The runtime lives for the launch. Abstract sockets disappear even on
/// SIGKILL, and their names cannot collide across steps or hit PATH_MAX.
pub(in crate::worker_spawn) fn install(
    command: &mut Command,
    log: &mut dyn Write,
) -> Option<Runtime> {
    if inherited()
        || crate::worker_spawn::nonempty_env("LOOM_SPAWN_CONTAINERIZED").is_some()
        || crate::worker_spawn::nonempty_env("LOOM_AGENT_SCOPE").as_deref() == Some("0")
    {
        return None;
    }
    // The shim names the real wrapper. Where it could not be installed the
    // worker still runs the ambient one, which needs the relay just as much.
    let wrapper = command
        .get_envs()
        .find_map(|(key, value)| (key == REAL_WRAPPER_ENV).then_some(value).flatten())
        .map(PathBuf::from)
        .or_else(shared_server_executable)?;
    match bind(wrapper) {
        Ok((runtime, address)) => {
            command.env(UDS, address);
            Some(runtime)
        }
        Err(error) => {
            // Without the relay a lazy start would put the shared server in
            // this step's scope. An empty wrapper makes cargo compile uncached.
            command.env(WRAPPER_ENV, "");
            let _ = writeln!(
                log,
                "# LOOM_SCCACHE_SERVER relay unavailable: {error} — compiling uncached"
            );
            None
        }
    }
}

fn bind(wrapper: PathBuf) -> io::Result<(Runtime, String)> {
    let name = format!("{PREFIX}{}", uuid::Uuid::new_v4());
    let address = SocketAddr::from_abstract_name(name.as_bytes())?;
    let listener = StdListener::bind_addr(&address)?;
    listener.set_nonblocking(true)?;
    let runtime = Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let listener = {
        let _guard = runtime.enter();
        UnixListener::from_std(listener)
    };
    let listener = match listener {
        Ok(listener) => listener,
        Err(error) => {
            runtime.shutdown_background();
            return Err(error);
        }
    };
    let server = Arc::new(Server {
        wrapper,
        startup: Mutex::new(()),
    });
    runtime.spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            // SAFETY: geteuid reads the current process's credentials.
            if !client
                .peer_cred()
                .is_ok_and(|cred| cred.uid() == unsafe { libc::geteuid() })
            {
                continue;
            }
            let server = Arc::clone(&server);
            tokio::spawn(async move {
                if let Err(error) = server.forward(client).await {
                    eprintln!("sccache relay: {error}");
                }
            });
        }
    });
    Ok((runtime, format!(r"\x00{name}")))
}

struct Server {
    wrapper: PathBuf,
    startup: Mutex<()>,
}

impl Server {
    async fn forward(&self, mut client: UnixStream) -> io::Result<()> {
        // Use the launcher's original endpoint. Only the worker's command
        // gets the relay address, so the server never connects back to us.
        if let Ok(path) = std::env::var(UDS) {
            let path = path
                .strip_prefix(r"\x00")
                .map_or_else(|| path.clone(), |name| format!("\0{name}"));
            let mut upstream = self.connect(|| UnixStream::connect(&path)).await?;
            tokio::io::copy_bidirectional(&mut client, &mut upstream).await?;
        } else {
            let port = std::env::var("SCCACHE_SERVER_PORT")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(4226);
            let mut upstream = self
                .connect(|| TcpStream::connect(("127.0.0.1", port)))
                .await?;
            tokio::io::copy_bidirectional(&mut client, &mut upstream).await?;
        }
        Ok(())
    }

    async fn connect<T, F>(&self, connect: impl Fn() -> F) -> io::Result<T>
    where
        F: std::future::Future<Output = io::Result<T>>,
    {
        // Serialize only startup, never the compile streams. The launcher's
        // waitpid(-1) owns reaping, including this short-lived start command.
        let _startup = self.startup.lock().await;
        match connect().await {
            Err(error)
                if matches!(error.kind(), ErrorKind::ConnectionRefused | ErrorKind::NotFound) => {}
            result => return result,
        }
        let stable = crate::native_state_reclaim::shared_sccache_tmp();
        super::ensure_private_dir(&stable)?;
        server_command(&self.wrapper, &stable)
            .stderr(Stdio::null())
            .spawn()?;
        let deadline = tokio::time::Instant::now() + PROBE_TIMEOUT;
        loop {
            tokio::time::sleep(Duration::from_millis(50)).await;
            match connect().await {
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::ConnectionRefused | ErrorKind::NotFound
                    ) && tokio::time::Instant::now() < deadline => {}
                result => return result,
            }
        }
    }
}
