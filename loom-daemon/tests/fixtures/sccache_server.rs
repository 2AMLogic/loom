//! Stand-in for sccache's client and daemon. Use the same executable for
//! both, as the subreaper identifies the shared server by exe and env.
use std::env;
use std::io::{Read, Write};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn wait_for(file: &Path) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !file.exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn start_server() {
    Command::new(env::current_exe().unwrap())
        .env("SCCACHE_START_SERVER", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
}

fn main() {
    let root = PathBuf::from(env::var_os("CACHE_FIXTURE").unwrap());
    let scope = PathBuf::from(env::var_os("LOOM_AGENT_SCOPE_CGROUP_FILE").unwrap());
    let address = env::var("SCCACHE_SERVER_UDS").unwrap();
    if env::var_os("SCCACHE_START_SERVER").is_some() {
        let listener = UnixListener::bind(address).unwrap();
        std::fs::write(root.join("server-scope"), scope.as_os_str().as_encoded_bytes()).unwrap();
        std::fs::write(root.join("ready"), b"").unwrap();
        listener.set_nonblocking(true).unwrap();
        for job in ["A", "B"] {
            wait_for(&root.join(format!("client-{job}")));
            let deadline = Instant::now() + Duration::from_secs(60);
            let mut client = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline);
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    Err(e) => panic!("{e}"),
                }
            };
            client
                .set_read_timeout(Some(Duration::from_secs(60)))
                .unwrap();
            let mut request = [0];
            client.read_exact(&mut request).unwrap();
            assert_eq!(request, job.as_bytes());
            if job == "B" {
                std::fs::write(root.join("compiling"), b"").unwrap();
                wait_for(&root.join("stopped"));
                assert!(scope.exists(), "stopping the scope killed the server");
                std::fs::write(root.join("object"), b"").unwrap();
            }
            client.write_all(b"OK").unwrap();
        }
    } else if env::args().nth(1).as_deref() == Some("--start-server") {
        if root.join("cold").exists() && !root.join("ready").exists() {
            start_server();
        }
    } else {
        let job = env::var("JOB").unwrap();
        std::fs::write(root.join(format!("client-{job}")), scope.as_os_str().as_encoded_bytes())
            .unwrap();
        let mut client = if let Some(name) = address.strip_prefix(r"\x00") {
            UnixStream::connect_addr(&SocketAddr::from_abstract_name(name).unwrap()).unwrap()
        } else {
            // Without the relay, the first client starts the shared server
            // itself, inheriting the disposable scope.
            if !root.join("ready").exists() {
                start_server();
                wait_for(&root.join("ready"));
            }
            UnixStream::connect(address).unwrap()
        };
        client
            .set_read_timeout(Some(Duration::from_secs(70)))
            .unwrap();
        client.write_all(job.as_bytes()).unwrap();
        let mut response = [0; 2];
        client.read_exact(&mut response).unwrap();
        assert_eq!(&response, b"OK");
    }
}
