//! Presence follows detection independently of progress tracking. Announce only matched titles.

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tokio::sync::watch;
use tokio::time::Instant;

#[path = "discord_transport.rs"]
mod transport;

/// KURISU_DISCORD_CLIENT_ID overrides this for development.
const DEFAULT_CLIENT_ID: &str = "1544894569454506124";

#[derive(Clone)]
pub struct PresenceInfo {
    pub title: String,
    pub episode: Option<i64>,
    pub playing: bool,
    pub length_us: i64,
    pub position_us: i64,
    pub rate: f64,
    pub cover_url: Option<String>,
    pub total_episodes: Option<i64>,
}

struct Shown {
    title: String,
    episode: Option<i64>,
    playing: bool,
    rate: f64,
    /// Unix milliseconds. Seeks change this while steady playback leaves it nearly constant.
    end_ms: i64,
    cover_url: Option<String>,
    total_episodes: Option<i64>,
}

const SEEK_DRIFT_MS: i64 = 30_000;

#[derive(Default)]
struct Presence {
    client: Option<transport::Client>,
    endpoint: usize,
    shown: Option<Shown>,
    fail_count: u32,
    retry_at: Option<Instant>,
    ack_deadline: Option<Instant>,
}

const IPC_DEADLINE: Duration = Duration::from_secs(3);

fn backoff(fail_count: u32) -> Duration {
    match fail_count {
        0 | 1 => Duration::from_secs(30),
        2 => Duration::from_secs(120),
        _ => Duration::from_secs(600),
    }
}

fn client_id() -> String {
    std::env::var("KURISU_DISCORD_CLIENT_ID")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_CLIENT_ID.to_string())
}

pub async fn run(updates: watch::Receiver<Option<PresenceInfo>>) {
    run_worker(updates, transport::socket_paths(), IPC_DEADLINE, backoff).await;
}

