use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[cfg(unix)]
type Socket = tokio::net::UnixStream;
#[cfg(windows)]
type Socket = tokio::net::windows::named_pipe::NamedPipeClient;

static NONCE: AtomicU64 = AtomicU64::new(0);
const MAX_FRAME_BYTES: usize = 1024 * 1024;

pub(super) struct Client {
    socket: Socket,
    incoming: Vec<u8>,
    activity_nonce: Option<String>,
}

pub(super) enum Received {
    Ping(Vec<u8>),
    ActivityAccepted,
    Other,
}

impl Client {
    pub(super) async fn connect(paths: &[PathBuf], id: &str) -> io::Result<Self> {
        let mut last_error = io::Error::new(io::ErrorKind::NotFound, "Discord IPC unavailable");
        for path in paths {
            match tokio::time::timeout(
                std::time::Duration::from_millis(500),
                Self::connect_one(path, id),
            )
            .await
            {
                Ok(Ok(client)) => return Ok(client),
                Ok(Err(error)) => last_error = error,
                Err(_) => {
                    last_error =
                        io::Error::new(io::ErrorKind::TimedOut, "Discord handshake timed out")
                }
            }
        }
        Err(last_error)
    }

    async fn connect_one(path: &std::path::Path, id: &str) -> io::Result<Self> {
        #[cfg(unix)]
        let socket = Socket::connect(path).await?;
        #[cfg(windows)]
        let socket = tokio::time::timeout(std::time::Duration::from_millis(200), async {
            const ERROR_PIPE_BUSY: i32 = 231;
            loop {
                match tokio::net::windows::named_pipe::ClientOptions::new().open(path) {
                    Ok(socket) => return Ok(socket),
                    Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    }
                    Err(error) => return Err(error),
                }
            }
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Discord pipe busy"))??;
        let mut client = Self {
            socket,
            incoming: Vec::new(),
            activity_nonce: None,
        };
        client.send(0, &json!({"v": 1, "client_id": id})).await?;
        let (opcode, body) = client.read_frame(true).await?;
        if opcode != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid Discord handshake",
            ));
        }
        let reply: Value = serde_json::from_slice(&body)?;
        if reply["evt"] != "READY" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Discord was not ready",
            ));
        }
        Ok(client)
    }

    async fn send(&mut self, opcode: u32, payload: &Value) -> io::Result<()> {
        let body = serde_json::to_vec(payload)?;
        self.send_bytes(opcode, &body).await
    }

    async fn send_bytes(&mut self, opcode: u32, body: &[u8]) -> io::Result<()> {
        self.socket.write_all(&opcode.to_le_bytes()).await?;
        self.socket
            .write_all(&(body.len() as u32).to_le_bytes())
            .await?;
        self.socket.write_all(body).await?;
        self.socket.flush().await
    }

    async fn read_frame(&mut self, handshake: bool) -> io::Result<(u32, Vec<u8>)> {
        loop {
            if self.incoming.len() >= 8 {
                let opcode = u32::from_le_bytes(self.incoming[..4].try_into().unwrap());
                let size = u32::from_le_bytes(self.incoming[4..8].try_into().unwrap()) as usize;
                if (handshake && opcode != 1)
                    || !matches!(opcode, 1 | 3 | 4)
                    || size > MAX_FRAME_BYTES
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid Discord frame",
                    ));
                }
                if self.incoming.len() >= 8 + size {
                    let body = self.incoming[8..8 + size].to_vec();
                    self.incoming.drain(..8 + size);
                    return Ok((opcode, body));
                }
            }
            let mut chunk = [0; 4096];
            let read = self.socket.read(&mut chunk).await?;
            if read == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "Discord disconnected",
                ));
            }
            self.incoming.extend_from_slice(&chunk[..read]);
        }
    }

    pub(super) async fn receive(&mut self) -> io::Result<Received> {
        let (opcode, body) = self.read_frame(false).await?;
        if opcode == 3 {
            return Ok(Received::Ping(body));
        }
        if opcode == 1 {
            let payload: Value = serde_json::from_slice(&body)?;
            if payload["evt"] == "ERROR" {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Discord rejected activity",
                ));
            }
            if payload["cmd"] == "SET_ACTIVITY"
                && payload["evt"].is_null()
                && self
                    .activity_nonce
                    .as_deref()
                    .is_some_and(|nonce| payload["nonce"].as_str() == Some(nonce))
            {
                self.activity_nonce = None;
                return Ok(Received::ActivityAccepted);
            }
        }
        Ok(Received::Other)
    }

    pub(super) async fn pong(&mut self, body: &[u8]) -> io::Result<()> {
        self.send_bytes(4, body).await
    }

    pub(super) async fn set_activity(&mut self, activity: Value) -> io::Result<()> {
        let nonce = format!(
            "{}-{}",
            std::process::id(),
            NONCE.fetch_add(1, Ordering::Relaxed)
        );
        self.send(
            1,
            &json!({
                "cmd": "SET_ACTIVITY",
                "args": {"pid": std::process::id(), "activity": activity},
                "nonce": nonce,
            }),
        )
        .await?;
        self.activity_nonce = Some(nonce);
        Ok(())
    }
}

