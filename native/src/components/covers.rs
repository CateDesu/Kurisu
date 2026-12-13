use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::File,
    io::{Cursor, Read},
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock, mpsc},
    thread,
    time::{Duration, Instant},
};

use gpui::RenderImage;
use image::{
    DynamicImage, Frame, ImageDecoder, ImageFormat, ImageReader, Limits, imageops::FilterType,
};
use reqwest::{Url, blocking::Client, redirect::Policy};
use tokio::sync::Notify;

const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_SOURCE_SIDE: u32 = 4096;
const MAX_THUMB_SIDE: u32 = 512;
const FAILURE_RETRY_DELAY: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum CoverSource {
    Remote(String),
    Local(PathBuf),
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct CoverTicket {
    source: CoverSource,
    width: u32,
    height: u32,
    revision: u64,
}

#[derive(Clone, Debug)]
pub struct CoverReady {
    pub ticket: CoverTicket,
    pub available: bool,
}

struct Work {
    ticket: CoverTicket,
}
struct Complete {
    ticket: CoverTicket,
    image: Option<Arc<RenderImage>>,
    bytes: usize,
}
struct Cached {
    image: Option<Arc<RenderImage>>,
    bytes: usize,
    used: u64,
    failed_at: Option<Instant>,
}

pub struct CoverCache {
    max_bytes: usize,
    max_entries: usize,
    workers: usize,
    send: mpsc::SyncSender<Work>,
    recv: mpsc::Receiver<Complete>,
    unstarted: Option<(mpsc::Receiver<Work>, mpsc::SyncSender<Complete>)>,
    remote_client: Arc<OnceLock<Option<Client>>>,
    completed: Arc<Notify>,
    wanted: VecDeque<CoverTicket>,
    active: HashSet<CoverTicket>,
    visible: HashSet<CoverTicket>,
    running: HashSet<CoverTicket>,
    entries: HashMap<CoverTicket, Cached>,
    disposed: Vec<Arc<RenderImage>>,
    total_bytes: usize,
    clock: u64,
    revision: u64,
    #[cfg(test)]
    ownership_updates: usize,
}

impl CoverCache {
    pub fn new(max_bytes: usize, workers: usize) -> Self {
        let workers = workers.clamp(1, 4);
        let (send, work_recv) = mpsc::sync_channel::<Work>(workers * 2);
        let (complete_send, recv) = mpsc::sync_channel::<Complete>(workers * 2);
        Self {
            max_bytes: max_bytes.max(1),
            max_entries: (max_bytes / 8192).clamp(128, 4096),
            workers,
            send,
            recv,
            unstarted: Some((work_recv, complete_send)),
            remote_client: Arc::new(OnceLock::new()),
            completed: Arc::new(Notify::new()),
            wanted: VecDeque::new(),
            active: HashSet::new(),
            visible: HashSet::new(),
            running: HashSet::new(),
            entries: HashMap::new(),
            disposed: Vec::new(),
            total_bytes: 0,
            clock: 0,
            revision: 0,
            #[cfg(test)]
            ownership_updates: 0,
        }
    }

    fn start_workers(&mut self) {
        let Some((work_recv, complete_send)) = self.unstarted.take() else {
            return;
        };
        let work_recv = Arc::new(Mutex::new(work_recv));
        for _ in 0..self.workers {
            let work_recv = work_recv.clone();
            let complete_send = complete_send.clone();
            let completed = self.completed.clone();
            let remote_client = self.remote_client.clone();
            thread::spawn(move || {
                loop {
                    let work = {
                        let Ok(guard) = work_recv.lock() else { break };
                        guard.recv()
                    };
                    let Ok(work) = work else { break };
                    let (image, bytes) = load_thumbnail(&work.ticket, &remote_client);
                    if complete_send
                        .send(Complete {
                            ticket: work.ticket,
                            image,
                            bytes,
                        })
                        .is_err()
                    {
                        break;
                    }
                    completed.notify_one();
                }
            });
        }
    }

    // Dispatch follows ownership reconciliation or polling so batches prioritize visible work.
    pub fn request(
        &mut self,
        source: CoverSource,
        width_px: u32,
        height_px: u32,
        scale: f32,
        visible: bool,
    ) -> CoverTicket {
        let scale = if scale.is_finite() && scale > 0. {
            scale
        } else {
            1.
        };
        let ticket = CoverTicket {
            source,
            width: ((width_px as f32 * scale).ceil() as u32).clamp(1, MAX_THUMB_SIDE),
            height: ((height_px as f32 * scale).ceil() as u32).clamp(1, MAX_THUMB_SIDE),
            revision: self.revision,
        };
        self.active.insert(ticket.clone());
        if visible {
            self.visible.insert(ticket.clone());
        }
        if !self.entries.contains_key(&ticket)
            && !self.running.contains(&ticket)
            && !self.wanted.contains(&ticket)
            && (visible || self.wanted.len() < 128)
        {
            self.wanted.push_back(ticket.clone());
        }
        ticket
    }

    pub fn completion_signal(&self) -> Arc<Notify> {
        self.completed.clone()
    }

    pub fn retain_visible(&mut self, tickets: &[CoverTicket]) {
        self.retain_active(tickets, &[]);
    }

    pub fn retain_active(&mut self, visible: &[CoverTicket], nearby: &[CoverTicket]) {
        #[cfg(test)]
        {
            self.ownership_updates += 1;
        }
        self.visible = visible
            .iter()
            .filter(|ticket| ticket.revision == self.revision)
            .cloned()
            .collect();
        self.active = self.visible.clone();
        self.active.extend(
            nearby
                .iter()
                .filter(|ticket| ticket.revision == self.revision)
                .cloned(),
        );
        self.wanted.retain(|ticket| self.active.contains(ticket));
        self.evict();
        self.pump();
    }

    #[cfg(test)]
    pub fn audit_ownership_updates(&self) -> usize {
        self.ownership_updates
    }

    pub fn poll(&mut self) -> Vec<CoverReady> {
        let mut ready = Vec::new();
        while let Ok(complete) = self.recv.try_recv() {
            self.running.remove(&complete.ticket);
            if complete.ticket.revision != self.revision {
                if let Some(image) = complete.image {
                    self.disposed.push(image);
                }
                continue;
            }
            self.clock = self.clock.wrapping_add(1);
            self.total_bytes += complete.bytes;
            let available = complete.image.is_some();
            self.entries.insert(
                complete.ticket.clone(),
                Cached {
                    image: complete.image,
                    bytes: complete.bytes,
                    used: self.clock,
                    failed_at: (!available).then(Instant::now),
                },
            );
            if self.active.contains(&complete.ticket) {
                ready.push(CoverReady {
                    ticket: complete.ticket,
                    available,
                });
            }
        }
        self.retry_failed_active();
        self.evict();
        self.pump();
        ready
    }

    pub fn image(&mut self, ticket: &CoverTicket) -> Option<Arc<RenderImage>> {
        let entry = self.entries.get_mut(ticket)?;
        self.clock = self.clock.wrapping_add(1);
        entry.used = self.clock;
        entry.image.clone()
    }

    pub fn take_disposed(&mut self) -> Vec<Arc<RenderImage>> {
        std::mem::take(&mut self.disposed)
    }

    pub fn clear(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.active.clear();
        self.visible.clear();
        self.wanted.clear();
        self.total_bytes = 0;
        for (_, entry) in self.entries.drain() {
            if let Some(image) = entry.image {
                self.disposed.push(image);
            }
        }
    }

    fn pump(&mut self) {
        while self.running.len() < self.workers {
            let next = self
                .wanted
                .iter()
                .position(|ticket| self.visible.contains(ticket))
                .unwrap_or(0);
            let Some(ticket) = self.wanted.remove(next) else {
                break;
            };
            if self.entries.contains_key(&ticket) || self.running.contains(&ticket) {
                continue;
            }
            self.start_workers();
            match self.send.try_send(Work {
                ticket: ticket.clone(),
            }) {
                Ok(()) => {
                    self.running.insert(ticket);
                }
                Err(mpsc::TrySendError::Full(_)) => {
                    self.wanted.push_front(ticket);
                    break;
                }
                Err(mpsc::TrySendError::Disconnected(_)) => break,
            }
        }
    }

    fn retry_failed_active(&mut self) {
        let now = Instant::now();
        let due: Vec<_> = self
            .entries
            .iter()
            .filter(|(ticket, entry)| {
                self.active.contains(*ticket)
                    && !self.running.contains(*ticket)
                    && !self.wanted.contains(*ticket)
                    && entry
                        .failed_at
                        .is_some_and(|at| now.duration_since(at) >= FAILURE_RETRY_DELAY)
            })
            .map(|(ticket, _)| ticket.clone())
            .collect();
        for ticket in due {
            self.entries.remove(&ticket);
            if self.visible.contains(&ticket) || self.wanted.len() < 128 {
                self.wanted.push_back(ticket);
            }
        }
    }

    fn evict(&mut self) {
        while self.total_bytes > self.max_bytes
            || self.entries.len() > self.max_entries.max(self.visible.len())
        {
            let Some(ticket) = self
                .entries
                .iter()
                .filter(|(ticket, _)| !self.visible.contains(*ticket))
                .min_by_key(|(_, entry)| entry.used)
                .map(|(ticket, _)| ticket.clone())
            else {
                break;
            };
            if let Some(entry) = self.entries.remove(&ticket) {
                self.total_bytes = self.total_bytes.saturating_sub(entry.bytes);
                if let Some(image) = entry.image {
                    self.disposed.push(image);
                }
            }
        }
    }
}

fn remote_client() -> Option<Client> {
    Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(8))
        .redirect(Policy::custom(|attempt| {
            if !permitted_redirect(attempt.url(), attempt.previous().len()) {
                attempt.error("Cover redirect is not permitted")
            } else {
                attempt.follow()
            }
        }))
        .build()
        .ok()
}