async fn run_worker(
    mut updates: watch::Receiver<Option<PresenceInfo>>,
    paths: Vec<PathBuf>,
    deadline: Duration,
    retry_delay: fn(u32) -> Duration,
) {
    let mut presence = Presence::default();
    loop {
        let desired = updates.borrow_and_update().clone();
        let enabled = desired.is_some();
        tokio::select! {
            biased;
            result = tokio::time::timeout(deadline, presence.apply(desired, &paths, deadline)) => {
                if !matches!(result, Ok(Ok(()))) {
                    presence.failed(retry_delay);
                    log::debug!("Discord presence failed or timed out");
                }
            }
            changed = updates.changed() => {
                presence.clear();
                if changed.is_err() { break; }
                continue;
            }
        }
        loop {
            let wake_at = presence
                .ack_deadline
                .or(presence.retry_at.filter(|_| enabled));
            tokio::select! {
                biased;
                _ = async {
                    match wake_at {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                } => {
                    if presence.ack_deadline.is_some() {
                        presence.failed(retry_delay);
                        continue;
                    }
                    break;
                }
                changed = updates.changed() => {
                    if changed.is_err() { return; }
                    break;
                }
                received = async {
                    match presence.client.as_mut() {
                        Some(client) => client.receive().await,
                        None => std::future::pending().await,
                    }
                } => {
                    let result = match received {
                        Ok(transport::Received::Ping(payload)) => {
                            let client = presence.client.as_mut().unwrap();
                            let until = presence.ack_deadline.unwrap_or_else(|| Instant::now() + deadline);
                            tokio::time::timeout_at(until, client.pong(&payload)).await
                        }
                        Ok(transport::Received::ActivityAccepted) => {
                            presence.ack_deadline = None;
                            presence.fail_count = 0;
                            break;
                        }
                        Ok(transport::Received::Other) => continue,
                        Err(error) => Ok(Err(error)),
                    };
                    if !matches!(result, Ok(Ok(()))) {
                        presence.failed(retry_delay);
                    }
                }
            }
        }
    }
}

impl Presence {
    fn failed(&mut self, retry_delay: fn(u32) -> Duration) {
        if self.client.is_some() {
            self.endpoint += 1;
        }
        self.clear();
        self.fail_count = self.fail_count.saturating_add(1);
        self.retry_at = Some(Instant::now() + retry_delay(self.fail_count));
    }

    fn clear(&mut self) {
        self.shown = None;
        self.client = None;
        self.ack_deadline = None;
    }

    async fn apply(
        &mut self,
        desired: Option<PresenceInfo>,
        paths: &[PathBuf],
        deadline: Duration,
    ) -> std::io::Result<()> {
        match desired {
            // Keep one outstanding nonce and send the latest state after its acknowledgement.
            Some(_) if self.ack_deadline.is_some() => Ok(()),
            Some(d) => self.set(&d, paths, deadline).await,
            None => {
                self.clear();
                Ok(())
            }
        }
    }

    async fn set(
        &mut self,
        d: &PresenceInfo,
        paths: &[PathBuf],
        deadline: Duration,
    ) -> std::io::Result<()> {
        let end_ms = end_timestamp_ms(d);
        if self.client.is_some() && !changed(self.shown.as_ref(), d, end_ms) {
            return Ok(());
        }
        if let Some(t) = self.retry_at {
            if Instant::now() < t {
                return Ok(());
            }
        }
        if self.client.is_none() {
            let id = client_id();
            let (client, index) = transport::Client::connect(paths, &id, self.endpoint).await?;
            self.endpoint = index;
            self.client = Some(client);
        }
        let activity = build_activity(d, end_ms);
        let Some(client) = self.client.as_mut() else {
            return Ok(());
        };
        match client.set_activity(activity).await {
            Ok(()) => {
                self.ack_deadline = Some(Instant::now() + deadline);
                self.shown = Some(Shown {
                    title: d.title.clone(),
                    episode: d.episode,
                    playing: d.playing,
                    rate: d.rate,
                    end_ms,
                    cover_url: d.cover_url.clone(),
                    total_episodes: d.total_episodes,
                });
                self.retry_at = None;
                Ok(())
            }
            Err(e) => Err(e),
        }
    }
}

fn changed(shown: Option<&Shown>, d: &PresenceInfo, end_ms: i64) -> bool {
    let Some(s) = shown else {
        return true;
    };
    s.title != d.title
        || s.episode != d.episode
        || s.playing != d.playing
        || s.rate != d.rate
        || (s.end_ms - end_ms).abs() > SEEK_DRIFT_MS
        || s.cover_url != d.cover_url
        || s.total_episodes != d.total_episodes
}

pub(crate) fn playback_rate(rate: Option<f64>) -> f64 {
    rate.filter(|rate| rate.is_finite() && *rate > 0.0)
        .unwrap_or(1.0)
}

fn end_timestamp_ms(d: &PresenceInfo) -> i64 {
    if !d.playing || d.length_us <= 0 || d.position_us >= d.length_us {
        return 0;
    }
    let remaining_ms = (d.length_us.saturating_sub(d.position_us) as f64 / 1_000.0 / d.rate) as i64;
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|t| t.as_millis() as i64)
        .unwrap_or(0);
    now_ms.saturating_add(remaining_ms)
}

fn state_line(episode: Option<i64>, total: Option<i64>, playing: bool) -> String {
    let base = match episode {
        Some(ep) => format!(
            "Episode {ep}/{}",
            total
                .filter(|t| *t > 0)
                .map(|t| t.to_string())
                .unwrap_or_else(|| "-".into())
        ),
        None => return if playing { "Watching" } else { "Paused" }.to_string(),
    };
    if playing {
        base
    } else {
        format!("{base} · Paused")
    }
}

