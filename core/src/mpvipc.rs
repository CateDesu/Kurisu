use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::time::Duration;

/// Unix checks this deadline between reads. Windows also applies it to pipe I/O.
const QUERY_DEADLINE: std::time::Duration = std::time::Duration::from_secs(3);
const MAX_REPLY_BYTES: usize = 1024 * 1024;

#[cfg(unix)]
const IO_TIMEOUT: Duration = Duration::from_millis(500);

/// Property indices also identify their IPC replies.
const IDX_PAUSE: usize = 1;
const IDX_PATH: usize = 2;
const IDX_TITLE: usize = 3;
const IDX_FILENAME: usize = 4;
const IDX_DURATION: usize = 5;
const IDX_POSITION: usize = 6;
const IDX_WORKING_DIR: usize = 7;
const IDX_EOF: usize = 8;
const IDX_PLAYLIST: usize = 9;
const IDX_FINAL_PATH: usize = 10;
const IDX_SPEED: usize = 11;
const PROPS: [(&str, usize); 11] = [
    ("pause", IDX_PAUSE),
    ("path", IDX_PATH),
    ("media-title", IDX_TITLE),
    ("filename", IDX_FILENAME),
    ("duration", IDX_DURATION),
    ("time-pos", IDX_POSITION),
    ("working-directory", IDX_WORKING_DIR),
    ("eof-reached", IDX_EOF),
    ("playlist", IDX_PLAYLIST),
    ("speed", IDX_SPEED),
    ("path", IDX_FINAL_PATH),
];

pub(crate) struct MpvSnapshot {
    pub endpoint: Option<PathBuf>,
    pub process_id: Option<u32>,
    pub playlist_entry_id: Option<u64>,
    pub playing: bool,
    pub eof_reached: bool,
    pub path: String,
    pub media_title: String,
    pub filename: String,
    pub duration_us: i64,
    pub position_us: i64,
    pub rate: Option<f64>,
}

pub(crate) fn probe(paths: &[PathBuf]) -> Vec<MpvSnapshot> {
    let mut snapshots = Vec::new();
    for p in paths {
        #[cfg(unix)]
        if std::fs::metadata(p).is_err() {
            continue;
        }
        if let Some(mut snapshot) = probe_one(p) {
            snapshot.endpoint = Some(p.clone());
            snapshots.push(snapshot);
        }
    }
    snapshots
}

#[cfg(unix)]
fn probe_one(path: &Path) -> Option<MpvSnapshot> {
    use socket2::{Domain, SockAddr, Socket, Type};
    use std::os::unix::net::UnixStream;
    let socket = Socket::new(Domain::UNIX, Type::STREAM, None).ok()?;
    socket
        .connect_timeout(&SockAddr::unix(path).ok()?, IO_TIMEOUT)
        .ok()?;
    let stream: UnixStream = socket.into();
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let writer = stream.try_clone().ok()?;
    #[cfg(target_os = "linux")]
    let process_id = {
        use std::os::fd::AsRawFd;
        let mut credentials = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = std::mem::size_of_val(&credentials) as libc::socklen_t;
        // SAFETY: The buffer and its length match the kernel's ucred result.
        let result = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut credentials as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        (result == 0 && len as usize == std::mem::size_of_val(&credentials) && credentials.pid > 0)
            .then_some(credentials.pid as u32)
    };
    #[cfg(not(target_os = "linux"))]
    let process_id = None;
    query(
        BufReader::new(stream),
        writer,
        std::time::Instant::now() + QUERY_DEADLINE,
    )
    .map(|snapshot| MpvSnapshot {
        process_id,
        ..snapshot
    })
}