fn load_thumbnail(
    ticket: &CoverTicket,
    client: &OnceLock<Option<Client>>,
) -> (Option<Arc<RenderImage>>, usize) {
    let bytes = match &ticket.source {
        CoverSource::Local(path) => {
            let Ok(file) = File::open(path) else {
                return (None, 0);
            };
            let mut bytes = Vec::new();
            if file
                .take(MAX_FILE_BYTES + 1)
                .read_to_end(&mut bytes)
                .is_err()
            {
                return (None, 0);
            }
            bytes
        }
        CoverSource::Remote(url) => {
            let Ok(url) = Url::parse(url) else {
                return (None, 0);
            };
            if !permitted_url(&url) {
                return (None, 0);
            }
            let Some(client) = client.get_or_init(remote_client).as_ref() else {
                return (None, 0);
            };
            let Ok(response) = client
                .get(url)
                .send()
                .and_then(|response| response.error_for_status())
            else {
                return (None, 0);
            };
            if response
                .content_length()
                .is_some_and(|length| length > MAX_FILE_BYTES)
            {
                return (None, 0);
            }
            let mut bytes = Vec::new();
            if response
                .take(MAX_FILE_BYTES + 1)
                .read_to_end(&mut bytes)
                .is_err()
            {
                return (None, 0);
            }
            bytes
        }
    };
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return (None, 0);
    }
    let Some(image) = thumbnail(&bytes, ticket.width, ticket.height) else {
        return (None, 0);
    };
    let approximate_bytes = image.1;
    (Some(image.0), approximate_bytes)
}