pub(super) fn socket_paths() -> Vec<PathBuf> {
    #[cfg(unix)]
    {
        socket_paths_from_env(
            [
                ("XDG_RUNTIME_DIR", std::env::var_os("XDG_RUNTIME_DIR")),
                ("TMPDIR", std::env::var_os("TMPDIR")),
                ("TMP", std::env::var_os("TMP")),
                ("TEMP", std::env::var_os("TEMP")),
            ],
            std::env::var_os("SNAP"),
        )
    }
    #[cfg(windows)]
    {
        (0..10)
            .map(|i| PathBuf::from(format!(r"\\.\pipe\discord-ipc-{i}")))
            .collect()
    }
}

#[cfg(unix)]
fn socket_paths_from_env(
    vars: [(&str, Option<std::ffi::OsString>); 4],
    snap: Option<std::ffi::OsString>,
) -> Vec<PathBuf> {
    let in_snap = snap.is_some_and(|value| !value.is_empty());
    let mut bases = Vec::new();
    for (key, value) in vars {
        let Some(value) = value.filter(|value| !value.is_empty()) else {
            continue;
        };
        let mut base = PathBuf::from(value);
        if !base.is_absolute() {
            continue;
        }
        if key == "XDG_RUNTIME_DIR"
            && in_snap
            && base
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("snap."))
        {
            if let Some(parent) = base.parent() {
                base = parent.to_path_buf();
            }
        }
        bases.push(base);
    }
    socket_paths_from_bases(bases)
}