#[cfg(windows)]
fn probe_one(path: &Path) -> Option<MpvSnapshot> {
    use std::io;
    use tokio::io::Interest;
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};

    struct Pipe<'a> {
        socket: NamedPipeClient,
        runtime: &'a ProbeRuntime,
        deadline: tokio::time::Instant,
    }

    impl Pipe<'_> {
        fn io(
            &self,
            interest: Interest,
            mut operation: impl FnMut() -> io::Result<usize>,
        ) -> io::Result<usize> {
            self.runtime.block_on(async {
                tokio::time::timeout_at(self.deadline, async {
                    loop {
                        self.socket.ready(interest).await?;
                        match operation() {
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                            result => return result,
                        }
                    }
                })
                .await
                .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
            })
        }
    }

    impl io::Read for &Pipe<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.io(Interest::READABLE, || self.socket.try_read(buf))
        }
    }

    impl Write for &Pipe<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.io(Interest::WRITABLE, || self.socket.try_write(buf))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let runtime = probe_runtime()?;
    let deadline = std::time::Instant::now() + QUERY_DEADLINE;
    let open_deadline = tokio::time::Instant::from_std(
        std::time::Instant::now() + std::time::Duration::from_millis(250),
    );
    let socket = runtime
        .block_on(async {
            const ERROR_PIPE_BUSY: i32 = 231;
            tokio::time::timeout_at(open_deadline, async {
                loop {
                    match ClientOptions::new().open(path) {
                        Ok(socket) => return Ok(socket),
                        Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                        }
                        Err(error) => return Err(error),
                    }
                }
            })
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
        })
        .ok()?;
    // Dropping overlapped I/O closes a stalled pipe so the next probe can retry.
    let pipe = Pipe {
        socket,
        runtime: &runtime,
        deadline: deadline.into(),
    };
    query(BufReader::new(&pipe), &pipe, deadline)
}

#[cfg(any(windows, test))]
enum ProbeRuntime {
    Shared(tokio::runtime::Handle),
    Local(tokio::runtime::Runtime),
}

#[cfg(any(windows, test))]
impl ProbeRuntime {
    #[cfg(test)]
    fn handle(&self) -> &tokio::runtime::Handle {
        match self {
            Self::Shared(handle) => handle,
            Self::Local(runtime) => runtime.handle(),
        }
    }

    fn block_on<F: std::future::Future>(&self, future: F) -> F::Output {
        match self {
            Self::Shared(handle) => handle.block_on(future),
            Self::Local(runtime) => runtime.block_on(future),
        }
    }
}

#[cfg(any(windows, test))]
fn probe_runtime() -> Option<ProbeRuntime> {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread {
            return Some(ProbeRuntime::Shared(handle));
        }
    }
    // A current-thread handle alone cannot drive pipe I/O or deadlines.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    Some(ProbeRuntime::Local(runtime))
}

fn query<R: BufRead, W: Write>(
    mut reader: R,
    mut writer: W,
    deadline: std::time::Instant,
) -> Option<MpvSnapshot> {
    let mut out = String::new();
    for (prop, id) in PROPS {
        out.push_str(&format!(
            "{{\"command\":[\"get_property\",\"{prop}\"],\"request_id\":{id}}}\n"
        ));
    }
    writer.write_all(out.as_bytes()).ok()?;
    writer.flush().ok()?;

    let mut vals = [const { None }; PROPS.len() + 1];
    let mut received = [false; PROPS.len() + 1];
    let mut answered = 0;
    while let Some(line) = read_reply(&mut reader, deadline) {
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(&line) else {
            continue;
        };
        if let Some(event) = v.get("event") {
            if answered > 0
                && matches!(
                    event.as_str(),
                    Some("start-file" | "end-file" | "file-loaded")
                )
            {
                return None;
            }
            continue;
        }
        let Some(rid) = v.get("request_id").and_then(|x| x.as_u64()) else {
            continue;
        };
        if rid == 0 || rid >= vals.len() as u64 || received[rid as usize] {
            continue;
        }
        received[rid as usize] = true;
        let ok = v.get("error").and_then(|e| e.as_str()) == Some("success");
        vals[rid as usize] = ok.then(|| v.get("data").cloned()).flatten();
        answered += 1;
        if answered == PROPS.len() {
            break;
        }
    }
    if received[IDX_FINAL_PATH] && vals[IDX_PATH] != vals[IDX_FINAL_PATH] {
        return None;
    }
    // Older peers may omit the optional properties.
    if (IDX_PAUSE..=IDX_POSITION).all(|id| received[id]) {
        return build_snapshot(&vals);
    }
    None
}