fn permitted_url(url: &Url) -> bool {
    #[cfg(feature = "fixture-runtime")]
    if url.scheme() == "http"
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && url.host_str().is_some_and(|host| {
            host.trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback())
        })
    {
        return true;
    }
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none_or(|port| port == 443)
        && url
            .host_str()
            .is_some_and(|host| host == "anilist.co" || host.ends_with(".anilist.co"))
}

fn permitted_redirect(url: &Url, previous_count: usize) -> bool {
    previous_count <= 3 && permitted_url(url)
}

fn thumbnail(bytes: &[u8], width: u32, height: u32) -> Option<(Arc<RenderImage>, usize)> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    if !matches!(reader.format(), Some(ImageFormat::Jpeg | ImageFormat::Png)) {
        return None;
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_SIDE);
    limits.max_image_height = Some(MAX_SOURCE_SIDE);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().ok()?;
    let orientation = decoder.orientation().ok()?;
    let mut decoded = DynamicImage::from_decoder(decoder).ok()?;
    decoded.apply_orientation(orientation);
    let ratio = (width as f64 / decoded.width() as f64)
        .max(height as f64 / decoded.height() as f64)
        .min(1.)
        .min(MAX_THUMB_SIDE as f64 / decoded.width().max(decoded.height()) as f64);
    let size = (
        (decoded.width() as f64 * ratio).round().max(1.) as u32,
        (decoded.height() as f64 * ratio).round().max(1.) as u32,
    );
    let mut pixels = if size == (decoded.width(), decoded.height()) {
        decoded.into_rgba8()
    } else {
        decoded
            .resize_exact(size.0, size.1, FilterType::Lanczos3)
            .into_rgba8()
    };
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    let bytes = pixels.len();
    Some((Arc::new(RenderImage::new(vec![Frame::new(pixels)])), bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(cache: &mut CoverCache, source: &str, visible: bool) -> CoverTicket {
        cache.request(CoverSource::Remote(source.into()), 1, 1, 1., visible)
    }

    #[test]
    fn workers_and_remote_client_stay_lazy_until_needed() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut cache = CoverCache::new(8, 2);
        assert!(cache.unstarted.is_some());
        assert!(cache.remote_client.get().is_none());

        let completed = cache.completion_signal();
        let local = cache.request(CoverSource::Local("missing-local".into()), 1, 1, 1., true);
        let rejected = request(&mut cache, "http://example.invalid/cover.png", true);
        cache.retain_visible(&[local, rejected]);
        assert!(cache.unstarted.is_none());
        let mut ready_count = 0;
        while ready_count < 2 {
            runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(5), completed.notified())
                    .await
                    .unwrap();
            });
            ready_count += cache.poll().len();
        }
        assert!(cache.remote_client.get().is_none());
    }
}