fn build_activity(d: &PresenceInfo, end_ms: i64) -> Value {
    // Discord requires 2 to 128 characters for details and large_text.
    let mut title: String = d.title.chars().take(128).collect();
    if title.is_empty() {
        title = "Kurisu".into();
    } else if title.chars().count() < 2 {
        title.push(' ');
    }
    let mut activity = json!({
        "details": title,
        "state": state_line(d.episode, d.total_episodes, d.playing),
    });
    // Discord fetches cover URLs through its image proxy.
    if let Some(url) = &d.cover_url {
        let url: String = url.chars().take(256).collect();
        activity["assets"] = json!({"large_image": url, "large_text": title});
    }
    if end_ms > 0 {
        activity["timestamps"] = json!({"end": end_ms});
    }
    activity
}

#[cfg(test)]
mod tests {
    use super::*;

    fn playing() -> PresenceInfo {
        PresenceInfo {
            title: "Frieren".into(),
            episode: Some(12),
            playing: true,
            length_us: 24 * 60 * 1_000_000,
            position_us: 10 * 60 * 1_000_000,
            rate: 1.0,
            cover_url: Some("https://s4.anilist.co/cover.jpg".into()),
            total_episodes: Some(28),
        }
    }

    #[test]
    fn end_time_uses_playback_rate_even_for_small_changes() {
        let mut d = playing();
        for (rate, seconds) in [
            (0.5, 1680),
            (1.0, 840),
            (2.0, 420),
            (0.0, 840),
            (-1.0, 840),
            (f64::NAN, 840),
            (f64::INFINITY, 840),
        ] {
            d.rate = playback_rate(Some(rate));
            let now = || {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as i64
            };
            let before = now();
            let end = end_timestamp_ms(&d);
            assert!((before..=now()).contains(&(end - seconds * 1000)));
        }
        d.playing = false;
        assert_eq!(end_timestamp_ms(&d), 0);
        assert_eq!(playback_rate(None), 1.0);
        let shown = Shown {
            title: d.title.clone(),
            episode: d.episode,
            playing: false,
            rate: 1.01,
            end_ms: 0,
            cover_url: d.cover_url.clone(),
            total_episodes: d.total_episodes,
        };
        assert!(changed(Some(&shown), &d, 0));
    }

    #[test]
    fn activity_payload_preserves_optional_fields_and_string_limits() {
        assert_eq!(
            build_activity(&playing(), 123_456),
            serde_json::json!({
                "details": "Frieren",
                "state": "Episode 12/28",
                "assets": {
                    "large_image": "https://s4.anilist.co/cover.jpg",
                    "large_text": "Frieren"
                },
                "timestamps": {"end": 123_456}
            })
        );
        let bare = PresenceInfo {
            playing: false,
            episode: None,
            cover_url: None,
            ..playing()
        };
        assert_eq!(
            build_activity(&bare, 0),
            serde_json::json!({"details": "Frieren", "state": "Paused"})
        );
        let long = PresenceInfo {
            title: "あ".repeat(129),
            cover_url: Some(format!("https://example.com/{}", "a".repeat(300))),
            ..playing()
        };
        let payload = build_activity(&long, 0);
        assert_eq!(payload["details"], "あ".repeat(128));
        assert_eq!(payload["assets"]["large_text"], payload["details"]);
        assert_eq!(
            payload["assets"]["large_image"].as_str().unwrap().len(),
            256
        );
        assert!(payload.get("timestamps").is_none());
        let payload = build_activity(&bare, 123_456);
        assert!(payload.get("assets").is_none());
        assert_eq!(payload["timestamps"]["end"], 123_456);

        let one_char = PresenceInfo {
            title: "K".into(),
            ..playing()
        };
        let payload = build_activity(&one_char, 0);
        assert_eq!(payload["details"], "K ");
        let empty = PresenceInfo {
            title: String::new(),
            ..playing()
        };
        assert_eq!(build_activity(&empty, 0)["details"], "Kurisu");
    }