fn read_reply(reader: &mut impl BufRead, deadline: std::time::Instant) -> Option<Vec<u8>> {
    let mut line = Vec::new();
    loop {
        if std::time::Instant::now() >= deadline {
            return None;
        }
        let bytes = reader.fill_buf().ok()?;
        if bytes.is_empty() {
            return None;
        }
        let newline = bytes.iter().position(|b| *b == b'\n');
        let count = newline.map_or(bytes.len(), |n| n + 1);
        if line.len() + count > MAX_REPLY_BYTES {
            return None;
        }
        line.extend_from_slice(&bytes[..count]);
        reader.consume(count);
        if newline.is_some() {
            return Some(line);
        }
    }
}

fn build_snapshot(vals: &[Option<serde_json::Value>; PROPS.len() + 1]) -> Option<MpvSnapshot> {
    let paused = vals[IDX_PAUSE].as_ref().and_then(|v| v.as_bool())?;
    let eof_reached = vals[IDX_EOF].as_ref().and_then(|v| v.as_bool()) == Some(true);
    let path = vals[IDX_PATH].as_ref().and_then(|v| v.as_str())?;
    if path.is_empty() {
        return None;
    }
    let str_at = |i: usize| {
        vals[i]
            .as_ref()
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    let secs_to_us = |i: usize| {
        vals[i]
            .as_ref()
            .and_then(|v| v.as_f64())
            .map(|seconds| seconds * 1_000_000.0)
            .filter(|micros| (0.0..i64::MAX as f64).contains(micros))
            .map(|micros| micros.round() as i64)
    };
    let working_dir = str_at(IDX_WORKING_DIR);
    let resolved_path = if !path.contains("://")
        && !std::path::Path::new(path).is_absolute()
        && !working_dir.is_empty()
    {
        std::path::Path::new(&working_dir)
            .join(path)
            .to_string_lossy()
            .into_owned()
    } else {
        path.to_string()
    };
    let position = secs_to_us(IDX_POSITION);
    let playlist_entry_id = vals[IDX_PLAYLIST]
        .as_ref()
        .and_then(|playlist| playlist.as_array())
        .and_then(|entries| {
            entries.iter().find(|entry| {
                entry.get("playing").and_then(|playing| playing.as_bool()) == Some(true)
            })
        })
        .and_then(|entry| entry.get("id"))
        .and_then(|id| id.as_u64());
    Some(MpvSnapshot {
        endpoint: None,
        process_id: None,
        playlist_entry_id,
        playing: !paused && !eof_reached,
        eof_reached,
        path: resolved_path,
        media_title: str_at(IDX_TITLE),
        filename: str_at(IDX_FILENAME),
        duration_us: position.and_then(|_| secs_to_us(IDX_DURATION)).unwrap_or(0),
        position_us: position.unwrap_or(0),
        rate: vals[IDX_SPEED].as_ref().and_then(|v| v.as_f64()),
    })
}

pub(crate) fn default_socket_paths() -> Vec<PathBuf> {
    #[cfg(unix)]
    {
        default_socket_paths_from_env(
            std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
            std::env::var_os("HOME").as_deref(),
        )
    }
    #[cfg(windows)]
    {
        vec![
            PathBuf::from(r"\\.\pipe\mpvsocket"),
            PathBuf::from(r"\\.\pipe\mpv-socket"),
        ]
    }
}

#[cfg(unix)]
fn default_socket_paths_from_env(
    xdg: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Vec<PathBuf> {
    let mut v = vec![PathBuf::from("/tmp/mpvsocket")];
    if let Some(xdg) = xdg
        .filter(|value| !value.is_empty())
        .map(Path::new)
        .filter(|path| path.is_absolute())
    {
        v.push(xdg.join("mpv.sock"));
    }
    if let Some(home) = home
        .filter(|value| !value.is_empty())
        .map(Path::new)
        .filter(|path| path.is_absolute())
    {
        v.push(home.join(".cache/mpv/socket"));
        v.push(home.join(".config/mpv/socket"));
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::Duration;

    #[tokio::test]
    async fn current_thread_callers_keep_the_local_driver_fallback() {
        tokio::task::spawn_blocking(|| {
            let runtime = probe_runtime().unwrap();
            assert!(matches!(runtime, ProbeRuntime::Local(_)));
            let _entered = runtime.handle().enter();
            runtime.block_on(async {
                tokio::time::sleep(Duration::from_millis(1)).await;
            });
        })
        .await
        .unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_stalled_windows_pipe_closes_and_recovers_without_restarting() {
        windows_pipe_recovery(false);
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_stalled_windows_pipe_recovers_on_the_shared_runtime() {
        tokio::task::spawn_blocking(|| windows_pipe_recovery(true))
            .await
            .unwrap();
    }

    #[cfg(windows)]
    fn windows_pipe_recovery(shared: bool) {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
        use tokio::net::windows::named_pipe::ServerOptions;

        let path = PathBuf::from(format!(
            r"\\.\pipe\kurisu-mpv-recovery-{}-{shared}",
            std::process::id()
        ));
        let missing = PathBuf::from(format!(
            r"\\.\pipe\kurisu-mpv-recovery-{}-{shared}-missing",
            std::process::id()
        ));
        let server_path = path.clone();
        let (ready, wait) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    let pipe = ServerOptions::new().create(&server_path).unwrap();
                    ready.send(()).unwrap();
                    tokio::time::timeout(Duration::from_secs(5), pipe.connect())
                        .await
                        .unwrap()
                        .unwrap();
                    let mut reader = tokio::io::BufReader::new(pipe);
                    for (property, id) in PROPS {
                        let mut line = String::new();
                        tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
                            .await
                            .unwrap()
                            .unwrap();
                        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                        assert_eq!(
                            request["command"],
                            serde_json::json!(["get_property", property])
                        );
                        assert_eq!(request["request_id"], id);
                    }
                    let closed = matches!(
                        tokio::time::timeout(
                            QUERY_DEADLINE + Duration::from_secs(2),
                            reader.read_u8()
                        )
                        .await,
                        Ok(Err(_))
                    );
                    let mut pipe = reader.into_inner();
                    pipe.disconnect().unwrap();
                    ready.send(()).unwrap();
                    if matches!(
                        tokio::time::timeout(Duration::from_secs(2), pipe.connect()).await,
                        Ok(Ok(()))
                    ) {
                        let mut reader = tokio::io::BufReader::new(&mut pipe);
                        for _ in PROPS {
                            tokio::time::timeout(
                                Duration::from_secs(2),
                                reader.read_line(&mut String::new()),
                            )
                            .await
                            .unwrap()
                            .unwrap();
                        }
                        let reply = [
                            ok(IDX_PAUSE, "false"),
                            ok(IDX_PATH, r#""C:\\Anime\\Some Show - 03.mkv""#),
                            ok(IDX_TITLE, r#""Some Show - 03""#),
                            ok(IDX_FILENAME, r#""Some Show - 03.mkv""#),
                            ok(IDX_DURATION, "1200"),
                            ok(IDX_POSITION, "1100"),
                        ]
                        .concat();
                        for fragment in reply.as_bytes().chunks(17) {
                            pipe.write_all(fragment).await.unwrap();
                            tokio::time::sleep(Duration::from_millis(2)).await;
                        }
                        let _ = tokio::time::timeout(Duration::from_secs(2), pipe.read_u8()).await;
                    }
                    closed
                })
        });
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(probe(std::slice::from_ref(&path)).is_empty());
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        let recovered = probe(&[missing, path]);
        let closed = server.join().unwrap();
        assert!(closed, "the timed out probe left its pipe open");
        assert_eq!(
            recovered.len(),
            1,
            "a recovered MPV must be detected on the next tick"
        );
        assert_eq!(recovered[0].position_us, 1_100_000_000);
        assert_eq!(recovered[0].duration_us, 1_200_000_000);
        assert!(recovered[0].playing);
    }

    #[cfg(windows)]
    #[test]
    fn a_transiently_busy_windows_pipe_retries_and_reads_snapshot() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
        use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};

        let path = PathBuf::from(format!(r"\\.\pipe\kurisu-mpv-busy-{}", std::process::id()));
        let server_path = path.clone();
        let (ready, wait) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    let pipe = ServerOptions::new()
                        .first_pipe_instance(true)
                        .create(&server_path)
                        .unwrap();
                    let occupier = ClientOptions::new().open(&server_path).unwrap();
                    pipe.connect().await.unwrap();
                    ready.send(()).unwrap();
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    let mut next = ServerOptions::new().create(&server_path).unwrap();
                    if matches!(
                        tokio::time::timeout(Duration::from_secs(2), next.connect()).await,
                        Ok(Ok(()))
                    ) {
                        drop(occupier);
                        drop(pipe);
                        let mut reader = tokio::io::BufReader::new(&mut next);
                        for _ in PROPS {
                            tokio::time::timeout(
                                Duration::from_secs(2),
                                reader.read_line(&mut String::new()),
                            )
                            .await
                            .unwrap()
                            .unwrap();
                        }
                        let reply = [
                            ok(IDX_PAUSE, "false"),
                            ok(IDX_PATH, r#""C:\\Anime\\Some Show - 04.mkv""#),
                            ok(IDX_TITLE, r#""Some Show - 04""#),
                            ok(IDX_FILENAME, r#""Some Show - 04.mkv""#),
                            ok(IDX_DURATION, "1200"),
                            ok(IDX_POSITION, "600"),
                        ]
                        .concat();
                        next.write_all(reply.as_bytes()).await.unwrap();
                        let _ = tokio::time::timeout(Duration::from_secs(2), next.read_u8()).await;
                    }
                })
        });
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        let snapshots = probe(std::slice::from_ref(&path));
        server.join().unwrap();
        assert_eq!(
            snapshots.len(),
            1,
            "transiently busy MPV pipe should retry and return a snapshot"
        );
        assert_eq!(snapshots[0].position_us, 600_000_000);
    }

    #[cfg(unix)]
    #[test]
    fn probe_connects_to_non_utf8_unix_socket_path() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::net::UnixListener;

        let dir_name = format!("kurisu-mpv-nonutf8-{}", std::process::id());
        let mut raw_dir = dir_name.into_bytes();
        raw_dir.push(0xFF);
        let dir = std::env::temp_dir().join(OsStr::from_bytes(&raw_dir));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("mpv.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();

        let server = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            let stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if std::time::Instant::now() >= deadline {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("{error}"),
                }
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            for _ in PROPS {
                reader.read_line(&mut String::new()).unwrap();
            }
            let lines = [
                ok(IDX_PAUSE, "false"),
                ok(IDX_PATH, "\"/f.mkv\""),
                ok(IDX_TITLE, "\"f\""),
                ok(IDX_FILENAME, "\"f.mkv\""),
                ok(IDX_DURATION, "60"),
                ok(IDX_POSITION, "10"),
            ]
            .concat();
            (&stream).write_all(lines.as_bytes()).unwrap();
        });

        let discovered = default_socket_paths_from_env(Some(dir.as_os_str()), None);
        assert!(discovered.contains(&sock));
        let snapshots = probe(std::slice::from_ref(&sock));
        server.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].endpoint.as_ref(), Some(&sock));
    }

    fn ok(id: usize, data: &str) -> String {
        format!("{{\"data\":{data},\"request_id\":{id},\"error\":\"success\"}}\n")
    }

    #[cfg(unix)]
    #[test]
    fn probes_a_live_mpv() {
        struct Player {
            child: std::process::Child,
            dir: std::path::PathBuf,
        }

        impl Drop for Player {
            fn drop(&mut self) {
                self.child.kill().ok();
                self.child.wait().ok();
                std::fs::remove_dir_all(&self.dir).ok();
            }
        }

        let dir = std::env::temp_dir().join(format!("kurisu-mpv-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("t.wav");
        // Five seconds of silence as 8 kHz, 8 bit mono PCM.
        let data_len = 40_000_u32;
        let mut wav_bytes = Vec::new();
        wav_bytes.extend_from_slice(b"RIFF");
        wav_bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav_bytes.extend_from_slice(b"WAVEfmt ");
        wav_bytes.extend_from_slice(&16_u32.to_le_bytes());
        wav_bytes.extend_from_slice(&1_u16.to_le_bytes()); // PCM
        wav_bytes.extend_from_slice(&1_u16.to_le_bytes()); // mono
        wav_bytes.extend_from_slice(&8000_u32.to_le_bytes());
        wav_bytes.extend_from_slice(&8000_u32.to_le_bytes()); // byte rate
        wav_bytes.extend_from_slice(&1_u16.to_le_bytes()); // block align
        wav_bytes.extend_from_slice(&8_u16.to_le_bytes()); // bits
        wav_bytes.extend_from_slice(b"data");
        wav_bytes.extend_from_slice(&data_len.to_le_bytes());
        wav_bytes.extend(std::iter::repeat_n(128_u8, data_len as usize));
        std::fs::write(&wav, wav_bytes).unwrap();

        let sock = dir.join("sock");
        let mut cmd = std::process::Command::new("mpv");
        // MPV requires the socket argument in the =value form.
        let mut ipc_arg = std::ffi::OsString::from("--input-ipc-server=");
        ipc_arg.push(&sock);
        cmd.arg("--no-config")
            .arg("--load-scripts=no")
            .arg("--no-resume-playback")
            .arg("--vo=null")
            .arg("--ao=null")
            .arg("--speed=3")
            .arg("--loop-file=inf")
            .arg(&ipc_arg)
            .arg(&wav);
        // Do not let Cargo's library path override MPV's system libraries.
        cmd.env_remove("LD_LIBRARY_PATH");
        cmd.stdin(std::process::Stdio::null());
        cmd.stdout(std::process::Stdio::null());
        let mut player = Player {
            child: cmd
                .spawn()
                .expect("install MPV to run the IPC integration test"),
            dir,
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let snap = loop {
            assert!(
                player.child.try_wait().unwrap().is_none(),
                "MPV exited before playback started"
            );
            if let Some(snap) = probe_one(&sock) {
                if snap.position_us > 0 {
                    break snap;
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "MPV did not start playback"
            );
            std::thread::sleep(Duration::from_millis(25));
        };

        assert!(snap.playing);
        assert!(snap.path.ends_with("t.wav"));
        assert_eq!(snap.duration_us, 5_000_000);
        assert_eq!(snap.rate, Some(3.0));
        #[cfg(target_os = "linux")]
        assert_eq!(snap.process_id, Some(player.child.id()));

        let first_entry = snap.playlist_entry_id.unwrap();
        let mut controller = std::os::unix::net::UnixStream::connect(&sock).unwrap();
        writeln!(
            controller,
            "{}",
            serde_json::json!({"command": ["loadfile", wav.to_str().unwrap(), "replace"]})
        )
        .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(reloaded) = probe_one(&sock) {
                if reloaded
                    .playlist_entry_id
                    .is_some_and(|id| id != first_entry)
                {
                    assert_eq!(reloaded.path, snap.path);
                    assert_eq!(reloaded.process_id, snap.process_id);
                    break;
                }
            }
            assert!(std::time::Instant::now() < deadline, "MPV did not reload");
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}