#[cfg(unix)]
fn socket_paths_from_bases(mut bases: Vec<PathBuf>) -> Vec<PathBuf> {
    bases.push(PathBuf::from("/tmp"));
    let mut seen = std::collections::HashSet::new();
    let mut paths = Vec::new();
    for base in bases {
        if !seen.insert(base.clone()) {
            continue;
        }
        for i in 0..10 {
            for subpath in [
                "",
                "app/com.discordapp.Discord",
                "app/dev.vencord.Vesktop",
                ".flatpak/com.discordapp.Discord/xdg-run",
                ".flatpak/dev.vencord.Vesktop/xdg-run",
                "snap.discord-canary",
                "snap.discord",
            ] {
                paths.push(base.join(subpath).join(format!("discord-ipc-{i}")));
            }
        }
    }
    paths
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn optional_environment_paths_keep_a_unique_temporary_fallback() {
        let fallback = socket_paths_from_bases(vec![]);
        assert!(fallback.contains(&PathBuf::from("/tmp/discord-ipc-0")));
        assert_eq!(
            fallback,
            socket_paths_from_bases(vec![PathBuf::from("/tmp"), PathBuf::from("/tmp")])
        );
    }

    #[test]
    fn empty_relative_and_non_snap_xdg_env_paths_do_not_corrupt_socket_discovery() {
        let empty = socket_paths_from_env(
            [
                ("XDG_RUNTIME_DIR", Some("".into())),
                ("TMPDIR", Some("relative/dir".into())),
                ("TMP", Some("".into())),
                ("TEMP", None),
            ],
            None,
        );
        assert!(empty.iter().all(|path| path.is_absolute()));
        assert_eq!(empty, socket_paths_from_bases(vec![]));

        let inherited_snap = socket_paths_from_env(
            [
                ("XDG_RUNTIME_DIR", Some("/run/user/1000".into())),
                ("TMPDIR", None),
                ("TMP", None),
                ("TEMP", None),
            ],
            Some("/snap/code/current".into()),
        );
        assert!(inherited_snap.contains(&PathBuf::from("/run/user/1000/discord-ipc-0")));
        assert!(inherited_snap.contains(&PathBuf::from(
            "/run/user/1000/app/com.discordapp.Discord/discord-ipc-0"
        )));
        assert!(!inherited_snap.contains(&PathBuf::from("/run/user/discord-ipc-0")));

        let inside_snap = socket_paths_from_env(
            [
                ("XDG_RUNTIME_DIR", Some("/run/user/1000/snap.kurisu".into())),
                ("TMPDIR", None),
                ("TMP", None),
                ("TEMP", None),
            ],
            Some("/snap/kurisu/1".into()),
        );
        assert!(inside_snap.contains(&PathBuf::from("/run/user/1000/discord-ipc-0")));
        assert!(inside_snap.contains(&PathBuf::from("/run/user/1000/snap.discord/discord-ipc-0")));
    }

    async fn handshake(socket: &mut tokio::net::UnixStream) {
        let mut header = [0; 8];
        socket.read_exact(&mut header).await.unwrap();
        assert_eq!(u32::from_le_bytes(header[..4].try_into().unwrap()), 0);
        let size = u32::from_le_bytes(header[4..].try_into().unwrap()) as usize;
        assert!(size <= MAX_FRAME_BYTES);
        let mut body = vec![0; size];
        socket.read_exact(&mut body).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"v": 1, "client_id": "test-client"})
        );
    }

    #[tokio::test]
    async fn malformed_handshake_frames_are_rejected_before_the_connection_timeout() {
        for (index, opcode, size) in [(0, 1u32, u32::MAX), (1, 2, 0), (2, 3, 100), (3, 4, 100)] {
            let path = std::env::temp_dir().join(format!(
                "kurisu-discord-frame-{}-{index}",
                std::process::id()
            ));
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            let connection = tokio::spawn({
                let path = path.clone();
                async move { Client::connect(&[path], "test-client").await }
            });
            let result = tokio::time::timeout(Duration::from_secs(2), async {
                let (mut socket, _) = listener.accept().await.unwrap();
                handshake(&mut socket).await;
                socket.write_all(&opcode.to_le_bytes()).await.unwrap();
                socket.write_all(&size.to_le_bytes()).await.unwrap();
                match connection.await.unwrap() {
                    Ok(_) => panic!("malformed handshake was accepted"),
                    Err(error) => assert_eq!(error.kind(), io::ErrorKind::InvalidData),
                }
                assert_eq!(socket.read(&mut [0]).await.unwrap(), 0);
            })
            .await;
            std::fs::remove_file(path).unwrap();
            result.unwrap();
        }
    }

    async fn reply(socket: &mut tokio::net::UnixStream, event: &str) {
        let body = format!("{{\"evt\":\"{event}\"}}");
        socket.write_all(&1u32.to_le_bytes()).await.unwrap();
        socket
            .write_all(&(body.len() as u32).to_le_bytes())
            .await
            .unwrap();
        socket.write_all(body.as_bytes()).await.unwrap();
    }

    #[tokio::test]
    async fn failed_and_stalled_endpoints_do_not_mask_a_ready_endpoint() {
        for stalled in [false, true] {
            let first_path = std::env::temp_dir().join(format!(
                "kurisu-discord-first-{}-{stalled}",
                std::process::id()
            ));
            let next_path = std::env::temp_dir().join(format!(
                "kurisu-discord-next-{}-{stalled}",
                std::process::id()
            ));
            let first = tokio::net::UnixListener::bind(&first_path).unwrap();
            let next = tokio::net::UnixListener::bind(&next_path).unwrap();
            let bad = tokio::spawn(async move {
                let (mut socket, _) = first.accept().await.unwrap();
                handshake(&mut socket).await;
                if !stalled {
                    reply(&mut socket, "ERROR").await;
                }
                let _ = socket.read(&mut [0]).await;
            });
            let good = tokio::spawn(async move {
                let (mut socket, _) = next.accept().await.unwrap();
                handshake(&mut socket).await;
                reply(&mut socket, "READY").await;
                let _ = socket.read(&mut [0]).await;
            });
            let result = tokio::time::timeout(
                Duration::from_secs(2),
                Client::connect(&[first_path.clone(), next_path.clone()], "test-client"),
            )
            .await;
            bad.abort();
            good.abort();
            std::fs::remove_file(first_path).unwrap();
            std::fs::remove_file(next_path).unwrap();
            assert!(matches!(result, Ok(Ok(_))), "stalled={stalled}");
        }
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::time::Duration;
    use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};

    #[tokio::test]
    async fn transiently_busy_windows_pipe_retries_within_handshake_window() {
        let path = PathBuf::from(format!(
            r"\\.\pipe\kurisu-discord-busy-{}",
            std::process::id()
        ));
        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&path)
            .unwrap();
        let occupier = ClientOptions::new().open(&path).unwrap();
        server.connect().await.unwrap();

        let connect = tokio::spawn({
            let path = path.clone();
            async move { Client::connect(&[path], "test-client").await }
        });
        let peer_path = path.clone();
        let peer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            let mut next = ServerOptions::new().create(&peer_path).unwrap();
            next.connect().await.unwrap();
            drop(occupier);
            drop(server);
            let mut header = [0; 8];
            next.read_exact(&mut header).await.unwrap();
            assert_eq!(u32::from_le_bytes(header[..4].try_into().unwrap()), 0);
            let size = u32::from_le_bytes(header[4..].try_into().unwrap()) as usize;
            let mut body = vec![0; size];
            next.read_exact(&mut body).await.unwrap();
            let ready = br#"{"evt":"READY"}"#;
            next.write_all(&1u32.to_le_bytes()).await.unwrap();
            next.write_all(&(ready.len() as u32).to_le_bytes())
                .await
                .unwrap();
            next.write_all(ready).await.unwrap();
            let _ = next.read(&mut [0]).await;
        });

        let result = tokio::time::timeout(Duration::from_secs(2), connect)
            .await
            .unwrap()
            .unwrap();
        peer.abort();
        assert!(
            result.is_ok(),
            "busy pipe should retry until ready: {:?}",
            result.err()
        );
    }

    #[tokio::test]
    async fn permanently_busy_windows_pipe_fails_over_before_slot_timeout() {
        let busy_path = PathBuf::from(format!(
            r"\\.\pipe\kurisu-discord-stuck-{}",
            std::process::id()
        ));
        let ready_path = PathBuf::from(format!(
            r"\\.\pipe\kurisu-discord-ready-{}",
            std::process::id()
        ));
        let busy_server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&busy_path)
            .unwrap();
        let occupier = ClientOptions::new().open(&busy_path).unwrap();
        busy_server.connect().await.unwrap();

        let mut ready_server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&ready_path)
            .unwrap();
        let peer = tokio::spawn(async move {
            ready_server.connect().await.unwrap();
            let mut header = [0; 8];
            ready_server.read_exact(&mut header).await.unwrap();
            assert_eq!(u32::from_le_bytes(header[..4].try_into().unwrap()), 0);
            let size = u32::from_le_bytes(header[4..].try_into().unwrap()) as usize;
            let mut body = vec![0; size];
            ready_server.read_exact(&mut body).await.unwrap();
            let ready = br#"{"evt":"READY"}"#;
            ready_server.write_all(&1u32.to_le_bytes()).await.unwrap();
            ready_server
                .write_all(&(ready.len() as u32).to_le_bytes())
                .await
                .unwrap();
            ready_server.write_all(ready).await.unwrap();
            let _ = ready_server.read(&mut [0]).await;
        });

        let started = std::time::Instant::now();
        let result = Client::connect(&[busy_path.clone(), ready_path], "test-client").await;
        let elapsed = started.elapsed();
        peer.abort();
        assert!(
            result.is_ok(),
            "busy slot should fail over to ready pipe: {:?}",
            result.err()
        );
        assert!(
            elapsed < Duration::from_millis(450),
            "busy slot open retry should cap at 200ms, took {elapsed:?}"
        );

        let single_started = std::time::Instant::now();
        let err = Client::connect(&[busy_path], "test-client")
            .await
            .err()
            .expect("permanently busy pipe must time out");
        let single_elapsed = single_started.elapsed();
        drop(occupier);
        drop(busy_server);
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(
            single_elapsed < Duration::from_millis(450),
            "single busy slot should time out on open sub-timeout, took {single_elapsed:?}"
        );
    }
}