    #[cfg(unix)]
    async fn read_frame(socket: &mut tokio::net::UnixStream, opcode: u32) -> serde_json::Value {
        use tokio::io::AsyncReadExt;
        let mut header = [0; 8];
        socket.read_exact(&mut header).await.unwrap();
        assert_eq!(u32::from_le_bytes(header[..4].try_into().unwrap()), opcode);
        let size = u32::from_le_bytes(header[4..].try_into().unwrap()) as usize;
        assert!(size <= 1024 * 1024);
        let mut body = vec![0; size];
        socket.read_exact(&mut body).await.unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    #[cfg(unix)]
    async fn write_frame(
        socket: &mut tokio::net::UnixStream,
        opcode: u32,
        body: serde_json::Value,
    ) {
        use tokio::io::AsyncWriteExt;
        let body = serde_json::to_vec(&body).unwrap();
        socket.write_all(&opcode.to_le_bytes()).await.unwrap();
        socket
            .write_all(&(body.len() as u32).to_le_bytes())
            .await
            .unwrap();
        socket.write_all(&body).await.unwrap();
    }

    #[cfg(unix)]
    async fn ready(socket: &mut tokio::net::UnixStream) {
        write_frame(socket, 1, json!({"evt":"READY"})).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn missing_partial_and_wrong_acknowledgements_reconnect() {
        use tokio::io::AsyncWriteExt;
        let path = std::env::temp_dir().join(format!("kurisu-discord-ack-{}", std::process::id()));
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let (tx, rx) = watch::channel(Some(playing()));
        let worker = tokio::spawn(run_worker(
            rx,
            vec![path.clone()],
            Duration::from_millis(150),
            |_| Duration::from_millis(10),
        ));
        let result = tokio::time::timeout(Duration::from_secs(4), async {
            let mut sockets = Vec::new();
            for index in 0..4 {
                let (mut socket, _) = listener.accept().await.unwrap();
                read_frame(&mut socket, 0).await;
                ready(&mut socket).await;
                let activity = read_frame(&mut socket, 1).await;
                match index {
                    0 => {}
                    1 => socket
                        .write_all(&[1, 0, 0, 0, 16, 0, 0, 0, b'{'])
                        .await
                        .unwrap(),
                    2 => {
                        write_frame(
                            &mut socket,
                            1,
                            json!({"cmd":"SET_ACTIVITY","nonce":"wrong"}),
                        )
                        .await
                    }
                    _ => {
                        write_frame(
                            &mut socket,
                            1,
                            json!({"cmd":"SET_ACTIVITY","nonce":activity["nonce"]}),
                        )
                        .await;
                        tokio::time::sleep(Duration::from_millis(220)).await;
                        write_frame(&mut socket, 3, json!("alive")).await;
                        assert_eq!(read_frame(&mut socket, 4).await, "alive");
                    }
                }
                sockets.push(socket);
            }
        });
        let updates = async {
            loop {
                tokio::time::sleep(Duration::from_millis(30)).await;
                tx.send_replace(Some(playing()));
            }
        };
        let result = tokio::select! { result = result => result, _ = updates => unreachable!() };
        drop(tx);
        worker.await.unwrap();
        std::fs::remove_file(path).unwrap();
        result.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_activity_yields_to_the_next_discord_socket() {
        for failure in ["eof", "error", "timeout"] {
            check_activity_failover(failure).await;
        }
    }

    #[cfg(unix)]
    async fn check_activity_failover(failure: &str) {
        let path = |name| {
            std::env::temp_dir().join(format!("kurisu-discord-{name}-{}", std::process::id()))
        };
        let silent = tokio::net::UnixListener::bind(path("silent")).unwrap();
        let healthy = tokio::net::UnixListener::bind(path("healthy")).unwrap();
        let (tx, rx) = watch::channel(Some(playing()));
        let worker = tokio::spawn(run_worker(
            rx,
            vec![path("absent"), path("silent"), path("healthy")],
            Duration::from_millis(150),
            |_| Duration::from_millis(10),
        ));
        let result = tokio::time::timeout(Duration::from_secs(3), async {
            let (mut first, _) = silent.accept().await.unwrap();
            read_frame(&mut first, 0).await;
            ready(&mut first).await;
            let old = read_frame(&mut first, 1).await;
            match failure {
                "eof" => drop(first),
                "error" => {
                    write_frame(
                        &mut first,
                        1,
                        json!({"cmd":"SET_ACTIVITY","evt":"ERROR","nonce":old["nonce"]}),
                    )
                    .await
                }
                _ => {}
            }
            let (mut second, _) = tokio::select! {
                result = healthy.accept() => result.unwrap(),
                _ = silent.accept() => return false,
            };
            read_frame(&mut second, 0).await;
            ready(&mut second).await;
            let activity = read_frame(&mut second, 1).await;
            assert_ne!(old["nonce"], activity["nonce"]);
            write_frame(
                &mut second,
                1,
                json!({"cmd":"SET_ACTIVITY","nonce":activity["nonce"]}),
            )
            .await;
            tokio::time::sleep(Duration::from_millis(200)).await;
            write_frame(&mut second, 3, json!("alive")).await;
            read_frame(&mut second, 4).await == "alive"
        })
        .await;
        drop(tx);
        worker.await.unwrap();
        std::fs::remove_file(path("silent")).unwrap();
        std::fs::remove_file(path("healthy")).unwrap();
        assert!(result.unwrap(), "{failure}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn repeated_rejections_increase_backoff_until_activity_is_accepted() {
        static FAILURES: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());
        let path =
            std::env::temp_dir().join(format!("kurisu-discord-rejected-{}", std::process::id()));
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let (tx, rx) = watch::channel(Some(playing()));
        let worker = tokio::spawn(run_worker(
            rx,
            vec![path.clone()],
            Duration::from_secs(1),
            |count| {
                FAILURES.lock().unwrap().push(count);
                Duration::ZERO
            },
        ));
        let result = tokio::time::timeout(Duration::from_secs(2), async {
            for event in [json!("ERROR"), json!("ERROR"), Value::Null] {
                let (mut socket, _) = listener.accept().await.unwrap();
                read_frame(&mut socket, 0).await;
                ready(&mut socket).await;
                let activity = read_frame(&mut socket, 1).await;
                write_frame(
                    &mut socket,
                    1,
                    json!({"cmd": "SET_ACTIVITY", "evt": event, "nonce": activity["nonce"]}),
                )
                .await;
                if event.is_null() {
                    write_frame(&mut socket, 3, json!("after acceptance")).await;
                    assert_eq!(read_frame(&mut socket, 4).await, "after acceptance");
                }
            }
            let (mut socket, _) = listener.accept().await.unwrap();
            read_frame(&mut socket, 0).await;
            std::mem::take(&mut *FAILURES.lock().unwrap())
        })
        .await;
        drop(tx);
        worker.await.unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(result.unwrap(), [1, 2, 1]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn invalid_handshakes_are_closed_without_waiting_for_the_claimed_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (index, opcode, size, body) in [
            (0, 1u32, u32::MAX, &b""[..]),
            (1, 2, 0, &b""[..]),
            (2, 1, 15, &br#"{"evt":"ERROR"}"#[..]),
            (3, 3, 100, &b""[..]),
            (4, 4, 100, &b""[..]),
        ] {
            let path = std::env::temp_dir().join(format!(
                "kurisu-discord-invalid-{}-{index}",
                std::process::id()
            ));
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            let (tx, rx) = watch::channel(Some(playing()));
            let worker = tokio::spawn(run_worker(
                rx,
                vec![path.clone()],
                Duration::from_secs(10),
                backoff,
            ));
            tokio::time::timeout(Duration::from_secs(2), async {
                let (mut socket, _) = listener.accept().await.unwrap();
                read_frame(&mut socket, 0).await;
                socket.write_all(&opcode.to_le_bytes()).await.unwrap();
                socket.write_all(&size.to_le_bytes()).await.unwrap();
                socket.write_all(body).await.unwrap();
                assert_eq!(socket.read(&mut [0]).await.unwrap(), 0);
                drop(tx);
                worker.await.unwrap();
            })
            .await
            .unwrap();
            std::fs::remove_file(path).unwrap();
        }
    }
}
